//! Daemon lifecycle + IPC plumbing for the Crossover UI.
//!
//! Responsibilities (per the task brief):
//! - single-instance enforcement: a second launch focuses the
//!   existing window instead of starting another daemon-spawning UI;
//! - spawn the `lan-mouse` daemon if it is not already running
//!   ([`lan_mouse_ipc::is_service_running`]), then health-retry every
//!   second until the IPC socket answers;
//! - pump [`FrontendEvent`]s into the UI and forward
//!   [`FrontendRequest`]s from the UI into the daemon, reconnecting
//!   with backoff when the link drops.
//!
//! Nothing in here panics: IPC errors are surfaced to the UI as
//! status messages instead.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lan_mouse_ipc::{AsyncFrontendEventReader, AsyncFrontendRequestWriter, FrontendRequest};
use tokio::sync::mpsc as tokio_mpsc;

use futures::StreamExt;

/// Messages flowing from background threads into the egui app.
// `Daemon` carries a full `FrontendEvent` next to unit variants; the
// size difference is harmless here (single consumer, short lifetime).
#[allow(clippy::large_enum_variant)]
pub enum UiEvent {
    /// an event from the daemon (folded via `state::reduce`)
    Daemon(lan_mouse_ipc::FrontendEvent),
    /// IPC link is up
    LinkUp,
    /// IPC link dropped; reconnecting (with reason)
    LinkDown(String),
    /// An explicit service stop has completed.
    StopCompleted(StopOutcome),
    /// a second instance asked us to show the window
    Focus,
    /// quit requested (tray)
    Quit,
}

/// How long we keep waiting for a freshly spawned daemon to become
/// healthy (checked every second).
const DAEMON_HEALTH_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for a single IPC connect attempt.
const IPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Handle for a daemon *we* spawned, so the UI can terminate it on
/// exit (mirroring the gtk frontend's behavior). Daemons that were
/// already running are left alone.
static SPAWNED_DAEMON: Mutex<Option<Child>> = Mutex::new(None);

/// TCP port the *UI* uses for its single-instance focus channel.
///
/// Distinct from the daemon IPC port (127.0.0.1:5252 on Windows);
/// only ever bound on loopback.
pub const FOCUS_PORT: u16 = 5253;

/// Look up the daemon executable: sibling of the UI binary first,
/// then `$PATH`. Returns `None` if nothing was found; the caller
/// reports this loudly instead of retrying silently forever.
fn daemon_exe() -> Option<std::path::PathBuf> {
    if let Ok(self_exe) = std::env::current_exe() {
        if let Some(dir) = self_exe.parent() {
            let candidate = dir.join(daemon_name());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // search PATH
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(daemon_name());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Name of the daemon executable on this platform.
/// (Package renamed to `crossover` in Task 9; the daemon binary follows.)
fn daemon_name() -> &'static str {
    if cfg!(windows) {
        "crossover.exe"
    } else {
        "crossover"
    }
}

/// Windows process-creation flag that suppresses the console window a
/// console-subsystem child would otherwise open (user-reported finding:
/// the terminal flash — and worse, a console window the user could
/// close, killing the daemon).
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Spawn the daemon if none is running. Returns Ok when the daemon is
/// (or was) healthy.
fn ensure_daemon(spawned_flag: &mut bool) -> Result<(), String> {
    // a user-initiated stop wins over the bring-up path: do not respawn
    // until the app is reopened (the manual control must not be fought)
    if USER_STOPPED_DAEMON.load(Ordering::Relaxed) {
        return Ok(());
    }
    if lan_mouse_ipc::is_service_running() {
        return Ok(());
    }
    // If the daemon we spawned has died in the meantime, allow
    // spawning a fresh one instead of waiting forever on a corpse.
    if *spawned_flag && !spawned_daemon_alive() {
        log::warn!("spawned daemon is gone; respawning");
        *spawned_flag = false;
    }
    if !*spawned_flag {
        log::info!("no daemon running: spawning Crossover daemon");
        let exe = daemon_exe().ok_or_else(|| {
            "cannot find the Crossover daemon executable (not next to crossover-ui and not on PATH)".to_owned()
        })?;
        let mut command = Command::new(exe);
        command.arg("daemon");
        #[cfg(windows)]
        {
            // no terminal flash (and no closable console window) when
            // the UI spawns the daemon; the daemon logs via its ring,
            // which tees to the now-hidden stderr handle
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command
            .spawn()
            .map_err(|e| format!("failed to spawn Crossover daemon: {e}"))?;
        match SPAWNED_DAEMON.lock() {
            Ok(mut guard) => *guard = Some(child),
            Err(_) => {
                // lock poisoned: we cannot track the child for graceful
                // shutdown, but the daemon keeps running
                log::error!("daemon handle registry poisoned; daemon will outlive the UI");
            }
        }
        *spawned_flag = true;
    }
    let deadline = std::time::Instant::now() + DAEMON_HEALTH_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if lan_mouse_ipc::is_service_running() {
            log::info!("daemon is healthy");
            return Ok(());
        }
        // a crashed spawn must abort the wait instead of stalling
        if *spawned_flag && !spawned_daemon_alive() {
            return Err("spawned daemon exited before becoming healthy".to_owned());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("spawned daemon did not come up within 30 s".to_owned())
}

/// Whether the daemon child we spawned (if any) is still alive.
fn spawned_daemon_alive() -> bool {
    match SPAWNED_DAEMON.lock() {
        Ok(mut guard) => match guard.as_mut() {
            Some(child) => child.try_wait().map_or(true, |status| status.is_none()),
            None => false,
        },
        Err(_) => false,
    }
}

/// Terminate the daemon we spawned (if any), on UI exit.
fn shutdown_spawned() {
    let Ok(mut guard) = SPAWNED_DAEMON.lock() else {
        return;
    };
    let Some(mut child) = guard.take() else {
        return;
    };
    #[cfg(unix)]
    {
        // give the daemon a chance to terminate gracefully
        let pid = child.id() as i32;
        // SAFETY: kill(2) with a valid pid; failure (ESRCH etc.) is
        // handled by falling through to kill().
        let res = unsafe { libc::kill(pid, libc::SIGINT) };
        if res != 0 {
            log::warn!("could not signal daemon (pid {pid}), terminating");
        }
        if child.try_wait().map_or(true, |s| s.is_none()) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Outcome of a user/app-initiated daemon stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// the daemon was terminated
    Stopped,
    /// no daemon was running
    NotRunning,
    /// the daemon could not be stopped from this process (common case:
    /// the user started it elevated and the UI is not) — surface the
    /// manual-stop instructions
    NeedsElevation,
}

/// Pure mapping from a `taskkill`/`pkill` exit code to a stop outcome.
///
/// Windows `taskkill`: 0 = terminated, 128 = "process not found",
/// 1 = access denied (elevated daemon, non-elevated UI). Anything else
/// conservatively reports `NeedsElevation` so the user always gets the
/// manual-stop instructions instead of a silent failure.
fn classify_stop(exit: Option<i32>) -> StopOutcome {
    match exit {
        Some(0) => StopOutcome::Stopped,
        Some(128) => StopOutcome::NotRunning,
        Some(1) => StopOutcome::NeedsElevation,
        _ => StopOutcome::NeedsElevation,
    }
}

/// Notice shown when the daemon could not be stopped from the UI.
/// Platform-specific manual instructions (the wording must name the
/// command for the OS the UI is running on — the Task 9 cross-platform
/// wording defect).
pub fn stop_failed_notice() -> &'static str {
    if cfg!(windows) {
        "A daemon started outside the app (elevated) is still running — stop it with: \
         taskkill /F /IM crossover.exe, or run the UI as administrator"
    } else {
        "A daemon started outside the app (root/another session) is still running — stop it with: \
         pkill -x crossover, or stop it from the session that started it"
    }
}

/// Stop a daemon we did not spawn (externally / manually started) by
/// process name. Reports [`StopOutcome::NeedsElevation`] when the
/// process cannot be terminated from this (typically non-elevated)
/// process.
pub fn stop_daemon_by_name() -> StopOutcome {
    if !lan_mouse_ipc::is_service_running() {
        return StopOutcome::NotRunning;
    }
    let res = if cfg!(windows) {
        std::process::Command::new("taskkill")
            .args(["/F", "/IM", "crossover.exe"])
            .status()
    } else {
        std::process::Command::new("pkill")
            .args(["-x", "crossover"])
            .status()
    };
    match res {
        Ok(status) => classify_stop(status.code()),
        // the stop command itself could not run — report, never assume
        Err(_) => StopOutcome::NeedsElevation,
    }
}

/// UI-quit path: stop the daemon regardless of who started it.
///
/// (a) a daemon we spawned → killed directly; (b) an externally started
/// daemon → attempted by process name; if that fails due to privileges
/// the returned notice must be surfaced to the user (non-blocking).
/// Returns `Some(notice)` when the user needs the manual-stop
/// instructions.
pub fn shutdown_daemon_and_report() -> Option<String> {
    shutdown_spawned();
    if !lan_mouse_ipc::is_service_running() {
        return None;
    }
    match stop_daemon_by_name() {
        StopOutcome::Stopped | StopOutcome::NotRunning => None,
        StopOutcome::NeedsElevation => Some(stop_failed_notice().to_owned()),
    }
}

/// Set when the user deliberately stopped the daemon via the UI: the
/// bring-up path must not respawn it (the manual control would be
/// fighting the user). Cleared when the app restarts.
static USER_STOPPED_DAEMON: AtomicBool = AtomicBool::new(false);

/// User-initiated daemon stop (manual "Stop daemon" control): stops the
/// daemon by name and latches the no-respawn flag. Returns the outcome
/// so the UI can surface a `NeedsElevation` notice.
pub fn request_daemon_stop() -> StopOutcome {
    USER_STOPPED_DAEMON.store(true, Ordering::Relaxed);
    let outcome = stop_daemon_by_name();
    if matches!(outcome, StopOutcome::Stopped | StopOutcome::NotRunning) {
        log::info!("daemon stopped by user; bring-up will not respawn until the app reopens");
    } else {
        USER_STOPPED_DAEMON.store(false, Ordering::Relaxed);
    }
    outcome
}

/// Spawn the background IPC worker thread.
pub fn spawn_ipc_worker(
    events: Sender<UiEvent>,
    requests: async_channel::Receiver<FrontendRequest>,
    ctx: eframe::egui::Context,
) {
    let _ = std::thread::Builder::new()
        .name("crossover-ui-ipc".into())
        .spawn(move || {
            let events = IpcEvents { events, ctx };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            match rt {
                Ok(rt) => {
                    let mut spawned_flag = false;
                    if let Err(e) = rt.block_on(ipc_loop(&events, &requests, &mut spawned_flag)) {
                        log::error!("ipc worker exited: {e}");
                        let _ = events.send(UiEvent::LinkDown(format!("ipc worker exited: {e}")));
                    }
                }
                Err(e) => {
                    log::error!("failed to build tokio runtime: {e}");
                    let _ = events.send(UiEvent::LinkDown(format!(
                        "internal error: tokio runtime failed: {e}"
                    )));
                }
            }
        });
}

struct IpcEvents {
    events: Sender<UiEvent>,
    ctx: eframe::egui::Context,
}

impl IpcEvents {
    fn send(&self, event: UiEvent) -> Result<(), ()> {
        self.events.send(event).map_err(|_| ())?;
        self.ctx.request_repaint();
        Ok(())
    }
}

/// Connect, pump events, forward requests, and reconnect with
/// backoff. Only returns (with Err) if the request channel closes,
/// i.e. the UI is going away.
async fn ipc_loop(
    events: &IpcEvents,
    requests: &async_channel::Receiver<FrontendRequest>,
    spawned_flag: &mut bool,
) -> Result<(), String> {
    // The request bridge lives for the whole loop, so a reconnect can
    // never lose a queued request to a stale bridge task. Requests
    // that arrive between connections are buffered (up to capacity)
    // and flushed on the next successful connection.
    let (req_tx, mut req_rx) = tokio_mpsc::channel::<FrontendRequest>(32);
    let upstream = requests.clone();
    let bridger = tokio::task::spawn_blocking(move || {
        while let Ok(req) = upstream.recv_blocking() {
            if req_tx.blocking_send(req).is_err() {
                break;
            }
        }
    });

    let mut backoff = Duration::from_secs(1);
    let mut link_reported = false;
    loop {
        if let Err(e) = ensure_daemon(spawned_flag) {
            let _ = events.send(UiEvent::LinkDown(e));
        } else {
            match lan_mouse_ipc::connect_async(Some(IPC_CONNECT_TIMEOUT)).await {
                Ok((reader, writer)) => {
                    backoff = Duration::from_secs(1);
                    link_reported = false;
                    let _ = events.send(UiEvent::LinkUp);
                    pump(reader, writer, events, &mut req_rx).await;
                    let _ = events.send(UiEvent::LinkDown(
                        "connection to daemon lost, reconnecting…".to_owned(),
                    ));
                }
                Err(e) => {
                    if !link_reported {
                        let _ = events.send(UiEvent::LinkDown(format!(
                            "cannot reach daemon: {e} (retrying)"
                        )));
                        link_reported = true;
                    }
                }
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = backoff.saturating_mul(2).min(Duration::from_secs(5));
        if requests.is_closed() {
            bridger.abort();
            return Ok(());
        }
    }
}

/// Drive one healthy connection until it breaks.
///
/// The daemon's frontend handler closes the socket for a *second*
/// frontend (we enforce single-instance, so this should not happen).
async fn pump(
    mut reader: AsyncFrontendEventReader,
    mut writer: AsyncFrontendRequestWriter,
    events: &IpcEvents,
    req_rx: &mut tokio_mpsc::Receiver<FrontendRequest>,
) {
    // initial state sync
    for req in [FrontendRequest::Enumerate(), FrontendRequest::Sync] {
        if let Err(e) = writer.request(req).await {
            log::error!("failed to send initial request: {e}");
            return;
        }
    }
    loop {
        tokio::select! {
            ev = reader.next() => match ev {
                Some(Ok(ev)) => {
                    if events.send(UiEvent::Daemon(ev)).is_err() {
                        return;
                    }
                }
                Some(Err(e)) => {
                    log::error!("daemon event stream error: {e}");
                    break;
                }
                None => break,
            },
            req = req_rx.recv() => match req {
                Some(req) => {
                    if let Err(e) = writer.request(req).await {
                        log::error!("failed to send request to daemon: {e}");
                        break;
                    }
                }
                None => break,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// single instance
// ---------------------------------------------------------------------------

/// Result of the single-instance check.
#[derive(Debug, PartialEq, Eq)]
pub enum Instance {
    /// This is the first/only UI instance; the focus listener runs on
    /// its own thread until the process exits.
    Primary,
    /// Another UI instance is running; it was asked to focus its
    /// window. The caller should exit.
    Secondary,
    /// The focus port is held by a program that is *not* a running
    /// crossover-ui (it did not answer the focus handshake). The
    /// caller must surface a loud, named error and exit non-zero —
    /// the app cannot start in this state.
    PortConflict,
}

/// The port-conflict error shown to the user.
pub fn port_conflict_message() -> String {
    format!(
        "Crossover cannot start: the single-instance port {FOCUS_PORT} is held by \
another program. Close or reconfigure the program using port {FOCUS_PORT}, \
then start Crossover again."
    )
}

/// Pure decision for the single-instance check (unit tested).
///
/// - bind succeeded → this is the primary instance;
/// - bind failed but a running instance answered the `focus`
///   handshake with an `ok` ack → hand over to it;
/// - bind failed and nobody answered → some *other* program holds
///   the port: a hard conflict, never a silent handover.
fn single_instance_outcome(bind_failed: bool, handshake_answered: bool) -> Instance {
    if !bind_failed {
        Instance::Primary
    } else if handshake_answered {
        Instance::Secondary
    } else {
        Instance::PortConflict
    }
}

/// Try to become the single UI instance. On failure, ask the running
/// instance to focus itself.
pub fn acquire_single_instance(events: Sender<UiEvent>) -> Result<Instance, String> {
    match TcpListener::bind((std::net::IpAddr::from([127, 0, 0, 1]), FOCUS_PORT)) {
        Ok(listener) => {
            log::info!("crossover-ui started (single instance)");
            let keepalive = Arc::new(());
            let ka = keepalive.clone();
            std::thread::Builder::new()
                .name("crossover-ui-focus".into())
                .spawn(move || focus_loop(listener, events, ka))
                .map_err(|e| format!("failed to spawn focus listener: {e}"))?;
            Ok(Instance::Primary)
        }
        Err(_bind_err) => {
            // someone holds the port: either our previous instance, or
            // an unrelated program. Ask it nicely and see if a real
            // crossover-ui answers the handshake.
            let answered = focus_running_instance();
            match single_instance_outcome(true, answered) {
                Instance::Secondary => {
                    log::info!("crossover-ui already running: focusing existing window");
                    Ok(Instance::Secondary)
                }
                Instance::PortConflict => {
                    // LOUD, NAMED: an unrelated process holds the port,
                    // so the app is unlaunchable. Never exit silently.
                    log::error!("{}", port_conflict_message());
                    Ok(Instance::PortConflict)
                }
                // bind failed, so Primary is impossible here; the
                // decision function cannot return it for this input
                Instance::Primary => Ok(Instance::PortConflict),
            }
        }
    }
}

fn focus_loop(listener: TcpListener, events: Sender<UiEvent>, _ka: Arc<()>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_ok() && line.trim().eq_ignore_ascii_case("focus") {
            // ack so the second launch can tell a real crossover-ui
            // from an unrelated program squatting on the port
            let mut stream = reader.into_inner();
            let _ = stream.write_all(b"ok\n").and_then(|_| stream.flush());
            if events.send(UiEvent::Focus).is_err() {
                return;
            }
        }
    }
}

/// Ask the running instance to focus its window. Returns true only
/// when a real crossover-ui instance answers with an `ok` ack.
fn focus_running_instance() -> bool {
    let Ok(mut stream) = TcpStream::connect((std::net::IpAddr::from([127, 0, 0, 1]), FOCUS_PORT))
    else {
        return false;
    };
    if stream
        .write_all(b"focus\n")
        .and_then(|_| stream.flush())
        .is_err()
    {
        return false;
    }
    // a squatter that accepts but never reads will not ack in time
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader
        .read_line(&mut reply)
        .map(|_| reply.trim().eq_ignore_ascii_case("ok"))
        .unwrap_or(false)
}

/// Blocking, best-effort user-visible startup error dialog.
/// Windows: standard `MessageBoxW` error box. Other platforms: loud
/// stderr line (window managers there have no standard error dialog).
pub fn show_error_dialog(title: &str, message: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONERROR, MB_SETFOREGROUND, MessageBoxW,
        };
        let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let msg_w: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: pointers to NUL-terminated UTF-16 buffers; the call
        // blocks until the user dismisses the box.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                msg_w.as_ptr(),
                title_w.as_ptr(),
                MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("ERROR ({title}): {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_stop_maps_exit_codes() {
        // taskkill success → stopped
        assert_eq!(classify_stop(Some(0)), StopOutcome::Stopped);
        // taskkill "process not found" → nothing to stop
        assert_eq!(classify_stop(Some(128)), StopOutcome::NotRunning);
        // taskkill access denied → elevated daemon, non-elevated UI
        assert_eq!(classify_stop(Some(1)), StopOutcome::NeedsElevation);
        // unknown failure → surface manual instructions (never assume)
        assert_eq!(classify_stop(Some(2)), StopOutcome::NeedsElevation);
        assert_eq!(classify_stop(None), StopOutcome::NeedsElevation);
    }

    /// The manual-stop notice names the command for the OS the UI is
    /// running on (cross-platform wording defect from Task 9).
    #[test]
    fn stop_failed_notice_names_the_platform_command() {
        let notice = stop_failed_notice();
        if cfg!(windows) {
            assert!(
                notice.contains("taskkill") && notice.contains("crossover.exe"),
                "Windows notice must name the taskkill command: {notice}"
            );
        } else {
            assert!(
                notice.contains("pkill"),
                "POSIX notice must name the pkill command: {notice}"
            );
        }
    }

    #[test]
    fn single_instance_decision() {
        // bind succeeded: this process is the primary, no matter what
        assert_eq!(single_instance_outcome(false, false), Instance::Primary);
        assert_eq!(single_instance_outcome(false, true), Instance::Primary);
        // bind failed and our previous instance answered: hand over
        assert_eq!(single_instance_outcome(true, true), Instance::Secondary);
        // bind failed and nobody answered: hard conflict — the app is
        // unlaunchable and must surface a loud, named error (never a
        // silent exit as "Secondary")
        assert_eq!(single_instance_outcome(true, false), Instance::PortConflict);
    }

    #[test]
    fn port_conflict_message_names_the_port() {
        let msg = port_conflict_message();
        assert!(
            msg.contains(&FOCUS_PORT.to_string()) && msg.contains("another program"),
            "the user-facing conflict error must name the port and the cause: {msg}"
        );
    }
}
