//! Reproducible end-to-end test on an isolated headless Sway compositor
//! exercising custom `max_history_mib` eviction, oversized entry handling,
//! Wayland persistence after clients exit, and live `crownos-clipboard` IPC.
//!
//! Requires `sway`, `wl-copy`, and `wl-paste` in `PATH`. Kept `#[ignore]` so
//! headless CI environments without Sway can run `cargo test --all`, and run
//! explicitly with:
//! `cargo test --test e2e_memory_budget -- --ignored --nocapture`

use std::{
    fs::{self, File},
    io::Read,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use crownos_clipboard::{Changed, Client, EntrySummary, protocol};
use rustix::fs::{MemfdFlags, memfd_create};

const KIB: usize = 1024;
const IPC_TIMEOUT: Duration = Duration::from_secs(3);
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_STEP: Duration = Duration::from_millis(20);

static SEQ: AtomicU64 = AtomicU64::new(0);

struct IsolatedEnv {
    root: PathBuf,
    run_dir: PathBuf,
    config_dir: PathBuf,
    sway_log: PathBuf,
    daemon_log: PathBuf,
}

impl IsolatedEnv {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "crownos-clipboard-e2e-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let run_dir = root.join("run");
        let config_dir = root.join("config");
        fs::create_dir_all(&run_dir).expect("create isolated XDG_RUNTIME_DIR");
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 isolated XDG_RUNTIME_DIR");
        fs::create_dir_all(&config_dir).expect("create isolated CROWN_CONFIG_DIR");
        fs::write(root.join("sway.conf"), "xwayland disable\n").expect("write sway.conf");

        Self {
            sway_log: root.join("sway.log"),
            daemon_log: root.join("daemon.log"),
            root,
            run_dir,
            config_dir,
        }
    }

    fn write_clipboard_config(&self, max_history_mib: u32) {
        let contents = format!(
            "(\n    history_size: 50,\n    max_entry_mib: 16,\n    max_history_mib: {max_history_mib},\n    persist_primary: false,\n)\n"
        );
        fs::write(self.config_dir.join("clipboard.ron"), contents).expect("write clipboard.ron");
    }

    fn ipc_dir(&self) -> PathBuf {
        self.run_dir.join("crownos")
    }

    fn temp_file(&self, prefix: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        self.root.join(format!("{prefix}-{id}"))
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ChildGuard {
    name: &'static str,
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(name: &'static str, mut child: Child) -> Self {
        let _ = child.try_wait();
        Self {
            name,
            child: Some(child),
        }
    }

    fn assert_running(&mut self, log_path: &Path) {
        if let Some(child) = &mut self.child
            && let Some(status) = child.try_wait().expect("poll child status")
        {
            self.child = None;
            let log = fs::read_to_string(log_path).unwrap_or_default();
            panic!("{} exited early with {status}; log:\n{log}", self.name);
        }
    }

    fn wait_with_timeout(&mut self, timeout: Duration, err_path: Option<&Path>) -> ExitStatus {
        let Some(child) = &mut self.child else {
            panic!("{} was already reaped", self.name);
        };
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("poll child status") {
                self.child = None;
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.stop_bounded(KILL_TIMEOUT);
                let err = err_path
                    .and_then(|path| fs::read_to_string(path).ok())
                    .unwrap_or_default();
                panic!("{} timed out after {timeout:?}; stderr:\n{err}", self.name);
            }
            thread::sleep(POLL_STEP);
        }
    }

    fn stop_bounded(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let mut child = self.child.take()?;
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        let _ = child.kill();
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(POLL_STEP),
                _ => return None,
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.stop_bounded(KILL_TIMEOUT);
    }
}

fn require_tool(name: &str) {
    let found = std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            let candidate = dir.join(name);
            fs::metadata(&candidate)
                .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        })
    });
    assert!(
        found,
        "missing required executable `{name}` in PATH for isolated Wayland E2E test"
    );
}

fn wait_until<T>(what: &str, log_path: Option<&Path>, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if let Some(value) = check() {
            return value;
        }
        if Instant::now() >= deadline {
            let log = log_path
                .and_then(|path| fs::read_to_string(path).ok())
                .unwrap_or_default();
            panic!("timed out waiting for {what}; log:\n{log}");
        }
        thread::sleep(POLL_STEP);
    }
}

fn wait_for_log(log_path: &Path, needle: &str, daemon: &mut ChildGuard) {
    wait_until(&format!("log line `{needle}`"), Some(log_path), || {
        daemon.assert_running(log_path);
        let text = fs::read_to_string(log_path).ok()?;
        text.contains(needle).then_some(())
    });
}

fn is_unix_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

fn find_wayland_socket(run_dir: &Path) -> Option<String> {
    let mut candidates: Vec<String> = fs::read_dir(run_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("wayland-") || name.ends_with(".lock") {
                return None;
            }
            is_unix_socket(&entry.path()).then_some(name)
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

fn spawn_isolated_sway(env: &IsolatedEnv) -> (ChildGuard, String) {
    let log = File::create(&env.sway_log).expect("create sway log");
    let err = log.try_clone().expect("clone sway log");
    let sway = Command::new("sway")
        .arg("-c")
        .arg(env.root.join("sway.conf"))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env("XDG_RUNTIME_DIR", &env.run_dir)
        .env("WLR_BACKENDS", "headless")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err))
        .spawn()
        .expect("spawn headless sway");
    let mut guard = ChildGuard::spawn("headless sway", sway);
    let display = wait_until("headless sway socket", Some(&env.sway_log), || {
        guard.assert_running(&env.sway_log);
        find_wayland_socket(&env.run_dir)
    });
    (guard, display)
}

fn spawn_isolated_daemon(env: &IsolatedEnv, wayland_display: &str) -> ChildGuard {
    let log = File::create(&env.daemon_log).expect("create daemon log");
    let err = log.try_clone().expect("clone daemon log");
    let bin = env!("CARGO_BIN_EXE_crownos-clipboard");
    let daemon = Command::new(bin)
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env("XDG_RUNTIME_DIR", &env.run_dir)
        .env("WAYLAND_DISPLAY", wayland_display)
        .env("CROWN_CONFIG_DIR", &env.config_dir)
        .env("RUST_LOG", "debug")
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err))
        .spawn()
        .expect("spawn crownos-clipboard");
    let mut guard = ChildGuard::spawn("crownos-clipboard", daemon);

    let sock_path = env.ipc_dir().join("crownos-clipboard.sock");
    wait_until(
        "crownos-clipboard IPC socket",
        Some(&env.daemon_log),
        || {
            guard.assert_running(&env.daemon_log);
            is_unix_socket(&sock_path).then_some(())
        },
    );
    guard
}

fn spawn_wl_copy(
    env: &IsolatedEnv,
    wayland_display: &str,
    payload: &[u8],
) -> (ChildGuard, PathBuf) {
    let input_path = env.temp_file("wl-copy-in");
    let log_path = env.temp_file("wl-copy-log");
    fs::write(&input_path, payload).expect("write wl-copy input file");
    let input = File::open(&input_path).expect("open wl-copy input file");
    let err_log = File::create(&log_path).expect("create wl-copy log");

    let copier = Command::new("wl-copy")
        .arg("--foreground")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env("XDG_RUNTIME_DIR", &env.run_dir)
        .env("WAYLAND_DISPLAY", wayland_display)
        .stdin(Stdio::from(input))
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_log))
        .spawn()
        .expect("spawn wl-copy");
    (ChildGuard::spawn("wl-copy", copier), log_path)
}

fn copy_and_exit_retained(
    env: &IsolatedEnv,
    wayland_display: &str,
    daemon: &mut ChildGuard,
    client: &mut Client,
    payload: &[u8],
    expected_id: u64,
) {
    let (mut copier, copier_log) = spawn_wl_copy(env, wayland_display, payload);

    wait_until(
        &format!("IPC capture of entry {expected_id}"),
        Some(&env.daemon_log),
        || {
            daemon.assert_running(&env.daemon_log);
            copier.assert_running(&copier_log);
            let list = list_entries(client);
            (list.first().map(|e| e.id) == Some(expected_id)).then_some(())
        },
    );

    assert!(
        copier.stop_bounded(KILL_TIMEOUT).is_some(),
        "wl-copy did not exit within {KILL_TIMEOUT:?} after kill"
    );
    wait_for_log(
        &env.daemon_log,
        &format!("offering entry {expected_id} as the Clipboard selection"),
        daemon,
    );
}

fn copy_and_exit_oversized(
    env: &IsolatedEnv,
    wayland_display: &str,
    daemon: &mut ChildGuard,
    payload: &[u8],
    expected_id: u64,
    budget_bytes: usize,
) {
    let (mut copier, copier_log) = spawn_wl_copy(env, wayland_display, payload);

    let needle = format!(
        "entry {expected_id} ({} bytes) exceeds the {budget_bytes}-byte history budget; not retaining in history",
        payload.len()
    );
    wait_until(
        &format!("log line `{needle}`"),
        Some(&env.daemon_log),
        || {
            daemon.assert_running(&env.daemon_log);
            copier.assert_running(&copier_log);
            let text = fs::read_to_string(&env.daemon_log).ok()?;
            text.contains(&needle).then_some(())
        },
    );

    assert!(
        copier.stop_bounded(KILL_TIMEOUT).is_some(),
        "wl-copy did not exit within {KILL_TIMEOUT:?} after kill"
    );
    wait_for_log(
        &env.daemon_log,
        &format!("offering entry {expected_id} as the Clipboard selection"),
        daemon,
    );
}

fn paste_bytes(env: &IsolatedEnv, wayland_display: &str) -> Vec<u8> {
    let out_path = env.temp_file("wl-paste-out");
    let err_path = env.temp_file("wl-paste-err");
    let out_file = File::create(&out_path).expect("create wl-paste stdout file");
    let err_file = File::create(&err_path).expect("create wl-paste stderr file");

    let child = Command::new("wl-paste")
        .arg("--no-newline")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env("XDG_RUNTIME_DIR", &env.run_dir)
        .env("WAYLAND_DISPLAY", wayland_display)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .expect("spawn wl-paste");
    let mut guard = ChildGuard::spawn("wl-paste", child);
    let status = guard.wait_with_timeout(WAIT_TIMEOUT, Some(&err_path));
    assert!(
        status.success(),
        "wl-paste failed ({status}): {}",
        fs::read_to_string(&err_path).unwrap_or_default()
    );
    fs::read(&out_path).expect("read wl-paste output")
}

fn list_entries(client: &mut Client) -> Vec<EntrySummary> {
    let pending = client.list().expect("send list");
    client.wait(pending, Some(IPC_TIMEOUT)).expect("wait list")
}

fn drain_changed_events(client: &mut Client) -> usize {
    let _ = client.handle_readable();
    let mut count = 0;
    while let Some(protocol::Event::Changed(_)) = client.next_event() {
        count += 1;
    }
    count
}

#[test]
#[ignore = "requires sway, wl-copy, and wl-paste; run with cargo test --test e2e_memory_budget -- --ignored"]
fn isolated_custom_budget_wayland_and_live_ipc_e2e() {
    require_tool("sway");
    require_tool("wl-copy");
    require_tool("wl-paste");

    let env = IsolatedEnv::new();
    env.write_clipboard_config(1);

    let (_sway, wayland_display) = spawn_isolated_sway(&env);
    let mut daemon = spawn_isolated_daemon(&env, &wayland_display);

    let mut client = Client::connect_in(&env.ipc_dir()).expect("connect to isolated IPC");
    client
        .subscribe_blocking::<Changed>(Some(IPC_TIMEOUT))
        .expect("subscribe to Changed events");

    let p1 = vec![b'A'; 600 * KIB];
    let p2 = vec![b'B'; 600 * KIB];
    let p3 = vec![b'C'; 1536 * KIB];
    let p4 = vec![b'D'; 300 * KIB];
    let p5 = vec![b'E'; 300 * KIB];

    // 1. Entry 1 fits in the 1 MiB budget and outlives wl-copy.
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p1, 1);
    assert_eq!(paste_bytes(&env, &wayland_display), p1);
    assert!(drain_changed_events(&mut client) >= 1);

    // 2. Entry 2 (600 KiB) triggers oldest-first eviction of entry 1 (600 + 600 > 1024 KiB).
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p2, 2);
    assert_eq!(paste_bytes(&env, &wayland_display), p2);
    assert!(drain_changed_events(&mut client) >= 1);
    let list = list_entries(&mut client);
    assert_eq!(
        list.iter().map(|e| (e.id, e.bytes)).collect::<Vec<_>>(),
        vec![(2, p2.len() as u64)]
    );

    // 3. Entry 3 (1.5 MiB) exceeds max_history_mib (1 MiB) while staying within max_entry_mib (16 MiB):
    //    it must NOT enter history or evict entry 2, yet it persists as the active clipboard.
    copy_and_exit_oversized(&env, &wayland_display, &mut daemon, &p3, 3, 1024 * KIB);
    assert_eq!(paste_bytes(&env, &wayland_display), p3);
    // `list_entries` round-trips through the daemon event loop after capture,
    // acting as a FIFO barrier for any `Changed` broadcast.
    let list = list_entries(&mut client);
    assert_eq!(
        list.iter().map(|e| (e.id, e.bytes)).collect::<Vec<_>>(),
        vec![(2, p2.len() as u64)]
    );
    assert_eq!(
        drain_changed_events(&mut client),
        0,
        "oversized copy must not emit a spurious Changed event"
    );

    // 4. Live IPC `get` retrieves entry 2's exact payload into a memfd.
    let sink = memfd_create("e2e-get", MemfdFlags::CLOEXEC).expect("create memfd");
    let reader = sink.try_clone().expect("clone memfd");
    let pending = client.get(2, sink).expect("send get(2)");
    let mime = client
        .wait(pending, Some(IPC_TIMEOUT))
        .expect("wait get(2)");
    assert!(!mime.is_empty());
    let mut fetched = Vec::new();
    File::from(reader)
        .read_to_end(&mut fetched)
        .expect("read memfd");
    assert_eq!(fetched, p2);

    // 5. Deleting entry 2 empties history while keeping active clipboard entry 3 pasteable.
    let pending = client.delete(2).expect("send delete(2)");
    client
        .wait(pending, Some(IPC_TIMEOUT))
        .expect("wait delete(2)");
    assert!(list_entries(&mut client).is_empty());
    assert!(drain_changed_events(&mut client) >= 1);
    assert_eq!(paste_bytes(&env, &wayland_display), p3);

    // 6. Populate entries 4 and 5, promote entry 4 via IPC `select(4)`, and verify Wayland paste switches.
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p4, 4);
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p5, 5);
    assert!(drain_changed_events(&mut client) >= 2);

    let pending = client.select(4).expect("send select(4)");
    client
        .wait(pending, Some(IPC_TIMEOUT))
        .expect("wait select(4)");
    let list = list_entries(&mut client);
    assert_eq!(list.iter().map(|e| e.id).collect::<Vec<_>>(), vec![4, 5]);
    assert!(drain_changed_events(&mut client) >= 1);
    wait_for_log(
        &env.daemon_log,
        "offering entry 4 as the Clipboard selection",
        &mut daemon,
    );
    assert_eq!(paste_bytes(&env, &wayland_display), p4);

    // 7. Clear empties retained history cleanly.
    let pending = client.clear().expect("send clear");
    client.wait(pending, Some(IPC_TIMEOUT)).expect("wait clear");
    assert!(list_entries(&mut client).is_empty());
    assert!(drain_changed_events(&mut client) >= 1);

    drop(client);
    daemon.assert_running(&env.daemon_log);
}

#[test]
fn find_wayland_socket_ignores_lock_files_and_non_sockets() {
    let env = IsolatedEnv::new();
    fs::write(env.run_dir.join("wayland-0.lock"), b"").expect("create lock file");
    fs::write(env.run_dir.join("wayland-0"), b"not a socket").expect("create regular file");
    fs::create_dir(env.run_dir.join("wayland-2")).expect("create directory");

    assert_eq!(find_wayland_socket(&env.run_dir), None);

    let _listener =
        UnixListener::bind(env.run_dir.join("wayland-1")).expect("bind real unix socket");
    assert_eq!(
        find_wayland_socket(&env.run_dir),
        Some("wayland-1".to_owned())
    );
}

#[test]
fn child_guard_stop_bounded_kills_and_reaps_process() {
    let child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleep");
    let mut guard = ChildGuard::spawn("sleep", child);
    let status = guard.stop_bounded(KILL_TIMEOUT);
    assert!(status.is_some(), "sleep should be killed and reaped");
}
