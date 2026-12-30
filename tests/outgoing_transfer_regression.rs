#![cfg(feature = "daemon")]

//! Isolated regression tests for outgoing clipboard transfers (`serve`, `pipe`,
//! and `wayland::source`).
//!
//! Each test drives `calloop::EventLoop<'static, Daemon>` directly against real
//! OS pipes (and a minimal in-process Wayland wire peer over `UnixStream`) with
//! zero external compositor dependencies.

use std::{
    collections::VecDeque,
    io::{IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    os::unix::net::UnixStream,
    sync::{Arc, Weak},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use calloop::EventLoop;
use calloop_wayland_source::WaylandSource;
use crownos_clipboard::{Config, Daemon, serve, wayland::Globals};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, send, sendmsg,
};
use wayland_client::{
    Connection, EventQueue, globals::registry_queue_init, protocol::wl_seat::WlSeat,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;

const STALL_WAIT_CEILING: Duration = Duration::from_secs(6);
const DISPATCH_STEP: Duration = Duration::from_millis(50);

/// Minimal in-process Wayland server over `UnixStream` supporting the subset of
/// `wl_display`, `wl_registry`, `wl_seat`, and `ext_data_control_v1` needed to
/// construct `Daemon`, capture an offer, and deliver `Send` / `Cancelled` events
/// to `ExtDataControlSourceV1`.
struct MockWaylandServer {
    socket: UnixStream,
    rx_buf: Vec<u8>,
    rx_fds: VecDeque<OwnedFd>,
    manager_id: Option<u32>,
    device_id: Option<u32>,
    next_server_id: u32,
    offer_payloads: std::collections::HashMap<u32, Vec<u8>>,
    pub source_ids: Vec<u32>,
    pub destroyed_ids: Vec<u32>,
}

impl MockWaylandServer {
    fn new(socket: UnixStream) -> Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            rx_buf: Vec::new(),
            rx_fds: VecDeque::new(),
            manager_id: None,
            device_id: None,
            next_server_id: 0xff00_0000,
            offer_payloads: std::collections::HashMap::new(),
            source_ids: Vec::new(),
            destroyed_ids: Vec::new(),
        })
    }

    fn write_string(out: &mut Vec<u8>, s: &str) {
        let len = (s.len() + 1) as u32;
        out.extend_from_slice(&len.to_ne_bytes());
        out.extend_from_slice(s.as_bytes());
        out.push(0);
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
    }

    fn encode_msg(object_id: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let word2 = (size << 16) | (opcode as u32);
        let mut msg = Vec::with_capacity(8 + payload.len());
        msg.extend_from_slice(&object_id.to_ne_bytes());
        msg.extend_from_slice(&word2.to_ne_bytes());
        msg.extend_from_slice(payload);
        msg
    }

    fn send_bytes(&self, bytes: &[u8]) -> Result<()> {
        send(&self.socket, bytes, SendFlags::NOSIGNAL)?;
        Ok(())
    }

    fn send_msg_with_fd(&self, bytes: &[u8], fd: BorrowedFd<'_>) -> Result<()> {
        let iov = [IoSlice::new(bytes)];
        let fds = [fd];
        let mut cmsg_space = vec![MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut cmsg_buf = SendAncillaryBuffer::new(&mut cmsg_space);
        assert!(cmsg_buf.push(SendAncillaryMessage::ScmRights(&fds)));
        sendmsg(&self.socket, &iov, &mut cmsg_buf, SendFlags::NOSIGNAL)?;
        Ok(())
    }

    fn read_string(payload: &[u8], offset: &mut usize) -> Result<String> {
        let len = u32::from_ne_bytes(payload[*offset..*offset + 4].try_into()?) as usize;
        *offset += 4;
        let raw = &payload[*offset..*offset + len];
        let padded = (len + 3) & !3;
        *offset += padded;
        Ok(String::from_utf8(raw[..len.saturating_sub(1)].to_vec())?)
    }

    fn drain_requests(&mut self) -> Result<()> {
        let mut buf = [0u8; 4096];
        let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
        loop {
            let mut iov = [IoSliceMut::new(&mut buf)];
            let mut cmsg_buf = RecvAncillaryBuffer::new(&mut cmsg_space);
            match recvmsg(
                &self.socket,
                &mut iov,
                &mut cmsg_buf,
                RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
            ) {
                Ok(msg) => {
                    if msg.bytes == 0 {
                        break;
                    }
                    self.rx_buf.extend_from_slice(&buf[..msg.bytes]);
                    for item in cmsg_buf.drain() {
                        if let RecvAncillaryMessage::ScmRights(fds) = item {
                            self.rx_fds.extend(fds);
                        }
                    }
                }
                Err(err) if err == rustix::io::Errno::WOULDBLOCK => break,
                Err(err) => panic!("mock server recvmsg failed: {err}"),
            }
        }

        let mut offset = 0;
        while offset + 8 <= self.rx_buf.len() {
            let obj_id = u32::from_ne_bytes(self.rx_buf[offset..offset + 4].try_into()?);
            let word2 = u32::from_ne_bytes(self.rx_buf[offset + 4..offset + 8].try_into()?);
            let size = (word2 >> 16) as usize;
            let opcode = (word2 & 0xffff) as u16;
            if offset + size > self.rx_buf.len() {
                break;
            }
            let payload = self.rx_buf[offset + 8..offset + size].to_vec();
            offset += size;

            match (obj_id, opcode) {
                // wl_display.sync(new_id)
                (1, 0) => {
                    let cb_id = u32::from_ne_bytes(payload[0..4].try_into()?);
                    self.send_bytes(&Self::encode_msg(cb_id, 0, &0u32.to_ne_bytes()))?;
                    self.send_bytes(&Self::encode_msg(1, 1, &cb_id.to_ne_bytes()))?;
                }
                // wl_display.get_registry(new_id)
                (1, 1) => {
                    let reg_id = u32::from_ne_bytes(payload[0..4].try_into()?);
                    let mut g1 = Vec::new();
                    g1.extend_from_slice(&1u32.to_ne_bytes());
                    Self::write_string(&mut g1, "ext_data_control_manager_v1");
                    g1.extend_from_slice(&1u32.to_ne_bytes());
                    self.send_bytes(&Self::encode_msg(reg_id, 0, &g1))?;

                    let mut g2 = Vec::new();
                    g2.extend_from_slice(&2u32.to_ne_bytes());
                    Self::write_string(&mut g2, "wl_seat");
                    g2.extend_from_slice(&1u32.to_ne_bytes());
                    self.send_bytes(&Self::encode_msg(reg_id, 0, &g2))?;
                }
                // wl_registry.bind(name, interface, version, id)
                (2, 0) => {
                    let name = u32::from_ne_bytes(payload[0..4].try_into()?);
                    let mut off = 4;
                    let iface = Self::read_string(&payload, &mut off)?;
                    let _version = u32::from_ne_bytes(payload[off..off + 4].try_into()?);
                    let new_id = u32::from_ne_bytes(payload[off + 4..off + 8].try_into()?);
                    if name == 1 || iface == "ext_data_control_manager_v1" {
                        self.manager_id = Some(new_id);
                    }
                }
                // ext_data_control_manager_v1.create_data_source(id)
                (id, 0) if self.manager_id == Some(id) => {
                    let source_id = u32::from_ne_bytes(payload[0..4].try_into()?);
                    self.source_ids.push(source_id);
                }
                // ext_data_control_manager_v1.get_data_device(id, seat)
                (id, 1) if self.manager_id == Some(id) => {
                    let dev_id = u32::from_ne_bytes(payload[0..4].try_into()?);
                    self.device_id = Some(dev_id);
                }
                // ext_data_control_offer_v1.receive(mime_type, fd)
                (id, 0) if self.offer_payloads.contains_key(&id) => {
                    let data = self
                        .offer_payloads
                        .get(&id)
                        .context("missing offer")?
                        .clone();
                    let fd = self.rx_fds.pop_front().context("expected receive fd")?;
                    thread::spawn(move || {
                        let mut file = std::fs::File::from(fd);
                        let _ = file.write_all(&data);
                    });
                }
                // ext_data_control_offer_v1.destroy()
                (id, 1) if self.offer_payloads.contains_key(&id) => {
                    self.offer_payloads.remove(&id);
                    self.send_bytes(&Self::encode_msg(1, 1, &id.to_ne_bytes()))?;
                }
                // ext_data_control_source_v1.destroy()
                (id, 1) if self.source_ids.contains(&id) => {
                    self.destroyed_ids.push(id);
                    self.send_bytes(&Self::encode_msg(1, 1, &id.to_ne_bytes()))?;
                }
                _ => {}
            }
        }
        self.rx_buf.drain(..offset);
        Ok(())
    }

    fn advertise_selection(&mut self, mime: &str, data: Vec<u8>) -> Result<()> {
        let device_id = self.device_id.context("data device not bound")?;
        let offer_id = self.next_server_id;
        self.next_server_id += 1;
        self.offer_payloads.insert(offer_id, data);

        // device.data_offer(offer_id)
        self.send_bytes(&Self::encode_msg(device_id, 0, &offer_id.to_ne_bytes()))?;
        // offer.offer(mime)
        let mut offer_payload = Vec::new();
        Self::write_string(&mut offer_payload, mime);
        self.send_bytes(&Self::encode_msg(offer_id, 0, &offer_payload))?;
        // device.selection(offer_id)
        self.send_bytes(&Self::encode_msg(device_id, 1, &offer_id.to_ne_bytes()))?;
        Ok(())
    }

    fn vacate_selection(&self) -> Result<()> {
        let device_id = self.device_id.context("data device not bound")?;
        self.send_bytes(&Self::encode_msg(device_id, 1, &0u32.to_ne_bytes()))?;
        Ok(())
    }

    fn send_source_send(&self, source_id: u32, mime: &str, fd: BorrowedFd<'_>) -> Result<()> {
        let mut payload = Vec::new();
        Self::write_string(&mut payload, mime);
        let msg = Self::encode_msg(source_id, 0, &payload);
        self.send_msg_with_fd(&msg, fd)?;
        Ok(())
    }

    fn send_source_cancelled(&self, source_id: u32) -> Result<()> {
        let msg = Self::encode_msg(source_id, 1, &[]);
        self.send_bytes(&msg)?;
        Ok(())
    }
}

struct TestHarness {
    event_loop: EventLoop<'static, Daemon>,
    daemon: Daemon,
    server: MockWaylandServer,
    _conn: Connection,
}

impl TestHarness {
    fn new() -> Result<Self> {
        let (client_sock, server_sock) = UnixStream::pair()?;
        let mut server = MockWaylandServer::new(server_sock)?;

        let conn = Connection::from_socket(client_sock)?;
        let conn_clone = conn.clone();
        let init_thread = thread::spawn(move || -> Result<_> {
            let (globals, queue) = registry_queue_init::<Daemon>(&conn_clone)?;
            let qh = queue.handle();
            let manager: ExtDataControlManagerV1 = globals.bind(&qh, 1..=1, ())?;
            let seat: WlSeat = globals.bind(&qh, 1..=1, ())?;
            Ok((queue, Globals { manager, seat }))
        });
        while !init_thread.is_finished() {
            server.drain_requests()?;
            thread::sleep(Duration::from_millis(2));
        }
        let (queue, globals): (EventQueue<Daemon>, Globals) = init_thread
            .join()
            .map_err(|_| anyhow::anyhow!("Wayland initialization panicked"))??;

        let event_loop: EventLoop<'static, Daemon> = EventLoop::try_new()?;
        let handle = event_loop.handle();
        let daemon = Daemon::new(Config::default(), handle.clone(), queue.handle(), globals);
        WaylandSource::new(conn.clone(), queue).insert(handle)?;

        let _ = conn.flush();
        server.drain_requests()?;

        Ok(Self {
            event_loop,
            daemon,
            server,
            _conn: conn,
        })
    }

    fn dispatch(&mut self, timeout: Duration) -> Result<()> {
        let _ = self._conn.flush();
        self.server.drain_requests()?;
        self.event_loop.dispatch(Some(timeout), &mut self.daemon)?;
        let _ = self._conn.flush();
        self.server.drain_requests()?;
        Ok(())
    }
}

/// Returns `true` when the kernel reports `POLLHUP` on the pipe read end,
/// meaning all write ends (including the daemon's `sink` FD) have been closed.
fn reader_sees_hup(reader: &impl AsFd) -> Result<bool> {
    let mut fds = [PollFd::new(reader, PollFlags::IN | PollFlags::HUP)];
    poll(&mut fds, Some(&rustix::event::Timespec::default()))?;
    Ok(fds[0].revents().contains(PollFlags::HUP))
}

// The writer cannot refill the pipe until this thread dispatches the event loop.
fn read_initial_chunk(reader: &mut std::io::PipeReader) -> Result<Vec<u8>> {
    let mut chunk = vec![0; 64 * 1024];
    let count = reader.read(&mut chunk)?;
    anyhow::ensure!(count > 0, "transfer ended before the first byte");
    chunk.truncate(count);
    Ok(chunk)
}

fn make_payload(bytes: usize, byte: u8) -> (Arc<[u8]>, Weak<[u8]>) {
    let arc: Arc<[u8]> = vec![byte; bytes].into();
    let weak = Arc::downgrade(&arc);
    (arc, weak)
}

fn dispatch_until(
    harness: &mut TestHarness,
    ceiling: Duration,
    mut condition: impl FnMut(&TestHarness) -> Result<bool>,
) -> Result<bool> {
    let start = Instant::now();
    while start.elapsed() < ceiling {
        harness.dispatch(DISPATCH_STEP)?;
        if condition(harness)? {
            return Ok(true);
        }
    }
    condition(harness)
}

/// Drives a full Wayland `data_offer` + `selection` -> capture -> `selection(nil)` ->
/// vacancy grace -> `claim` cycle so `Daemon` creates a real `ExtDataControlSourceV1`
/// offering `data`, returning `(source_id, weak_payload)`.
fn setup_persisted_entry_via_wayland(
    harness: &mut TestHarness,
    mime: &str,
    data: Vec<u8>,
) -> Result<(u32, Weak<[u8]>)> {
    harness.server.advertise_selection(mime, data)?;
    assert!(
        dispatch_until(harness, Duration::from_secs(2), |h| Ok(h
            .daemon
            .history()
            .iter()
            .next()
            .is_some()))?,
        "entry was not captured into history"
    );

    let weak_payload = {
        let entry = harness
            .daemon
            .history()
            .iter()
            .next()
            .context("missing captured entry")?;
        Arc::downgrade(entry.payload(mime).context("missing captured payload")?)
    };

    harness.server.vacate_selection()?;
    assert!(
        dispatch_until(harness, Duration::from_secs(2), |h| Ok(!h
            .server
            .source_ids
            .is_empty()))?,
        "daemon did not claim persisted selection after vacancy grace"
    );
    let source_id = *harness.server.source_ids.last().context("missing source")?;
    Ok((source_id, weak_payload))
}

#[test]
fn stalled_paste_reader_releases_fd_and_payload_after_deadline() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let (payload, weak_payload) = make_payload(256 * 1024, b'a');
    let (reader, writer) = std::io::pipe()?;

    serve::serve(
        &harness.daemon.loop_handle().clone(),
        payload,
        writer.into(),
    );

    let cleaned_up = dispatch_until(&mut harness, STALL_WAIT_CEILING, |_| {
        Ok(reader_sees_hup(&reader)? && weak_payload.upgrade().is_none())
    })?;

    assert!(
        cleaned_up,
        "stalled paste transfer retained sink FD (hup={}) and payload (strong_count={}) past {:?}",
        reader_sees_hup(&reader)?,
        weak_payload.strong_count(),
        STALL_WAIT_CEILING
    );
    Ok(())
}

#[test]
fn partially_drained_stalled_reader_releases_fd_and_payload_after_deadline() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let (payload, weak_payload) = make_payload(512 * 1024, b'b');
    let (mut reader, writer) = std::io::pipe()?;

    serve::serve(
        &harness.daemon.loop_handle().clone(),
        payload,
        writer.into(),
    );

    // Drain only the initial pipe buffer so calloop wakes up, pours another chunk,
    // hits WouldBlock again, and then the reader stalls indefinitely.
    read_initial_chunk(&mut reader)?;
    harness.dispatch(Duration::from_millis(20))?;

    let cleaned_up = dispatch_until(&mut harness, STALL_WAIT_CEILING, |_| {
        Ok(reader_sees_hup(&reader)? && weak_payload.upgrade().is_none())
    })?;

    assert!(
        cleaned_up,
        "partially drained stalled reader retained sink FD (hup={}) and payload (strong_count={}) past {:?}",
        reader_sees_hup(&reader)?,
        weak_payload.strong_count(),
        STALL_WAIT_CEILING
    );
    Ok(())
}

#[test]
fn many_stalled_paste_readers_do_not_retain_fds_or_payloads() -> Result<()> {
    const COUNT: usize = 64;
    let mut harness = TestHarness::new()?;
    let mut readers = Vec::with_capacity(COUNT);
    let mut weaks = Vec::with_capacity(COUNT);

    let handle = harness.daemon.loop_handle().clone();
    for i in 0..COUNT {
        let (payload, weak) = make_payload(128 * 1024, (i & 0xff) as u8);
        let (reader, writer) = std::io::pipe()?;
        serve::serve(&handle, payload, writer.into());
        readers.push(reader);
        weaks.push(weak);
    }

    let all_released = dispatch_until(&mut harness, STALL_WAIT_CEILING, |_| {
        for reader in &readers {
            if !reader_sees_hup(reader)? {
                return Ok(false);
            }
        }
        Ok(weaks.iter().all(|w| w.upgrade().is_none()))
    })?;

    let mut retained_fds = 0;
    for reader in &readers {
        retained_fds += usize::from(!reader_sees_hup(reader)?);
    }
    let retained_payloads = weaks.iter().filter(|w| w.upgrade().is_some()).count();
    assert!(
        all_released,
        "retained {retained_fds}/{COUNT} write FDs and {retained_payloads}/{COUNT} payloads after {:?}",
        STALL_WAIT_CEILING
    );
    Ok(())
}

#[test]
fn slow_active_paste_reader_completes_without_truncation() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let total_bytes = 512 * 1024;
    let expected = vec![0x5a; total_bytes];
    let payload: Arc<[u8]> = expected.clone().into();
    let weak_payload = Arc::downgrade(&payload);
    let (mut reader, writer) = std::io::pipe()?;

    serve::serve(
        &harness.daemon.loop_handle().clone(),
        payload,
        writer.into(),
    );

    // Spread the transfer over 1.44 seconds regardless of the pipe capacity.
    let reader_thread = thread::spawn(move || {
        let mut received = Vec::with_capacity(total_bytes);
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
            thread::sleep(Duration::from_millis(1440).mul_f64(n as f64 / total_bytes as f64));
        }
        std::io::Result::Ok(received)
    });

    let finished = dispatch_until(&mut harness, Duration::from_secs(5), |_| {
        Ok(reader_thread.is_finished() && weak_payload.upgrade().is_none())
    })?;
    assert!(finished, "slow active transfer did not finish within 5s");

    let received = reader_thread
        .join()
        .map_err(|_| anyhow::anyhow!("reader panicked"))??;
    assert_eq!(received.len(), expected.len());
    assert_eq!(received, expected);
    assert!(weak_payload.upgrade().is_none());
    Ok(())
}

#[test]
fn a_reader_draining_less_than_one_page_per_second_keeps_the_transfer() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let expected = vec![0x42; 256 * 1024];
    let (mut reader, writer) = std::io::pipe()?;
    serve::serve(
        harness.daemon.loop_handle(),
        Arc::from(expected.as_slice()),
        writer.into(),
    );

    let reader_thread = thread::spawn(move || {
        let mut prefix = [0; 256];
        let mut received = Vec::new();
        for _ in 0..14 {
            reader.read_exact(&mut prefix)?;
            received.extend_from_slice(&prefix);
            thread::sleep(Duration::from_millis(100));
        }
        reader.read_to_end(&mut received)?;
        std::io::Result::Ok(received)
    });
    assert!(dispatch_until(&mut harness, STALL_WAIT_CEILING, |_| {
        Ok(reader_thread.is_finished())
    })?);
    let received = reader_thread
        .join()
        .map_err(|_| anyhow::anyhow!("reader panicked"))??;
    assert_eq!(received.len(), expected.len());
    assert_eq!(received, expected);
    Ok(())
}

#[test]
fn closed_paste_reader_drops_fd_and_payload_immediately() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let (payload, weak_payload) = make_payload(256 * 1024, b'c');
    let (reader, writer) = std::io::pipe()?;

    serve::serve(
        &harness.daemon.loop_handle().clone(),
        payload,
        writer.into(),
    );
    drop(reader);

    let dropped = dispatch_until(&mut harness, Duration::from_millis(500), |_| {
        Ok(weak_payload.upgrade().is_none())
    })?;
    assert!(
        dropped,
        "payload remained retained after reader closed pipe"
    );
    Ok(())
}

#[test]
fn wayland_send_stalled_reader_releases_payload_after_source_cancelled_and_history_clear()
-> Result<()> {
    let mut harness = TestHarness::new()?;
    let mime = "text/plain;charset=utf-8";
    let (source_id, weak_payload) =
        setup_persisted_entry_via_wayland(&mut harness, mime, vec![b'w'; 256 * 1024])?;

    let (reader, writer) = std::io::pipe()?;
    harness
        .server
        .send_source_send(source_id, mime, writer.as_fd())?;
    drop(writer);
    harness.dispatch(Duration::from_millis(20))?;

    // Another app replaces the clipboard and the user clears history: the Entry is gone
    // from History and the ExtDataControlSourceV1 is cancelled and destroyed.
    harness.server.send_source_cancelled(source_id)?;
    harness.daemon.clear();
    harness.dispatch(Duration::from_millis(20))?;
    harness.dispatch(Duration::from_millis(20))?;

    assert!(
        harness.server.destroyed_ids.contains(&source_id),
        "expected cancelled source {source_id} to be destroyed"
    );

    let cleaned_up = dispatch_until(&mut harness, STALL_WAIT_CEILING, |_| {
        Ok(reader_sees_hup(&reader)? && weak_payload.upgrade().is_none())
    })?;

    assert!(
        cleaned_up,
        "cancelled & cleared entry's payload (strong_count={}) and sink FD (hup={}) remained pinned by stalled Wayland Send reader after {:?}",
        weak_payload.strong_count(),
        reader_sees_hup(&reader)?,
        STALL_WAIT_CEILING
    );
    Ok(())
}

#[test]
fn wayland_send_unknown_mime_drops_fd_immediately() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let mime = "text/plain;charset=utf-8";
    let (source_id, _weak) =
        setup_persisted_entry_via_wayland(&mut harness, mime, vec![b'u'; 128 * 1024])?;

    let (reader, writer) = std::io::pipe()?;
    harness
        .server
        .send_source_send(source_id, "image/png", writer.as_fd())?;
    drop(writer);

    let closed = dispatch_until(&mut harness, Duration::from_millis(300), |_| {
        reader_sees_hup(&reader)
    })?;
    assert!(closed, "unknown mime fd was not closed immediately");
    Ok(())
}

#[test]
fn wayland_send_active_transfer_survives_source_cancelled() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let mime = "text/plain;charset=utf-8";
    let total = 512 * 1024;
    let expected = vec![0x33; total];
    let (source_id, weak_payload) =
        setup_persisted_entry_via_wayland(&mut harness, mime, expected.clone())?;

    let (mut reader, writer) = std::io::pipe()?;
    harness
        .server
        .send_source_send(source_id, mime, writer.as_fd())?;
    drop(writer);
    harness.dispatch(Duration::from_millis(20))?;

    // Reader drains first chunk, then source is cancelled mid-transfer.
    let first = read_initial_chunk(&mut reader)?;
    harness.server.send_source_cancelled(source_id)?;
    harness.daemon.clear();
    harness.dispatch(Duration::from_millis(20))?;

    let reader_thread = thread::spawn(move || {
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest)?;
        std::io::Result::Ok(rest)
    });

    let finished = dispatch_until(&mut harness, Duration::from_secs(3), |_| {
        Ok(reader_thread.is_finished() && weak_payload.upgrade().is_none())
    })?;
    assert!(
        finished,
        "in-flight active transfer did not complete after source cancellation"
    );

    let mut received = first;
    received.extend_from_slice(
        &reader_thread
            .join()
            .map_err(|_| anyhow::anyhow!("reader panicked"))??,
    );
    assert_eq!(received.len(), expected.len());
    assert_eq!(received, expected);
    Ok(())
}

#[test]
fn expired_timer_and_writable_pipe_in_same_dispatch_completes_transfer() -> Result<()> {
    let mut harness = TestHarness::new()?;
    let total = 256 * 1024;
    let expected = vec![0x42; total];
    let payload: Arc<[u8]> = expected.clone().into();
    let weak_payload = Arc::downgrade(&payload);
    let (mut reader, writer) = std::io::pipe()?;

    serve::serve(
        &harness.daemon.loop_handle().clone(),
        payload,
        writer.into(),
    );

    // Let the inactivity timer expire in wall-clock time, then drain space in
    // the pipe right before the next dispatch so both the expired timer and
    // writable pipe readiness occur in the same event-loop cycle.
    thread::sleep(Duration::from_millis(1100));
    let first = read_initial_chunk(&mut reader)?;

    harness.dispatch(Duration::from_millis(20))?;
    assert!(
        !reader_sees_hup(&reader)? && weak_payload.strong_count() == 1,
        "healthy transfer was prematurely aborted when timer expired alongside writable pipe"
    );

    let reader_thread = thread::spawn(move || {
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest)?;
        std::io::Result::Ok(rest)
    });

    let finished = dispatch_until(&mut harness, Duration::from_secs(3), |_| {
        Ok(reader_thread.is_finished() && weak_payload.upgrade().is_none())
    })?;
    assert!(
        finished,
        "transfer did not finish after surviving expired timer"
    );

    let mut received = first;
    received.extend_from_slice(
        &reader_thread
            .join()
            .map_err(|_| anyhow::anyhow!("reader panicked"))??,
    );
    assert_eq!(received, expected);
    Ok(())
}
