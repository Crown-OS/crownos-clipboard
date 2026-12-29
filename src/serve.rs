//! Answers a paste from a cached payload without ever blocking the loop: what
//! does not fit in the pipe now is written as the reader drains it, and stalled
//! readers are dropped after an inactivity timeout.

use std::{
    fs::File,
    io,
    os::fd::OwnedFd,
    sync::Arc,
    time::{Duration, Instant},
};

use calloop::{
    EventSource, Interest, LoopHandle, Mode, Poll, PostAction, Readiness, Token, TokenFactory,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};

use crate::{
    Daemon, Result,
    util::pipe::{self, Flow},
};

/// Check for progress after one second. A reader can consume part of a pipe
/// page without freeing enough space for the next write.
const STALL_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PourOutcome {
    Progressed,
    Stalled,
    Finished,
}

pub fn serve(handle: &LoopHandle<'static, Daemon>, payload: Arc<[u8]>, sink: OwnedFd) {
    if let Err(error) = start(handle, payload, sink) {
        log::debug!("a paste went unanswered: {error}");
    }
}

fn start(handle: &LoopHandle<'static, Daemon>, payload: Arc<[u8]>, sink: OwnedFd) -> Result<()> {
    let sink = File::from(sink);
    pipe::set_nonblocking(&sink)?;
    let mut written = 0;
    if pipe::pour(&sink, &payload, &mut written)? == Flow::Done {
        return Ok(());
    }
    let transfer = OutgoingTransfer::new(sink, payload, written);
    handle
        .insert_source(transfer, |_, _, _| {})
        .map_err(|error| error.error)?;
    Ok(())
}

struct OutgoingTransfer {
    sink: Generic<File>,
    deadline: Timer,
    payload: Arc<[u8]>,
    written: usize,
    buffered: u64,
    last_progress: Instant,
}

impl OutgoingTransfer {
    fn new(sink: File, payload: Arc<[u8]>, written: usize) -> Self {
        let now = Instant::now();
        Self {
            sink: Generic::new(sink, Interest::WRITE, Mode::Level),
            deadline: Timer::from_deadline(now.checked_add(STALL_TIMEOUT).unwrap_or(now)),
            payload,
            written,
            buffered: written as u64,
            last_progress: now,
        }
    }
}

fn try_pour(
    file: &File,
    payload: &[u8],
    written: &mut usize,
    buffered: &mut u64,
    last_progress: &mut Instant,
) -> PourOutcome {
    let before = *written;
    match pipe::pour(file, payload, written) {
        Ok(Flow::WouldBlock) => {
            let queued = rustix::io::ioctl_fionread(file).ok();
            let drained = queued.is_some_and(|bytes| bytes < *buffered);
            if let Some(bytes) = queued {
                *buffered = bytes;
            }
            if *written == before && !drained {
                return PourOutcome::Stalled;
            }
            *last_progress = Instant::now();
            PourOutcome::Progressed
        }
        Ok(Flow::Done) => PourOutcome::Finished,
        Err(error) => {
            log::debug!("the paste reader went away: {error}");
            PourOutcome::Finished
        }
    }
}

fn handle_deadline(
    sink: &File,
    payload: &[u8],
    written: &mut usize,
    buffered: &mut u64,
    last_progress: &mut Instant,
) -> (TimeoutAction, bool) {
    if let Some(deadline) = last_progress.checked_add(STALL_TIMEOUT)
        && Instant::now() < deadline
    {
        return (TimeoutAction::ToInstant(deadline), false);
    }

    // If the deadline fired before/alongside a writable event (or the reader
    // drained space just as the timer elapsed), try pouring once before
    // abandoning the transfer.
    match try_pour(sink, payload, written, buffered, last_progress) {
        PourOutcome::Progressed => match last_progress.checked_add(STALL_TIMEOUT) {
            Some(next) => (TimeoutAction::ToInstant(next), false),
            None => (TimeoutAction::Drop, true),
        },
        PourOutcome::Finished => (TimeoutAction::Drop, true),
        PourOutcome::Stalled => {
            log::debug!("the paste reader stalled; dropping transfer");
            (TimeoutAction::Drop, true)
        }
    }
}

impl EventSource for OutgoingTransfer {
    type Event = ();
    type Metadata = ();
    type Ret = ();
    type Error = io::Error;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        _: F,
    ) -> std::result::Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        let mut sink_finished = false;
        let payload = &self.payload;
        let written = &mut self.written;
        let buffered = &mut self.buffered;
        let last_progress = &mut self.last_progress;

        self.sink.process_events(readiness, token, |_, file| {
            if try_pour(file, payload, written, buffered, last_progress) == PourOutcome::Finished {
                sink_finished = true;
                Ok(PostAction::Remove)
            } else {
                Ok(PostAction::Continue)
            }
        })?;
        if sink_finished {
            return Ok(PostAction::Remove);
        }

        let mut timer_remove = false;
        let sink_file = self.sink.get_ref();
        self.deadline.process_events(readiness, token, |_, _| {
            let (action, remove) =
                handle_deadline(sink_file, payload, written, buffered, last_progress);
            timer_remove = remove;
            action
        })?;

        if timer_remove {
            return Ok(PostAction::Remove);
        }
        Ok(PostAction::Continue)
    }

    fn register(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.sink.register(poll, token_factory)?;
        if let Err(error) = self.deadline.register(poll, token_factory) {
            let _ = self.sink.unregister(poll);
            return Err(error);
        }
        Ok(())
    }

    fn reregister(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.sink.reregister(poll, token_factory)?;
        self.deadline.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        let sink_res = self.sink.unregister(poll);
        let deadline_res = self.deadline.unregister(poll);
        sink_res.and(deadline_res)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[test]
    fn deadline_reschedules_when_progress_was_recent() -> io::Result<()> {
        let (_reader, writer) = std::io::pipe()?;
        let sink = File::from(OwnedFd::from(writer));
        pipe::set_nonblocking(&sink)?;
        let payload = vec![1u8; 1024];
        let mut written = 0;
        let mut buffered = written as u64;
        let mut last_progress = Instant::now();

        let (action, remove) = handle_deadline(
            &sink,
            &payload,
            &mut written,
            &mut buffered,
            &mut last_progress,
        );
        assert!(!remove);
        assert!(matches!(action, TimeoutAction::ToInstant(_)));
        assert_eq!(written, 0);
        Ok(())
    }

    #[test]
    fn expired_deadline_pours_and_reschedules_when_pipe_became_writable() -> io::Result<()> {
        let (mut reader, writer) = std::io::pipe()?;
        let sink = File::from(OwnedFd::from(writer));
        pipe::set_nonblocking(&sink)?;
        let payload = vec![0x7au8; 256 * 1024];
        let mut written = 0;
        assert_eq!(pipe::pour(&sink, &payload, &mut written)?, Flow::WouldBlock);
        let initial_written = written;
        assert!(initial_written > 0 && initial_written < payload.len());

        // Drain the pipe so it is writable while the timer looks expired.
        let mut received = vec![0u8; initial_written];
        reader.read_exact(&mut received)?;

        let mut buffered = written as u64;
        let mut last_progress = Instant::now() - STALL_TIMEOUT - Duration::from_millis(20);
        let (action, remove) = handle_deadline(
            &sink,
            &payload,
            &mut written,
            &mut buffered,
            &mut last_progress,
        );
        assert!(!remove);
        assert!(matches!(action, TimeoutAction::ToInstant(_)));
        assert!(written > initial_written);
        assert!(last_progress.elapsed() < Duration::from_millis(500));

        let mut buf = vec![0u8; 64 * 1024];
        while written < payload.len() {
            let n = reader.read(&mut buf)?;
            received.extend_from_slice(&buf[..n]);
            last_progress = Instant::now() - STALL_TIMEOUT - Duration::from_millis(20);
            let (action, remove) = handle_deadline(
                &sink,
                &payload,
                &mut written,
                &mut buffered,
                &mut last_progress,
            );
            if remove {
                assert!(matches!(action, TimeoutAction::Drop));
                break;
            }
        }
        drop(sink);
        reader.read_to_end(&mut received)?;
        assert_eq!(received, payload);
        Ok(())
    }

    #[test]
    fn expired_deadline_drops_when_pipe_is_still_full() -> io::Result<()> {
        let (_reader, writer) = std::io::pipe()?;
        let sink = File::from(OwnedFd::from(writer));
        pipe::set_nonblocking(&sink)?;
        let payload = vec![0x55u8; 256 * 1024];
        let mut written = 0;
        assert_eq!(pipe::pour(&sink, &payload, &mut written)?, Flow::WouldBlock);

        let mut buffered = written as u64;
        let mut last_progress = Instant::now() - STALL_TIMEOUT - Duration::from_millis(20);
        let (action, remove) = handle_deadline(
            &sink,
            &payload,
            &mut written,
            &mut buffered,
            &mut last_progress,
        );
        assert!(remove);
        assert!(matches!(action, TimeoutAction::Drop));
        Ok(())
    }
}
