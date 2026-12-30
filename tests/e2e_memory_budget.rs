//! Reproducible end-to-end test on an isolated headless Sway compositor
//! exercising custom `max_history_mib` eviction, oversized entry handling,
//! Wayland persistence after clients exit, and live `crownos-clipboard` IPC.
//!
//! Requires `sway`, `wl-copy`, and `wl-paste` in `PATH`. Kept `#[ignore]` so
//! headless CI environments without Sway can run `cargo test --all`, and run
//! explicitly with:
//! `cargo test --test e2e_memory_budget -- --ignored --nocapture`

use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, File},
    io::{ErrorKind, Read},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, PermissionsExt},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use crownos_clipboard::{Changed, Client, EntrySummary, protocol};
use rustix::fs::{MemfdFlags, memfd_create};

const KIB: usize = 1024;
const IPC_TIMEOUT: Duration = Duration::from_secs(3);
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_STEP: Duration = Duration::from_millis(20);
/// Linux `sockaddr_un.sun_path` is 108 bytes including the trailing NUL.
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 107;
const MAX_CREATE_ATTEMPTS: usize = 64;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct IsolatedEnv {
    root: PathBuf,
    run_dir: PathBuf,
    config_dir: PathBuf,
    sway_log: PathBuf,
    daemon_log: PathBuf,
}

impl IsolatedEnv {
    fn new() -> anyhow::Result<Self> {
        let preferred = std::env::temp_dir();
        let fallback = Path::new("/tmp");
        let mut bases = vec![preferred.as_path()];
        if preferred != fallback {
            bases.push(fallback);
        }
        Self::try_new_in(&bases).map_err(anyhow::Error::msg)
    }

    fn try_new_in(bases: &[&Path]) -> Result<Self, String> {
        let mut errors = Vec::new();
        for &base in bases {
            if !base.is_dir() {
                errors.push(format!("{} is not an existing directory", base.display()));
                continue;
            }
            match Self::create_in(base) {
                Ok(env) => return Ok(env),
                Err(err) => errors.push(err),
            }
        }
        Err(format!(
            "cannot create isolated runtime directory within Linux's {MAX_UNIX_SOCKET_PATH_BYTES}-byte Unix socket path limit: {}",
            errors.join("; ")
        ))
    }

    fn create_in(base: &Path) -> Result<Self, String> {
        for _ in 0..MAX_CREATE_ATTEMPTS {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = base.join(format!("c{:x}-{:x}", std::process::id(), id));
            let run_dir = root.join("r");
            validate_socket_paths(&run_dir)?;

            match DirBuilder::new().mode(0o700).create(&root) {
                Ok(()) => {
                    let meta = fs::symlink_metadata(&root).map_err(|err| {
                        let _ = fs::remove_dir_all(&root);
                        format!("inspecting {}: {err}", root.display())
                    })?;
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        let _ = fs::remove_dir_all(&root);
                        return Err(format!("{} is not a real directory", root.display()));
                    }
                    let setup = (|| -> std::io::Result<Self> {
                        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
                        DirBuilder::new().mode(0o700).create(&run_dir)?;
                        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700))?;
                        let config_dir = root.join("c");
                        DirBuilder::new().mode(0o700).create(&config_dir)?;
                        fs::write(root.join("sway.conf"), "xwayland disable\n")?;
                        Ok(Self {
                            sway_log: root.join("sway.log"),
                            daemon_log: root.join("daemon.log"),
                            root: root.clone(),
                            run_dir,
                            config_dir,
                        })
                    })();
                    return setup.map_err(|err| {
                        let _ = fs::remove_dir_all(&root);
                        format!(
                            "initializing {} under {}: {err}",
                            root.display(),
                            base.display()
                        )
                    });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!("creating {}: {err}", root.display()));
                }
            }
        }
        Err(format!(
            "exhausted {MAX_CREATE_ATTEMPTS} unique directory attempts under {}",
            base.display()
        ))
    }

    fn write_clipboard_config(&self, max_history_mib: u32) -> anyhow::Result<()> {
        let contents = format!(
            "(\n    history_size: 50,\n    max_entry_mib: 16,\n    max_history_mib: {max_history_mib},\n    persist_primary: false,\n)\n"
        );
        fs::write(self.config_dir.join("clipboard.ron"), contents)
            .context("write clipboard.ron")?;
        Ok(())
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

fn validate_socket_paths(run_dir: &Path) -> Result<(), String> {
    let candidates = [
        run_dir.join("wayland-99"),
        run_dir.join("crownos").join("crownos-clipboard.sock"),
        run_dir
            .join("crownos")
            .join(format!(".crownos-clipboard.sock.{}", u32::MAX)),
    ];
    for candidate in &candidates {
        let len = candidate.as_os_str().len();
        if len > MAX_UNIX_SOCKET_PATH_BYTES {
            return Err(format!(
                "socket path {} is {len} bytes, exceeding Linux's {MAX_UNIX_SOCKET_PATH_BYTES}-byte limit",
                candidate.display()
            ));
        }
    }
    Ok(())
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

    fn assert_running(&mut self, log_path: &Path) -> anyhow::Result<()> {
        if let Some(child) = &mut self.child
            && let Some(status) = child.try_wait().context("poll child status")?
        {
            self.child = None;
            let log = fs::read_to_string(log_path).unwrap_or_default();
            anyhow::bail!("{} exited early with {status}; log:\n{log}", self.name);
        }
        Ok(())
    }

    fn wait_with_timeout(
        &mut self,
        timeout: Duration,
        err_path: Option<&Path>,
    ) -> Result<ExitStatus, String> {
        let Some(child) = &mut self.child else {
            return Err(format!("{} was already reaped", self.name));
        };
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|error| format!("poll child status: {error}"))?
            {
                self.child = None;
                return Ok(status);
            }
            if Instant::now() >= deadline {
                let _ = self.stop_bounded(KILL_TIMEOUT);
                let err = err_path
                    .and_then(|path| fs::read_to_string(path).ok())
                    .unwrap_or_default();
                return Err(format!(
                    "{} timed out after {timeout:?}; stderr:\n{err}",
                    self.name
                ));
            }
            thread::sleep(POLL_STEP.min(deadline.saturating_duration_since(Instant::now())));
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
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(
                        POLL_STEP.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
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

fn wait_until<T>(
    what: &str,
    log_path: Option<&Path>,
    mut check: impl FnMut() -> anyhow::Result<Option<T>>,
) -> anyhow::Result<T> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if let Some(value) = check()? {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            let log = log_path
                .and_then(|path| fs::read_to_string(path).ok())
                .unwrap_or_default();
            anyhow::bail!("timed out waiting for {what}; log:\n{log}");
        }
        thread::sleep(POLL_STEP);
    }
}

fn is_unix_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

fn find_wayland_socket(run_dir: &Path) -> Option<String> {
    let mut candidates = BTreeSet::new();
    for entry in fs::read_dir(run_dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("wayland-") && !name.ends_with(".lock") && is_unix_socket(&entry.path())
        {
            candidates.insert(name);
        }
    }
    candidates.into_iter().next()
}

fn spawn_isolated_sway(env: &IsolatedEnv) -> anyhow::Result<(ChildGuard, String)> {
    validate_socket_paths(&env.run_dir)
        .map_err(anyhow::Error::msg)
        .context("runtime socket paths fit Linux limit")?;
    let log = File::create(&env.sway_log).context("create sway log")?;
    let err = log.try_clone().context("clone sway log")?;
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
        .context("spawn headless sway")?;
    let mut guard = ChildGuard::spawn("headless sway", sway);
    let display = wait_until("headless sway socket", Some(&env.sway_log), || {
        guard.assert_running(&env.sway_log)?;
        Ok(find_wayland_socket(&env.run_dir))
    })?;
    Ok((guard, display))
}

fn spawn_isolated_daemon(env: &IsolatedEnv, wayland_display: &str) -> anyhow::Result<ChildGuard> {
    validate_socket_paths(&env.run_dir)
        .map_err(anyhow::Error::msg)
        .context("runtime socket paths fit Linux limit")?;
    let log = File::create(&env.daemon_log).context("create daemon log")?;
    let err = log.try_clone().context("clone daemon log")?;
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
        .context("spawn crownos-clipboard")?;
    let mut guard = ChildGuard::spawn("crownos-clipboard", daemon);

    let sock_path = env.ipc_dir().join("crownos-clipboard.sock");
    wait_until(
        "crownos-clipboard IPC socket",
        Some(&env.daemon_log),
        || {
            guard.assert_running(&env.daemon_log)?;
            Ok(is_unix_socket(&sock_path).then_some(()))
        },
    )?;
    Ok(guard)
}

fn spawn_wl_copy(
    env: &IsolatedEnv,
    wayland_display: &str,
    payload: &[u8],
) -> anyhow::Result<(ChildGuard, PathBuf)> {
    let input_path = env.temp_file("wl-copy-in");
    let log_path = env.temp_file("wl-copy-log");
    fs::write(&input_path, payload).context("write wl-copy input file")?;
    let input = File::open(&input_path).context("open wl-copy input file")?;
    let err_log = File::create(&log_path).context("create wl-copy log")?;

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
        .context("spawn wl-copy")?;
    Ok((ChildGuard::spawn("wl-copy", copier), log_path))
}

fn copy_and_exit_retained(
    env: &IsolatedEnv,
    wayland_display: &str,
    daemon: &mut ChildGuard,
    client: &mut Client,
    payload: &[u8],
    expected_id: u64,
) -> anyhow::Result<()> {
    let (mut copier, copier_log) = spawn_wl_copy(env, wayland_display, payload)?;

    wait_until(
        &format!("IPC capture of entry {expected_id}"),
        Some(&env.daemon_log),
        || {
            daemon.assert_running(&env.daemon_log)?;
            copier.assert_running(&copier_log)?;
            let list = list_entries(client)?;
            Ok((list.first().map(|e| e.id) == Some(expected_id)).then_some(()))
        },
    )?;

    assert!(
        copier.stop_bounded(KILL_TIMEOUT).is_some(),
        "wl-copy did not exit within {KILL_TIMEOUT:?} after kill"
    );
    Ok(())
}

fn copy_and_exit_oversized(
    env: &IsolatedEnv,
    wayland_display: &str,
    daemon: &mut ChildGuard,
    payload: &[u8],
    expected_id: u64,
    budget_bytes: usize,
) -> anyhow::Result<()> {
    let (mut copier, copier_log) = spawn_wl_copy(env, wayland_display, payload)?;

    let needle = format!(
        "entry {expected_id} ({} bytes) exceeds the {budget_bytes}-byte history budget; not retaining in history",
        payload.len()
    );
    wait_until(
        &format!("log line `{needle}`"),
        Some(&env.daemon_log),
        || {
            daemon.assert_running(&env.daemon_log)?;
            copier.assert_running(&copier_log)?;
            let text = fs::read_to_string(&env.daemon_log)?;
            Ok(text.contains(&needle).then_some(()))
        },
    )?;

    assert!(
        copier.stop_bounded(KILL_TIMEOUT).is_some(),
        "wl-copy did not exit within {KILL_TIMEOUT:?} after kill"
    );
    Ok(())
}

fn try_paste_bytes(
    env: &IsolatedEnv,
    wayland_display: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    if timeout.is_zero() {
        return Err("paste budget exhausted".to_owned());
    }
    let out_path = env.temp_file("wl-paste-out");
    let err_path = env.temp_file("wl-paste-err");
    let out_file =
        File::create(&out_path).map_err(|error| format!("create wl-paste stdout file: {error}"))?;
    let err_file =
        File::create(&err_path).map_err(|error| format!("create wl-paste stderr file: {error}"))?;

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
        .map_err(|error| format!("spawn wl-paste: {error}"))?;
    let mut guard = ChildGuard::spawn("wl-paste", child);
    let status = guard.wait_with_timeout(timeout, Some(&err_path))?;
    if !status.success() {
        return Err(format!(
            "wl-paste exited with {status}: {}",
            fs::read_to_string(&err_path).unwrap_or_default().trim()
        ));
    }
    fs::read(&out_path).map_err(|err| format!("reading wl-paste output: {err}"))
}

fn wait_for_paste(
    env: &IsolatedEnv,
    wayland_display: &str,
    daemon: &mut ChildGuard,
    expected: &[u8],
) -> anyhow::Result<()> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    let mut last_note = String::from("no paste attempt completed");
    loop {
        daemon.assert_running(&env.daemon_log)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            match try_paste_bytes(env, wayland_display, remaining) {
                Ok(bytes) if bytes == expected => return Ok(()),
                Ok(bytes) => {
                    last_note = format!(
                        "payload mismatch (got {} bytes, expected {} bytes)",
                        bytes.len(),
                        expected.len()
                    );
                }
                Err(err) => {
                    last_note = err;
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let log = fs::read_to_string(&env.daemon_log).unwrap_or_default();
            anyhow::bail!(
                "timed out waiting for Sway to serve expected {}-byte payload ({last_note}); daemon log:\n{log}",
                expected.len()
            );
        }
        thread::sleep(POLL_STEP.min(deadline.saturating_duration_since(now)));
    }
}

fn list_entries(client: &mut Client) -> anyhow::Result<Vec<EntrySummary>> {
    let pending = client.list().context("send list")?;
    client.wait(pending, Some(IPC_TIMEOUT)).context("wait list")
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
fn isolated_custom_budget_wayland_and_live_ipc_e2e() -> anyhow::Result<()> {
    require_tool("sway");
    require_tool("wl-copy");
    require_tool("wl-paste");

    let env = IsolatedEnv::new()?;
    env.write_clipboard_config(1)?;

    let (_sway, wayland_display) = spawn_isolated_sway(&env)?;
    let mut daemon = spawn_isolated_daemon(&env, &wayland_display)?;

    let mut client = Client::connect_in(&env.ipc_dir()).context("connect to isolated IPC")?;
    client
        .subscribe_blocking::<Changed>(Some(IPC_TIMEOUT))
        .context("subscribe to Changed events")?;

    let p1 = vec![b'A'; 600 * KIB];
    let p2 = vec![b'B'; 600 * KIB];
    let p3 = vec![b'C'; 1536 * KIB];
    let p4 = vec![b'D'; 300 * KIB];
    let p5 = vec![b'E'; 300 * KIB];

    // 1. Entry 1 fits in the 1 MiB budget and outlives wl-copy.
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p1, 1)?;
    wait_for_paste(&env, &wayland_display, &mut daemon, &p1)?;
    assert!(drain_changed_events(&mut client) >= 1);

    // 2. Entry 2 (600 KiB) triggers oldest-first eviction of entry 1 (600 + 600 > 1024 KiB).
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p2, 2)?;
    wait_for_paste(&env, &wayland_display, &mut daemon, &p2)?;
    assert!(drain_changed_events(&mut client) >= 1);
    let list = list_entries(&mut client)?;
    assert_eq!(
        list.iter().map(|e| (e.id, e.bytes)).collect::<Vec<_>>(),
        vec![(2, p2.len() as u64)]
    );

    // 3. Entry 3 (1.5 MiB) exceeds max_history_mib (1 MiB) while staying within max_entry_mib (16 MiB):
    //    it must NOT enter history or evict entry 2, yet it persists as the active clipboard.
    copy_and_exit_oversized(&env, &wayland_display, &mut daemon, &p3, 3, 1024 * KIB)?;
    wait_for_paste(&env, &wayland_display, &mut daemon, &p3)?;
    // `list_entries` round-trips through the daemon event loop after capture,
    // acting as a FIFO barrier for any `Changed` broadcast.
    let list = list_entries(&mut client)?;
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
    let sink = memfd_create("e2e-get", MemfdFlags::CLOEXEC).context("create memfd")?;
    let reader = sink.try_clone().context("clone memfd")?;
    let pending = client.get(2, sink).context("send get(2)")?;
    let mime = client
        .wait(pending, Some(IPC_TIMEOUT))
        .context("wait get(2)")?;
    assert!(!mime.is_empty());
    let mut fetched = Vec::new();
    File::from(reader)
        .read_to_end(&mut fetched)
        .context("read memfd")?;
    assert_eq!(fetched, p2);

    // 5. Deleting entry 2 empties history while keeping active clipboard entry 3 pasteable.
    let pending = client.delete(2).context("send delete(2)")?;
    client
        .wait(pending, Some(IPC_TIMEOUT))
        .context("wait delete(2)")?;
    assert!(list_entries(&mut client)?.is_empty());
    assert!(drain_changed_events(&mut client) >= 1);
    assert_eq!(
        try_paste_bytes(&env, &wayland_display, WAIT_TIMEOUT).map_err(anyhow::Error::msg)?,
        p3
    );

    // 6. Populate entries 4 and 5, confirm Sway serves p5, then promote entry 4 via IPC `select(4)`
    //    and wait until Sway actually serves p4.
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p4, 4)?;
    wait_for_paste(&env, &wayland_display, &mut daemon, &p4)?;
    copy_and_exit_retained(&env, &wayland_display, &mut daemon, &mut client, &p5, 5)?;
    wait_for_paste(&env, &wayland_display, &mut daemon, &p5)?;
    assert!(drain_changed_events(&mut client) >= 2);

    let pending = client.select(4).context("send select(4)")?;
    client
        .wait(pending, Some(IPC_TIMEOUT))
        .context("wait select(4)")?;
    let list = list_entries(&mut client)?;
    assert_eq!(list.iter().map(|e| e.id).collect::<Vec<_>>(), vec![4, 5]);
    assert!(drain_changed_events(&mut client) >= 1);
    wait_for_paste(&env, &wayland_display, &mut daemon, &p4)?;

    // 7. Clear empties retained history cleanly.
    let pending = client.clear().context("send clear")?;
    client
        .wait(pending, Some(IPC_TIMEOUT))
        .context("wait clear")?;
    assert!(list_entries(&mut client)?.is_empty());
    assert!(drain_changed_events(&mut client) >= 1);

    drop(client);
    daemon.assert_running(&env.daemon_log)?;
    Ok(())
}

#[test]
fn find_wayland_socket_ignores_lock_files_and_non_sockets() -> anyhow::Result<()> {
    let env = IsolatedEnv::new()?;
    assert!(validate_socket_paths(&env.run_dir).is_ok());
    assert_eq!(
        fs::metadata(&env.run_dir)
            .context("run_dir metadata")?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    fs::write(env.run_dir.join("wayland-0.lock"), b"").context("create lock file")?;
    fs::write(env.run_dir.join("wayland-0"), b"not a socket").context("create regular file")?;
    fs::create_dir(env.run_dir.join("wayland-2")).context("create directory")?;

    assert_eq!(find_wayland_socket(&env.run_dir), None);

    let _listener =
        UnixListener::bind(env.run_dir.join("wayland-1")).context("bind real unix socket")?;
    assert_eq!(
        find_wayland_socket(&env.run_dir),
        Some("wayland-1".to_owned())
    );
    Ok(())
}

#[test]
fn long_tmpdir_falls_back_to_short_runtime_dir_and_rejects_oversized_socket_paths()
-> anyhow::Result<()> {
    let holder = IsolatedEnv::new()?;
    let long_base = holder.root.join("x".repeat(70));
    fs::create_dir_all(&long_base).context("create long base dir")?;

    let err = match IsolatedEnv::try_new_in(&[long_base.as_path()]) {
        Ok(_) => anyhow::bail!("expected long base path to exceed 107-byte socket path limit"),
        Err(err) => err,
    };
    assert!(
        err.contains("107-byte limit"),
        "expected explicit socket length constraint in error, got: {err}"
    );

    let env = IsolatedEnv::try_new_in(&[long_base.as_path(), Path::new("/tmp")])
        .map_err(anyhow::Error::msg)
        .context("fall back to /tmp when preferred base exceeds socket limit")?;
    assert!(validate_socket_paths(&env.run_dir).is_ok());
    assert!(!env.run_dir.starts_with(&long_base));

    fs::create_dir(env.ipc_dir()).context("create crownos ipc dir")?;
    let _wayland =
        UnixListener::bind(env.run_dir.join("wayland-1")).context("bind wayland socket")?;
    let _ipc = UnixListener::bind(env.ipc_dir().join("crownos-clipboard.sock"))
        .context("bind ipc socket")?;
    Ok(())
}

#[test]
fn child_guard_stop_bounded_kills_and_reaps_process() -> anyhow::Result<()> {
    let child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn sleep")?;
    let mut guard = ChildGuard::spawn("sleep", child);
    let status = guard.stop_bounded(KILL_TIMEOUT);
    assert!(status.is_some(), "sleep should be killed and reaped");
    Ok(())
}
