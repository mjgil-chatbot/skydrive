// 0BSD — see LICENSE.
//! Socket protocol, singleton lock, daemon lifecycle, client helpers.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader as StdBufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream as AsyncUnixStream};
use tokio::sync::Notify;

use crate::api::*;
use crate::daemon::{Control, Daemon};
use crate::paths;

const CLIENT_TIMEOUT: Duration = Duration::from_secs(40);
const START_WAIT: Duration = Duration::from_secs(6);

fn io_err(what: &str, err: std::io::Error) -> ApiError {
    ApiError::new(
        ErrorCode::DaemonUnavailable,
        format!("{what}: {err}; run `skydrive daemon start`"),
    )
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// Launchd integration is skipped when an isolated `SKYDRIVE_HOME` (tests) is in use
/// or `SKYDRIVE_NO_LAUNCHD=1`, so tests never touch the user's real LaunchAgent.
#[cfg(target_os = "macos")]
fn launchd_enabled() -> bool {
    paths::override_root().is_none() && std::env::var("SKYDRIVE_NO_LAUNCHD").as_deref() != Ok("1")
}

/// macOS LaunchAgent written by `skydrive daemon install`.
#[cfg(target_os = "macos")]
fn launch_agent_plist() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|home| {
        std::path::PathBuf::from(home).join("Library/LaunchAgents/com.skydrive.daemon.plist")
    })
}

/// Load the LaunchAgent into the user's GUI domain so the daemon runs with its own
/// launchd identity (this is what makes macOS System Settings attribute TCC grants
/// to `skydrive` itself instead of the spawning shell).
pub fn bootstrap_launch_agent() -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        if !launchd_enabled() {
            return Err("launchd disabled for this environment".to_string());
        }
        let plist = launch_agent_plist().ok_or_else(|| "HOME is not set".to_string())?;
        if !plist.exists() {
            return Err(format!("launch agent not found: {}", plist.display()));
        }
        let domain = format!("gui/{}", uid());
        let output = Command::new("launchctl")
            .args(["bootstrap", &domain, plist.to_str().unwrap_or("")])
            .output()
            .map_err(|e| format!("launchctl bootstrap failed to run: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            // Error 5 / "already bootstrapped" is fine when the job is already loaded.
            if !stderr.contains("already")
                && !stderr.contains("37")
                && !stderr.contains("service already loaded")
            {
                crate::log::warn(format!("launchctl bootstrap: {stderr}"));
            }
        }
        if wait_for_ping(START_WAIT) {
            return Ok(format!("bootstrapped {domain}"));
        }
        return Err("launch agent did not answer within 6s".to_string());
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("launch agent bootstrap is macOS-only".to_string())
    }
}

/// Remove the LaunchAgent from the GUI domain so `stop --final` really stays stopped.
pub fn bootout_launch_agent() {
    #[cfg(target_os = "macos")]
    {
        if launchd_enabled() && launch_agent_plist().map(|p| p.exists()).unwrap_or(false) {
            let domain = format!("gui/{}/com.skydrive.daemon", uid());
            let _ = Command::new("launchctl")
                .args(["bootout", &domain])
                .status();
        }
    }
}

fn wait_for_ping(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if is_running() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    false
}

/// Send one request over a fresh connection (no auto-start).
pub fn try_request(tool: &str, args: Value) -> std::io::Result<Reply> {
    let path = paths::socket_path();
    let mut stream = UnixStream::connect(&path)?;
    stream.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
    let request = Request::new(tool, args);
    let mut line = serde_json::to_string(&request).unwrap_or_default();
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let mut reader = StdBufReader::new(stream);
    let mut reply_line = String::new();
    reader.read_line(&mut reply_line)?;
    if reply_line.trim().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "daemon closed the connection without a reply",
        ));
    }
    let value: Value = serde_json::from_str(&reply_line).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("bad reply from daemon: {e}"),
        )
    })?;
    Ok(Reply::from_value(value))
}

/// True when a live daemon answers the socket.
pub fn is_running() -> bool {
    try_request(OP_PING, json!({}))
        .map(|r| r.ok)
        .unwrap_or(false)
}

/// Auto-start the daemon (unless `SKYDRIVE_NO_AUTOSTART=1`) and send a request.
pub fn request(tool: &str, args: Value) -> Result<Reply, ApiError> {
    match try_request(tool, args.clone()) {
        Ok(reply) => Ok(reply),
        Err(first_err) => {
            if std::env::var("SKYDRIVE_NO_AUTOSTART").as_deref() == Ok("1") {
                return Err(io_err("daemon socket unavailable", first_err));
            }
            if let Err(err) = spawn_daemon() {
                return Err(io_err(
                    "daemon not running and auto-start failed",
                    std::io::Error::other(err),
                ));
            }
            match try_request(tool, args) {
                Ok(reply) => Ok(reply),
                Err(e) => Err(io_err("daemon auto-start did not answer", e)),
            }
        }
    }
}

/// Spawn the daemon and wait until it answers a ping. When the LaunchAgent is
/// installed the daemon is started through launchd (own TCC identity); otherwise it
/// is spawned directly.
pub fn spawn_daemon() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if launchd_enabled() && launch_agent_plist().map(|p| p.exists()).unwrap_or(false) {
            if let Ok(plist) = launch_agent_plist().ok_or_else(|| "no HOME".to_string()) {
                let domain = format!("gui/{}", uid());
                let _ = Command::new("launchctl")
                    .args(["bootstrap", &domain, plist.to_str().unwrap_or("")])
                    .output();
                if wait_for_ping(START_WAIT) {
                    return Ok(());
                }
                // Job may still be loaded in the exited state; kick it instead.
                let service = format!("gui/{}/com.skydrive.daemon", uid());
                let _ = Command::new("launchctl")
                    .args(["kickstart", "-k", &service])
                    .output();
                if wait_for_ping(START_WAIT) {
                    return Ok(());
                }
            }
        }
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    Command::new(exe)
        .args(["daemon", "run"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            crate::log::error(format!("cannot spawn daemon: {e}"));
            format!("cannot spawn daemon: {e}")
        })?;
    if wait_for_ping(START_WAIT) {
        Ok(())
    } else {
        Err("daemon did not answer within 6s".into())
    }
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

struct LockGuard {
    _file: File,
}

fn acquire_lock() -> Result<LockGuard, String> {
    let path = paths::lock_path();
    if let Some(parent) = path.parent() {
        let _ = ensure_private_dir(parent);
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("cannot open lock {}: {e}", path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err("another skydrive daemon holds the lock".into());
    }
    Ok(LockGuard { _file: file })
}

fn ignore_fatal_signals() {
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// The daemon loop. Runs until `daemon stop --final` (or SIGKILL).
pub fn run_foreground() -> anyhow::Result<()> {
    ignore_fatal_signals();
    let runtime_dir = paths::runtime_dir();
    ensure_private_dir(&runtime_dir)?;
    // Singleton lock. If another daemon holds it, wait for that owner to go away
    // (exit 0 here would make a KeepAlive/launchd restart spin).
    let _lock = loop {
        match acquire_lock() {
            Ok(lock) => break lock,
            Err(reason) => {
                if std::env::var("SKYDRIVE_WAIT_FOR_LOCK").as_deref() == Ok("0") {
                    eprintln!("{reason}");
                    return Ok(());
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };

    let sock_path = paths::socket_path();
    if sock_path.exists() {
        // Stale socket from a killed daemon: unlink and bind.
        let _ = fs::remove_file(&sock_path);
    }
    let cfg = crate::config::Config::load().unwrap_or_default();
    crate::log::init(&crate::log::effective_spec(&cfg.runtime.log));
    let control = Arc::new(Control::default());
    let mut daemon_value = Daemon::new(cfg);
    daemon_value.control = control.clone();
    let prompted = daemon_value.maybe_prompt_permissions();
    if prompted {
        crate::log::info("permission prompts issued on startup");
    }
    daemon_value.socket_path = sock_path.display().to_string();
    let daemon = Arc::new(Mutex::new(daemon_value));
    let _ = fs::write(paths::pid_path(), format!("{}\n", std::process::id()));

    // Crash recovery: any recording left without meta.json/ended_at is unclean.
    crate::record::writer::mark_stale_unclean(&guard_records_dir(&daemon));

    let shutdown = Arc::new(Notify::new());

    // The worker thread owns the socket loop (and, on macOS, the HUD helper child); the
    // main thread blocks on a condvar with no idle polling (SPEC §19) and only wakes
    // when the worker finishes (stop --final, or a panic).
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_signal = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    crate::log::info(format!(
        "daemon serving socket {} pid={}",
        sock_path.display(),
        std::process::id()
    ));

    let worker = {
        let daemon = daemon.clone();
        let shutdown = shutdown.clone();
        let stop_flag = stop_flag.clone();
        let stop_signal = stop_signal.clone();
        let worker_sock = sock_path.clone();
        let control = control.clone();
        std::thread::Builder::new()
            .name("skydrive-daemon".into())
            .spawn(move || -> anyhow::Result<()> {
                struct StopGuard {
                    flag: Arc<std::sync::atomic::AtomicBool>,
                    signal: Arc<(Mutex<bool>, std::sync::Condvar)>,
                }
                impl Drop for StopGuard {
                    fn drop(&mut self) {
                        self.flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        *self.signal.0.lock().unwrap() = true;
                        self.signal.1.notify_all();
                    }
                }
                let _guard = StopGuard {
                    flag: stop_flag,
                    signal: stop_signal,
                };
                run_socket_loop(daemon, worker_sock, shutdown, control)
            })?
    };

    {
        let (lock, condvar) = &*stop_signal;
        let mut done = lock.lock().unwrap();
        while !*done {
            done = condvar.wait(done).unwrap();
        }
    }
    let result = worker
        .join()
        .map_err(|_| anyhow::anyhow!("daemon worker thread panicked"))?;

    // Clean shutdown path (only reached through stop --final).
    crate::log::info("daemon stopping (stop --final)");
    {
        let mut guard = daemon.lock().unwrap();
        guard.finalize();
    }
    let _ = fs::remove_file(&sock_path);
    let _ = fs::remove_file(paths::pid_path());
    let _ = fs::remove_file(paths::lock_path());
    result
}

fn run_socket_loop(
    daemon: Arc<Mutex<Daemon>>,
    sock_path: std::path::PathBuf,
    shutdown: Arc<Notify>,
    control: Arc<Control>,
) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = UnixListener::bind(&sock_path)?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let daemon = daemon.clone();
                            let shutdown = shutdown.clone();
                            let control = control.clone();
                            tokio::spawn(async move {
                                let _ = handle_connection(stream, daemon, shutdown, control).await;
                            });
                        }
                        Err(e) => {
                            eprintln!("accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
                _ = shutdown.notified() => {
                    break;
                }
            }
        }
        Ok(())
    })
}

fn guard_records_dir(daemon: &Arc<Mutex<Daemon>>) -> std::path::PathBuf {
    daemon.lock().unwrap().cfg.record.recordings_dir()
}

async fn handle_connection(
    stream: AsyncUnixStream,
    daemon: Arc<Mutex<Daemon>>,
    shutdown: Arc<Notify>,
    control: Arc<Control>,
) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(());
        }
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Result<Request, _> = serde_json::from_str(&line);
        let reply = match parsed {
            Ok(request) => {
                if request.tool == TOOL_SESSION_STOP {
                    // Cut an in-flight desktop_act batch before waiting for the lock.
                    control.request_cancel();
                }
                let daemon_clone = daemon.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let mut guard = daemon_clone.lock().unwrap();
                    guard.handle(request)
                })
                .await;
                match result {
                    Ok(reply) => reply,
                    Err(e) => Reply::err(ApiError::bad_request(format!("handler panicked: {e}"))),
                }
            }
            Err(e) => Reply::err(ApiError::bad_request(format!("bad request JSON: {e}"))),
        };
        // Serialize the reply envelope directly (avoids cloning a ~3 MB base64 image
        // string into an intermediate serde_json::Value).
        let mut out = serde_json::to_string(&reply).unwrap_or_default();
        out.push('\n');
        write_half.write_all(out.as_bytes()).await?;
        write_half.flush().await?;
        drop(out);
        drop(reply);

        if daemon.lock().unwrap().stop_final {
            drop(write_half);
            shutdown.notify_waiters();
            return Ok(());
        }
    }
}

/// `skydrive daemon start`: idempotent.
pub fn start_daemon() -> Result<String, String> {
    if is_running() {
        if let Ok(reply) = try_request(OP_PING, json!({})) {
            let pid = reply.get("pid").and_then(Value::as_u64).unwrap_or(0);
            return Ok(format!("already running pid={pid}"));
        }
        return Ok("already running".into());
    }
    spawn_daemon()?;
    let pid = try_request(OP_PING, json!({}))
        .ok()
        .and_then(|r| r.get("pid").and_then(Value::as_u64))
        .unwrap_or(0);
    Ok(format!("started pid={pid}"))
}

/// `skydrive daemon stop --final`: the only way to stop the daemon for good.
pub fn stop_final() -> Result<Value, ApiError> {
    let reply =
        try_request(OP_STOP_FINAL, json!({})).map_err(|e| io_err("daemon stop failed", e))?;
    if !reply.ok {
        return Err(ApiError::new(
            ErrorCode::DaemonUnavailable,
            "daemon refused to stop",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !paths::socket_path().exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // A loaded LaunchAgent has KeepAlive; unload it so `stop --final` really stays
    // stopped (the next tool call / `daemon install` loads it again).
    bootout_launch_agent();
    Ok(json!({"ok": true, "stopped": true}))
}

/// Read the `skydrive daemon status` view (runs even when the daemon is down).
pub fn status_value() -> Value {
    match try_request(TOOL_SESSION_STATUS, json!({})) {
        Ok(reply) if reply.ok => {
            let mut value = reply.to_value();
            if let Some(obj) = value.as_object_mut() {
                obj.insert("running".into(), Value::Bool(true));
            }
            value
        }
        _ => json!({
            "ok": true,
            "running": false,
            "socket": paths::socket_path().display().to_string(),
        }),
    }
}

fn _unused_read(_: &mut dyn Read) {}
