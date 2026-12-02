//! X11 event thread for the capture backend.
//!
//! A dedicated OS thread owns the X connection and all Xlib calls for
//! capture (the async side never touches Xlib). `XInitThreads` keeps
//! Xlib's global state consistent with the emulation backend's separate
//! display connection. The thread blocks in `poll()` on the X socket
//! and a self-pipe, processes X events and forwards
//! `(Position, CaptureEvent)` pairs to the async consumer over a
//! bounded channel. Requests from the async side
//! (create/destroy/release/terminate) arrive over a `std` channel and
//! wake the thread through the self-pipe, so they are applied promptly
//! even when the desktop is idle and no X events flow.
//!
//! Capture model (mirrors the windows backend):
//!
//! * every configured client position gets a 1 px input-only barrier
//!   window ([`super::barrier_rect`]) along that screen edge;
//! * an `EnterNotify` on the strip (a plain crossing, not an ungrab
//!   artifact) activates capture: an XI *device* grab on the master
//!   pointer (fallback: unconfined core `XGrabPointer`) plus
//!   `XGrabKeyboard` on the root window, and a `CaptureEvent::Begin`
//!   is emitted;
//! * while active, XI2 raw motion supplies unaccelerated relative deltas
//!   — raw events are only delivered while grabbed when the grab itself
//!   is an XI device grab (Xorg suppresses them for core grabs); core
//!   grab events supply keys, and buttons arrive as XI button events
//!   under the device grab (core button events under the fallback);
//! * `release()` ungrabs and warps the cursor 1 px inward so the barrier
//!   is not immediately re-triggered.

use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    os::{
        raw::{c_char, c_int, c_ulong},
        unix::io::AsRawFd,
        unix::net::UnixStream,
    },
    ptr, slice,
    sync::{
        Arc,
        mpsc::{Receiver, channel},
    },
    thread::{self, JoinHandle},
};

use tokio::sync::mpsc::{Sender, error::TrySendError};
use x11::{
    xinput2::{self, XIDeviceEvent, XIEventMask, XIRawEvent, XISetMask, XIValuatorState},
    xlib,
};

use input_event::{Event, KeyboardEvent, PointerEvent};

use crate::{
    CaptureEvent, Position, controller_idle_release_due, edge, error::X11InputCaptureCreationError,
    panic_chord_held,
};

use super::{
    barrier_rect, nudge_inward, x_button_to_button, x_button_to_wheel, x_keycode_to_linux,
};

/// raw X display pointer; only ever used by the single event thread
/// that owns it (see the `unsafe impl Send` below)
#[derive(Clone, Copy)]
struct Dpy(*mut xlib::Display);

/* safety: the display is opened on the creating thread, handed over to
the event thread exactly once and used exclusively there */
unsafe impl Send for Dpy {}

/// capacity of the channel towards the async consumer; the X event
/// thread never blocks, so the channel plus its pending buffer must be
/// able to absorb bursts of fast input
pub(crate) const EVENT_CHANNEL_CAPACITY: usize = 256;

/// how often the lock-screen watchdog runs while a capture session is
/// active
const LOCK_WATCHDOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// upper bound for buffered events before the oldest ones are dropped
const MAX_PENDING: usize = 1024;

/// XI2 raw events are selected with a fixed 3-byte mask (the largest
/// event index we use, `XI_RawMotion` = 17, lives in byte 2). The
/// `XISetMask` helper indexes without bounds checks, so the size must
/// never be smaller than the highest event bit.
const XI_MASK_BYTES: usize = 3;

/// requests from the async side, applied by the event thread
#[derive(Clone, Copy, Debug)]
enum Request {
    Create(Position),
    Destroy(Position),
    Release,
    Exit,
    /// the screensaver/lock screen is active (DBus watcher)
    ScreensaverLock,
}

pub(crate) struct EventThread {
    request_tx: std::sync::mpsc::Sender<Request>,
    /// write end of the self-pipe used to wake the event thread
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
    /// keeps the DBus lock-screen watcher alive
    watcher_running: Arc<AtomicBool>,
    watcher_thread: Option<JoinHandle<()>>,
}

impl EventThread {
    pub(crate) fn new(
        event_tx: Sender<(Position, CaptureEvent)>,
    ) -> Result<Self, X11InputCaptureCreationError> {
        /* make Xlib thread-safe: the emulation backend may open its own
        display from the async runtime while our event thread works on
        this one. Idempotent per process. */
        unsafe {
            xlib::XSetErrorHandler(Some(x_error_handler));
            xlib::XSetIOErrorHandler(Some(x_io_error_handler));
            xlib::XInitThreads();
        }

        let dpy = unsafe { xlib::XOpenDisplay(ptr::null()) };
        if dpy.is_null() {
            return Err(X11InputCaptureCreationError::OpenDisplay);
        }
        let dpy = Dpy(dpy);

        let (request_tx, request_rx) = channel();
        let (wake, wake_rx) = match UnixStream::pair() {
            Ok((a, b)) => (a, b),
            Err(e) => {
                unsafe { xlib::XCloseDisplay(dpy.0) };
                return Err(e.into());
            }
        };
        let _ = wake.set_nonblocking(true);
        let _ = wake_rx.set_nonblocking(true);

        let thread = match thread::Builder::new()
            .name("input-capture-x11".into())
            .spawn(move || run(dpy, wake_rx, request_rx, event_tx))
        {
            Ok(thread) => Some(thread),
            Err(e) => {
                unsafe { xlib::XCloseDisplay(dpy.0) };
                return Err(e.into());
            }
        };

        /* lock-screen watcher (defense in depth next to the in-thread
        grab probe): polls the screensaver's DBus interface and posts
        an explicit release when the lock engages */
        let running = Arc::new(AtomicBool::new(true));
        let mut watcher_thread: Option<JoinHandle<()>> = None;
        match wake.try_clone() {
            Ok(watcher_wake) => {
                match spawn_screensaver_watcher(
                    request_tx.clone(),
                    watcher_wake,
                    Arc::clone(&running),
                ) {
                    Ok(watcher) => watcher_thread = Some(watcher),
                    Err(e) => log::warn!("screensaver watcher not started: {e}"),
                }
            }
            Err(e) => log::warn!("screensaver watcher pipe unavailable: {e}"),
        }

        Ok(Self {
            request_tx,
            wake,
            thread,
            watcher_running: running,
            watcher_thread,
        })
    }

    pub(crate) fn create(&self, pos: Position) {
        self.send(Request::Create(pos));
    }

    pub(crate) fn destroy(&self, pos: Position) {
        self.send(Request::Destroy(pos));
    }

    pub(crate) fn release_capture(&self) {
        self.send(Request::Release);
    }

    /// Terminate the event thread. The thread tears down the grab and
    /// the barrier windows and closes the display, which ends the
    /// event stream.
    pub(crate) fn terminate(&self) {
        self.send(Request::Exit);
    }

    fn send(&self, request: Request) {
        if self.request_tx.send(request).is_err() {
            log::debug!("x11 event thread is gone; dropped {request:?}");
        }
        /* wake byte: the thread blocks in poll() on the X socket and
        this pipe, so without it requests would only be applied when
        the next X event arrives */
        let _ = (&self.wake).write_all(&[1]);
    }
}

impl Drop for EventThread {
    fn drop(&mut self) {
        self.send(Request::Exit);
        self.watcher_running.store(false, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.watcher_thread.take() {
            let _ = thread.join();
        }
    }
}

/// Poll the screensaver's DBus interface for the lock state. Probes the
/// xfce screensaver first, then the freedesktop interface. Returns
/// `false` when the bus or the interface is unreachable (the in-thread
/// grab probe remains the primary trigger).
fn screensaver_locked_via_dbus() -> bool {
    use std::process::Command;

    let bus = match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        Ok(addr) => addr,
        Err(_) => {
            /* session daemons launched outside the desktop session
            (e.g. over SSH) have no bus address in the environment; the
            systemd user bus is at a fixed path */
            format!("unix:path=/run/user/{}/bus", unsafe { libc::getuid() })
        }
    };

    const IFACES: [(&str, &str); 2] = [
        ("org.xfce.ScreenSaver", "/org/xfce/ScreenSaver"),
        (
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
        ),
    ];
    for (dest, path) in IFACES {
        let out = Command::new("dbus-send")
            .env("DBUS_SESSION_BUS_ADDRESS", &bus)
            .args([
                "--session",
                "--print-reply",
                &format!("--dest={dest}"),
                path,
                &format!("{dest}.GetActive"),
            ])
            .output();
        let Ok(out) = out else { continue };
        if String::from_utf8_lossy(&out.stdout).contains("boolean true") {
            return true;
        }
    }
    false
}

/// Poll logind for the suspend/shutdown window (upstream ledger item 3
/// — PrepareForSleep/PrepareForShutdown coverage). Polling the
/// `PreparingForSleep` property is best-effort: the window can be
/// shorter than the poll cadence, but a caught window releases the
/// capture cleanly before the X server stops. `false` when the system
/// bus or the property is unreachable.
fn preparing_for_sleep_via_logind() -> bool {
    use std::process::Command;

    let out = Command::new("dbus-send")
        .args([
            "--system",
            "--print-reply",
            "--dest=org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.DBus.Properties.Get",
            "string:org.freedesktop.login1.Manager",
            "string:PreparingForSleep",
        ])
        .output();
    match out {
        Ok(out) => String::from_utf8_lossy(&out.stdout).contains("boolean true"),
        Err(_) => false,
    }
}

/// Poll the session's lock state via logind's `LockedHint` (upstream
/// ledger item 3: covers lockers that do not expose the
/// org.freedesktop.ScreenSaver interface). `false` when the session id
/// is unknown (e.g. a daemon launched over SSH) or the bus is
/// unreachable.
fn locked_via_logind() -> bool {
    use std::process::Command;

    let Ok(session) = std::env::var("XDG_SESSION_ID") else {
        return false;
    };
    let out = Command::new("loginctl")
        .args([
            "show-session",
            &session,
            "--property",
            "LockedHint",
            "--value",
        ])
        .output();
    match out {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim() == "true",
        Err(_) => false,
    }
}

/// dedicated watcher thread: polls the lock state and posts an explicit
/// release request on engagement; sleeps in slices so shutdown is prompt
fn spawn_screensaver_watcher(
    request_tx: std::sync::mpsc::Sender<Request>,
    wake: UnixStream,
    running: Arc<AtomicBool>,
) -> std::io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("crossover-screensaver".into())
        .spawn(move || {
            let mut was_locked = false;
            while running.load(Ordering::Relaxed) {
                // screensaver interface AND logind: the ledger item 3
                // rule is BOTH — logind covers suspend/lock setups whose
                // screensaver has no org.freedesktop.ScreenSaver
                // interface
                let locked = screensaver_locked_via_dbus() || locked_via_logind();
                let suspending = !locked && preparing_for_sleep_via_logind();
                if (locked || suspending)
                    && !was_locked
                    && request_tx.send(Request::ScreensaverLock).is_ok()
                {
                    let _ = (&wake).write_all(&[1]);
                }
                was_locked = locked || suspending;
                let mut waited = 0u32;
                while waited < LOCK_WATCHDOG_INTERVAL.as_millis() as u32
                    && running.load(Ordering::Relaxed)
                {
                    thread::sleep(std::time::Duration::from_millis(250));
                    waited += 250;
                }
            }
        })
}

/// connection state, owned by the event thread
struct ConnectionState {
    dpy: *mut xlib::Display,
    root: c_ulong,
    width: i32,
    height: i32,
    /// opcode of the XInputExtension; 0 if the extension is missing
    xi_opcode: c_int,
    /// XI2 raw motion is available; implies grabbing the pointer via an
    /// XI device grab (raw events are only delivered to the grabbing
    /// client while a grab is active)
    xi2: bool,
    /// device id of the master pointer (VCP) when `xi2` is set, else 0;
    /// target of the XI device grab used for capture
    vcp: c_int,
    /// last lock-watchdog run (active sessions only)
    last_watchdog: std::time::Instant,
    /// last physical input event observed on this connection (N1
    /// pre-emptive idle release: the controller user is gone while a
    /// session is active)
    last_input: Option<std::time::Instant>,
    /// read end of the self-pipe
    wake: UnixStream,
    /// configured clients: position -> barrier strip window
    strips: HashMap<Position, c_ulong>,
    /// currently captured position
    active: Option<Position>,
    /// pointer position at activation (fallback delta base)
    entry: (i32, i32),
    /// previous core pointer position (fallback delta chaining)
    prev_core: (i32, i32),
    /// keys currently held in the grabbed session, for the local
    /// PANIC RELEASE CHORD detection (upstream ledger item 3)
    pressed: std::collections::HashSet<input_event::scancode::Linux>,
    /// edge-bounce hysteresis (upstream ledger item 2)
    edge: edge::EdgeGuard,
    /// events awaiting delivery to the async consumer
    pending: VecDeque<(Position, CaptureEvent)>,
    event_tx: Sender<(Position, CaptureEvent)>,
    exit: bool,
}

fn run(
    dpy: Dpy,
    wake: UnixStream,
    request_rx: Receiver<Request>,
    event_tx: Sender<(Position, CaptureEvent)>,
) {
    /* with XInitThreads the X error handlers are per-thread; install
    them here so errors from this thread's connection are contained */
    unsafe {
        xlib::XSetErrorHandler(Some(x_error_handler));
        xlib::XSetIOErrorHandler(Some(x_io_error_handler));
    }
    let dpy = dpy.0;

    let mut state = match init_state(dpy, wake, event_tx) {
        Ok(state) => state,
        Err(e) => {
            log::error!("x11 capture setup failed: {e}");
            unsafe { xlib::XCloseDisplay(dpy) };
            return;
        }
    };

    log::info!(
        "x11 capture ready ({}x{}, xi2 raw motion: {})",
        state.width,
        state.height,
        state.xi2
    );

    loop {
        drain_requests(&mut state, &request_rx);
        if state.exit {
            break;
        }
        flush_pending(&mut state);
        pump_x_events(&mut state);
        flush_pending(&mut state);
        if state.exit {
            break;
        }
        poll_wait(&state);
        lock_watchdog_tick(&mut state);
        controller_idle_tick(&mut state);
    }

    teardown(&mut state);
}

/// While idle, periodically note whether a foreign client holds the
/// pointer grab (the lock screen): informational only, it means the
/// next activation attempt will fail until the grab is released.
///
/// **This tick must never run while a capture session is active:** the
/// probe takes a core grab, and issuing `XGrabPointer` against our own
/// active XI device grab has undefined same-client semantics between
/// the Xlib and X.Org XI2 docs — it can silently replace (or fail
/// against) the session's grab. Lock detection during an active
/// session is covered by (1) the `NotifyUngrab` leave handler and (2)
/// the DBus screensaver watcher, neither of which mutates grab state.
fn lock_watchdog_tick(state: &mut ConnectionState) {
    if state.active.is_some() {
        return;
    }
    let now = std::time::Instant::now();
    if now.duration_since(state.last_watchdog) < LOCK_WATCHDOG_INTERVAL {
        return;
    }
    state.last_watchdog = now;

    if core_grab_probe(state) {
        log::debug!("foreign pointer grab held (lock screen?); capture activates once it releases");
    }
}

/// Probe whether a *foreign* client holds the pointer grab: a core
/// grab attempt by us succeeds only when nobody else owns it. On
/// success the probe grab is released immediately. Only ever run while
/// no session of ours is active.
fn core_grab_probe(state: &ConnectionState) -> bool {
    unsafe {
        let status = xlib::XGrabPointer(
            state.dpy,
            state.root,
            1, /* owner_events: keep normal delivery during the probe */
            0, /* event_mask: we release it right away */
            xlib::GrabModeAsync,
            xlib::GrabModeAsync,
            0, /* confine_to: None */
            0, /* cursor: None */
            xlib::CurrentTime,
        );
        if status == xlib::GrabSuccess {
            xlib::XUngrabPointer(state.dpy, xlib::CurrentTime);
            false
        } else {
            true
        }
    }
}

/// Pre-emptive idle release (N1, chaos-sweep on-device evidence): a
/// lock attempt behind the active capture grab wedges the screensaver
/// (its lock never completes while our grab is held — sometimes not
/// even after release). While a session is active and the controller
/// user has been gone for [`CONTROLLER_IDLE_RELEASE`], release the
/// grab so the auto-lock that follows never contends with it. The
/// session re-arms on the next edge cross. Never runs while no
/// session is active (nothing to release).
fn controller_idle_tick(state: &mut ConnectionState) {
    if state.active.is_none() {
        return;
    }
    let now = std::time::Instant::now();
    if !controller_idle_release_due(state.last_input, now) {
        return;
    }
    log::info!(
        "controller input idle for a while; releasing capture pre-emptively so the \
         screensaver's lock cannot wedge against our grab"
    );
    release_capture(state, true, true);
}

/// Block until the X socket or the self-pipe becomes readable. The X
/// queue is drained by [`pump_x_events`]; the pipe bytes are drained
/// here.
fn poll_wait(state: &ConnectionState) {
    let mut fds = [
        libc::pollfd {
            fd: unsafe { xlib::XConnectionNumber(state.dpy) },
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: state.wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    /* -1: sleep until one of the two fds is readable; the thread only
    wakes for X events and requests. The wait is capped so the
    idle grab-probe watchdog can tick. */
    let timeout: i32 = LOCK_WATCHDOG_INTERVAL.as_millis().min(i32::MAX as u128) as i32;
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    let mut buf = [0u8; 64];
    let _ = (&state.wake).read(&mut buf);
}

/// Apply all pending requests from the async side.
fn drain_requests(state: &mut ConnectionState, request_rx: &Receiver<Request>) {
    while let Ok(request) = request_rx.try_recv() {
        handle_request(state, request);
    }
}

fn handle_request(state: &mut ConnectionState, request: Request) {
    match request {
        Request::Create(pos) => create_strip(state, pos),
        Request::Destroy(pos) => destroy_strip(state, pos),
        Request::Release => release_capture(state, true, false),
        Request::ScreensaverLock => {
            /* the lock screen is active: release so its grab takes over
            cleanly and our state stays in sync (re-arms after unlock) */
            if state.active.is_some() {
                log::warn!("screensaver lock active; releasing x11 capture");
                release_capture(state, true, true);
            }
        }
        Request::Exit => {
            release_capture(state, false, false);
            state.exit = true;
        }
    }
    unsafe {
        xlib::XFlush(state.dpy);
    }
}

/// Create the 1 px barrier strip window for `pos` along the screen edge
/// and register the client. An input-only, mapped window that selects
/// for `EnterWindowMask` is the X11 equivalent of the windows backend's
/// per-display boundary check.
fn create_strip(state: &mut ConnectionState, pos: Position) {
    if state.strips.contains_key(&pos) {
        return;
    }
    let rect = barrier_rect(state.width.max(0) as u32, state.height.max(0) as u32, pos);
    let mut attrs: xlib::XSetWindowAttributes = unsafe { std::mem::zeroed() };
    attrs.event_mask = xlib::EnterWindowMask;
    // Input-only + override-redirect: the strips must never be visible and
    // never reach the window manager. Without `override_redirect` the WM
    // (e.g. xfwm4) frames and manages the InputOnly windows — they show up
    // as decorated artifacts along the screen edges, enter the WM's
    // stacking/window list, and its reparenting/map dance generates
    // phantom NotifyNormal EnterNotify crossings that spuriously activate
    // capture (found on-device in Task 9).
    attrs.override_redirect = xlib::True;
    let win = unsafe {
        xlib::XCreateWindow(
            state.dpy,
            state.root,
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            0,
            0,
            xlib::InputOnly as u32,
            ptr::null_mut(),
            xlib::CWEventMask | xlib::CWOverrideRedirect,
            &mut attrs,
        )
    };
    if win == 0 {
        log::error!("XCreateWindow failed for {pos} barrier strip");
        return;
    }
    unsafe {
        xlib::XMapWindow(state.dpy, win);
    }
    log::debug!("created {pos} barrier strip: {rect:?} (window {win})");
    state.strips.insert(pos, win);
}

fn destroy_strip(state: &mut ConnectionState, pos: Position) {
    let Some(win) = state.strips.remove(&pos) else {
        return;
    };
    unsafe {
        xlib::XDestroyWindow(state.dpy, win);
    }
    log::debug!("destroyed {pos} barrier strip");
    if state.active == Some(pos) {
        /* the active session's grab window is going away (the async
        side initiated this destroy, so it runs its own release flow) */
        release_capture(state, true, false);
    }
}

/// Ungrab pointer and keyboard. With `nudge`, move the cursor 1 px
/// inward so the barrier strip is not instantly re-entered. With
/// `notify`, the async consumer is told the session ended
/// (`CaptureEvent::End`) so it runs its full release flow and the peer
/// is notified — used for internal releases (grab lost to the lock
/// screen, watchdog); request-initiated releases already ran that flow
/// on the async side.
///
/// Both ungrabs are issued unconditionally: whichever grab flavor the
/// activation used (XI device grab or core grab), the other one is a
/// no-op when not owned.
fn release_capture(state: &mut ConnectionState, nudge: bool, notify: bool) {
    let Some(pos) = state.active.take() else {
        return;
    };
    state.edge.note_release(std::time::Instant::now());
    // the chord's pressed-key tracking restarts with the session: the
    // key-ups of keys still held at release arrive in passthrough and
    // are not observed by the grabbed handler
    state.pressed.clear();
    unsafe {
        /* both ungrabs are issued unconditionally: whichever grab flavor
        the activation used (XI device grab or core grab), the other one
        is a harmless no-op when not owned. X protocol errors from either
        are contained by the per-thread X error handler installed in
        `run()` (they must never unwind or abort the session teardown). */
        if state.xi2 && state.vcp != 0 {
            xinput2::XIUngrabDevice(state.dpy, state.vcp, xlib::CurrentTime);
        }
        xlib::XUngrabPointer(state.dpy, xlib::CurrentTime);
        xlib::XUngrabKeyboard(state.dpy, xlib::CurrentTime);
        if nudge {
            let (x, y) = query_pointer(state);
            let (nx, ny) = nudge_inward(pos, state.width, state.height, x, y);
            xlib::XWarpPointer(state.dpy, 0, state.root, 0, 0, 0, 0, nx, ny);
            xlib::XFlush(state.dpy);
        }
    }
    log::debug!("x11 capture released (was @ {pos})");
    if notify {
        state.emit(pos, CaptureEvent::End);
    }
}

/// cursor position on the root window, (0, 0) if the query fails
fn query_pointer(state: &ConnectionState) -> (i32, i32) {
    let (mut root_ret, mut child) = (0 as c_ulong, 0 as c_ulong);
    let (mut rx, mut ry, mut wx, mut wy) = (0, 0, 0, 0);
    let mut mask: u32 = 0;
    let ok = unsafe {
        xlib::XQueryPointer(
            state.dpy,
            state.root,
            &mut root_ret,
            &mut child,
            &mut rx,
            &mut ry,
            &mut wx,
            &mut wy,
            &mut mask,
        )
    };
    if ok != 0 { (rx, ry) } else { (0, 0) }
}

fn init_state(
    dpy: *mut xlib::Display,
    wake: UnixStream,
    event_tx: Sender<(Position, CaptureEvent)>,
) -> Result<ConnectionState, String> {
    unsafe {
        let screen = xlib::XDefaultScreen(dpy);
        let root = xlib::XDefaultRootWindow(dpy);
        let width = xlib::XDisplayWidth(dpy, screen);
        let height = xlib::XDisplayHeight(dpy, screen);

        /* single display geometry is the tested bar; multi-monitor
        X11 (Xinerama/XRandR) needs wider setup and is future work */
        if width <= 0 || height <= 0 {
            return Err("empty display geometry".into());
        }

        let mut xi_opcode: c_int = 0;
        let (xi2, vcp) = init_xi2(dpy, root, &mut xi_opcode);

        Ok(ConnectionState {
            dpy,
            root,
            width,
            height,
            xi_opcode,
            xi2,
            vcp,
            last_watchdog: std::time::Instant::now(),
            last_input: None,
            wake,
            strips: HashMap::new(),
            active: None,
            entry: (0, 0),
            prev_core: (0, 0),
            pressed: Default::default(),
            edge: Default::default(),
            pending: VecDeque::new(),
            event_tx,
            exit: false,
        })
    }
}

/// Set up XI2 raw motion. During any grab the server only delivers raw
/// events to the grabbing client, so the capture grab itself must be an
/// XI device grab (XIGrabDevice on the master pointer). Returns
/// `(xi2_available, master_pointer_id)`; the device id is 0 when the
/// extension is missing or no master pointer is found (the backend then
/// falls back to core `MotionNotify` deltas without confinement).
fn init_xi2(dpy: *mut xlib::Display, root: c_ulong, xi_opcode: &mut c_int) -> (bool, c_int) {
    unsafe {
        let name = b"XInputExtension\0";
        let (mut event_base, mut error_base) = (0, 0);
        let present = xlib::XQueryExtension(
            dpy,
            name.as_ptr() as *const c_char,
            xi_opcode,
            &mut event_base,
            &mut error_base,
        );
        if present == 0 {
            log::warn!("no XInputExtension; falling back to core motion deltas");
            return (false, 0);
        }

        let (mut major, mut minor) = (xinput2::XI_2_Major, 2);
        if xinput2::XIQueryVersion(dpy, &mut major, &mut minor) != 0 {
            log::warn!("XI2 not available (query failed); falling back to core motion deltas");
            return (false, 0);
        }

        let mut mask = [0u8; XI_MASK_BYTES];
        XISetMask(&mut mask, xinput2::XI_RawMotion);
        let mut event_mask = XIEventMask {
            deviceid: xinput2::XIAllMasterDevices,
            mask_len: mask.len() as c_int,
            mask: mask.as_mut_ptr(),
        };
        if xinput2::XISelectEvents(dpy, root, &mut event_mask, 1) != 0 {
            log::warn!("failed to select XI_RawMotion; falling back to core motion deltas");
            return (false, 0);
        }
        log::debug!("selected XI_RawMotion (XI2 {major}.{minor})");

        /* find the master pointer (VCP): the grab target and the device
        whose raw deltas we consume */
        let mut ndevices: c_int = 0;
        let devices = xinput2::XIQueryDevice(dpy, xinput2::XIAllMasterDevices, &mut ndevices);
        if devices.is_null() || ndevices <= 0 {
            log::warn!("XIQueryDevice failed; falling back to core motion deltas");
            return (false, 0);
        }
        let mut vcp = 0;
        for i in 0..ndevices as isize {
            let info = devices.offset(i);
            if (*info)._use == xinput2::XIMasterPointer {
                vcp = (*info).deviceid;
                break;
            }
        }
        /* XIFreeDeviceInfo releases the whole XIQueryDevice array */
        xinput2::XIFreeDeviceInfo(devices);
        if vcp == 0 {
            log::warn!("no master pointer found; falling back to core motion deltas");
            return (false, 0);
        }
        (true, vcp)
    }
}

/// Drain the X event queue non-blockingly (`XPending` first, never
/// block in `XNextEvent`).
fn pump_x_events(state: &mut ConnectionState) {
    while unsafe { xlib::XPending(state.dpy) } > 0 {
        let mut ev: xlib::XEvent = unsafe { std::mem::zeroed() };
        unsafe {
            xlib::XNextEvent(state.dpy, &mut ev);
        }
        handle_event(state, ev);
    }
}

fn handle_event(state: &mut ConnectionState, ev: xlib::XEvent) {
    let event_type = ev.get_type();
    // N1: any event on our connection that reflects physical input
    // (crossings, grabbed motion/keys/buttons) marks the controller as
    // present. X events only reach this connection from our own strips
    // and our own grabs, so nothing foreign pollutes the timestamp.
    match event_type {
        xlib::EnterNotify
        | xlib::LeaveNotify
        | xlib::MotionNotify
        | xlib::ButtonPress
        | xlib::ButtonRelease
        | xlib::KeyPress
        | xlib::KeyRelease
        | xlib::GenericEvent => state.last_input = Some(std::time::Instant::now()),
        _ => {}
    }
    match event_type {
        xlib::EnterNotify => {
            let crossing = unsafe { ev.crossing };
            handle_enter(state, &crossing);
        }
        xlib::LeaveNotify => {
            let crossing = unsafe { ev.crossing };
            handle_leave(state, &crossing);
        }
        xlib::MotionNotify => {
            let motion = unsafe { ev.motion };
            handle_core_motion(state, &motion);
        }
        xlib::ButtonPress | xlib::ButtonRelease => {
            let button = unsafe { ev.button };
            handle_button(state, button.button, event_type == xlib::ButtonPress);
        }
        xlib::KeyPress | xlib::KeyRelease => {
            let key = unsafe { ev.key };
            handle_key(state, &key, event_type == xlib::KeyPress);
        }
        xlib::GenericEvent => {
            let cookie = unsafe { ev.generic_event_cookie };
            handle_generic_event(state, &cookie);
        }
        _ => { /* other events (mapping notifications etc.) are irrelevant */ }
    }
}

/// Pointer entered a barrier strip: plain crossings (mode ==
/// NotifyNormal) of a configured strip activate capture. Ungrab
/// artifacts (generated when the grab ends and the pointer is still in
/// the strip) must not re-activate.
fn handle_enter(state: &mut ConnectionState, crossing: &xlib::XCrossingEvent) {
    if crossing.mode != xlib::NotifyNormal {
        return;
    }
    let Some(&pos) = state
        .strips
        .iter()
        .find(|(_, &w)| w == crossing.window)
        .map(|(p, _)| p)
    else {
        return;
    };

    // Edge hysteresis (upstream ledger item 2): a strip trigger within
    // 250 ms of the last release (or of the last activation) is a
    // crossing artifact of the grab/edge, not a human edge crossing —
    // activating it produces the enter half of an enter/leave storm.
    if !state.edge.can_activate(std::time::Instant::now()) {
        log::debug!("suppressed edge trigger within the entry-suppression window");
        return;
    }

    if let Some(active) = state.active {
        if active == pos {
            return;
        }
        /* the capture grab is unconfined, so the cursor can reach another
        strip while a session is active — switch the active client like
        the windows backend does */
        log::debug!("capture switches {active} -> {pos}");
        activate_cursor_at(state, pos);
        state.emit(pos, CaptureEvent::Begin);
        return;
    }

    activate(state, pos);
}

/// The cursor left a strip. The capture grab is unconfined, so a
/// `NotifyNormal` leave of the active strip is ordinary roaming — only
/// `NotifyUngrab` means the grab was lost (stolen by another client):
/// release internally.
fn handle_leave(state: &mut ConnectionState, crossing: &xlib::XCrossingEvent) {
    if crossing.mode != xlib::NotifyUngrab {
        return;
    }
    if state.active.is_none() {
        return;
    }
    let active_strip = state.active.and_then(|pos| state.strips.get(&pos).copied());
    if active_strip == Some(crossing.window) {
        log::warn!("lost the active grab; releasing x11 capture");
        release_capture(state, false, true);
    }
}

/// Activate capture for the client at `pos`: grab the pointer and the
/// keyboard, then emit `Begin`. Failing grabs abort the activation
/// instead of producing a half-captured session.
///
/// The pointer grab is an XI *device* grab on the master pointer when XI2
/// is available: on Xorg, raw events are suppressed for every client
/// while any grab is active except the XI grabbing client (verified
/// on-device in Task 9 — a core `XGrabPointer`, confined or not, stops
/// `XI_RawMotion` delivery entirely). Without XI2, fall back to a plain
/// unconfined core grab (core `MotionNotify` chaining supplies deltas).
/// No confine-to window in either case: the cursor pins at the screen
/// edge naturally, and confinement was observed to suppress delivery of
/// the very events the grab is meant to feed.
fn activate(state: &mut ConnectionState, pos: Position) {
    unsafe {
        let mut pointer_grabbed = false;
        if state.xi2 && state.vcp != 0 {
            let mut grab_mask = [0u8; XI_MASK_BYTES];
            XISetMask(&mut grab_mask, xinput2::XI_Motion);
            XISetMask(&mut grab_mask, xinput2::XI_ButtonPress);
            XISetMask(&mut grab_mask, xinput2::XI_ButtonRelease);
            let mut grab_event_mask = XIEventMask {
                deviceid: state.vcp,
                mask_len: grab_mask.len() as c_int,
                mask: grab_mask.as_mut_ptr(),
            };
            let grab_window = state.strips.get(&pos).copied().unwrap_or(state.root);
            let status = xinput2::XIGrabDevice(
                state.dpy,
                state.vcp,
                grab_window,
                xlib::CurrentTime,
                0, /* cursor: None */
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
                0, /* owner_events = False: while active, events must not
                   reach local applications (windows hook parity) */
                &mut grab_event_mask,
            );
            if status == 0 {
                pointer_grabbed = true;
                log::debug!("XI device grab on master pointer {} for {pos}", state.vcp);
            } else {
                log::warn!("XIGrabDevice failed ({status}); falling back to core pointer grab");
            }
        }
        if !pointer_grabbed {
            /* owner_events = 0: while active, buttons must not reach local
            applications, mirroring the windows hook returning LRESULT(1) */
            let status = xlib::XGrabPointer(
                state.dpy,
                state.root,
                0,
                (xlib::ButtonPressMask | xlib::ButtonReleaseMask | xlib::PointerMotionMask) as u32,
                xlib::GrabModeAsync,
                xlib::GrabModeAsync,
                0, /* confine_to: None (unconfined) */
                0, /* cursor: None */
                xlib::CurrentTime,
            );
            if status != xlib::GrabSuccess {
                log::warn!("XGrabPointer failed ({status}); not activating");
                return;
            }
        }
        let kb = xlib::XGrabKeyboard(
            state.dpy,
            state.root,
            0,
            xlib::GrabModeAsync,
            xlib::GrabModeAsync,
            xlib::CurrentTime,
        );
        if kb != xlib::GrabSuccess {
            log::warn!("XGrabKeyboard failed ({kb}); aborting activation");
            if pointer_grabbed {
                xinput2::XIUngrabDevice(state.dpy, state.vcp, xlib::CurrentTime);
            } else {
                xlib::XUngrabPointer(state.dpy, xlib::CurrentTime);
            }
            return;
        }
    }

    activate_cursor_at(state, pos);
    log::debug!("x11 capture activated @ {pos}, entry {:?}", state.entry);
    state.emit(pos, CaptureEvent::Begin);
    unsafe {
        xlib::XFlush(state.dpy);
    }
}

/// Place the session cursor at the entry-inset position (upstream
/// ledger item 2: never at the shared edge, never at the screen
/// center), re-base the core-delta chain on the warped position and
/// record the activation in the edge guard. Used by both the fresh
/// activation and the active-switch paths.
///
/// The warp happens BEFORE the base is queried (with an XFlush so the
/// server applied it), so the fallback core-delta chain stays correct
/// — XI2 raw deltas are device-relative and unaffected either way.
fn activate_cursor_at(state: &mut ConnectionState, pos: Position) {
    unsafe {
        let (x, y) = query_pointer(state);
        let (nx, ny) = edge::entry_inset(pos, state.width, state.height, x, y);
        xlib::XWarpPointer(state.dpy, 0, state.root, 0, 0, 0, 0, nx, ny);
        xlib::XFlush(state.dpy);
    }
    let entry = query_pointer(state);
    state.entry = entry;
    state.prev_core = entry;
    state.active = Some(pos);
    state.edge.note_activation(std::time::Instant::now());
}

/// Core pointer motion is only used when XI2 raw motion is unavailable:
/// deltas are chained between successive `MotionNotify` positions.
/// (With XI2, raw events supply the deltas and core motion is noise.)
fn handle_core_motion(state: &mut ConnectionState, motion: &xlib::XMotionEvent) {
    if state.xi2 {
        return;
    }
    let Some(pos) = state.active else {
        return;
    };
    let (dx, dy) = (motion.x - state.prev_core.0, motion.y - state.prev_core.1);
    state.prev_core = (motion.x, motion.y);
    if dx == 0 && dy == 0 {
        return;
    }
    state.emit(
        pos,
        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: dx as f64,
            dy: dy as f64,
        })),
    );
}

fn handle_button(state: &mut ConnectionState, detail: u32, press: bool) {
    let Some(pos) = state.active else {
        return;
    };
    if let Some(button) = x_button_to_button(detail) {
        state.emit(
            pos,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                time: 0,
                button,
                state: u32::from(press),
            })),
        );
    } else if press {
        if let Some((axis, value)) = x_button_to_wheel(detail) {
            state.emit(
                pos,
                CaptureEvent::Input(Event::Pointer(PointerEvent::AxisDiscrete120 {
                    axis,
                    value,
                })),
            );
        }
    }
    /* wheel button releases are ignored (a wheel click is a single
    event, like WM_MOUSEWHEEL in the windows backend) */
}

/// Grabbed keyboard events: X keycode → evdev scancode = keycode - 8.
fn handle_key(state: &mut ConnectionState, key: &xlib::XKeyEvent, press: bool) {
    let Some(pos) = state.active else {
        return;
    };
    let Some(linux_code) = x_keycode_to_linux(key.keycode) else {
        return;
    };
    let Ok(scan) = <input_event::scancode::Linux as TryFrom<u32>>::try_from(linux_code) else {
        log::debug!("unmapped evdev scancode {linux_code}");
        return;
    };
    // PANIC RELEASE CHORD (upstream ledger item 3, IL #1056): all four
    // left-hand release modifiers + Escape, detected ENTIRELY inside
    // the event thread — no protocol state, no async consumer, no peer
    // involved. Ungrab everything and exit the daemon process; the
    // user regains their machine immediately.
    if press {
        state.pressed.insert(scan);
    } else {
        state.pressed.remove(&scan);
    }
    if press && panic_chord_held(&state.pressed) {
        log::error!(
            "PANIC RELEASE CHORD held (Ctrl+Shift+Alt+Meta+Esc): ungrabbing and exiting, \
             regardless of protocol state — restart Crossover to share again"
        );
        release_capture(state, false, false);
        std::process::exit(0);
    }
    state.emit(
        pos,
        CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: scan as u32,
            state: press as u8,
        })),
    );
}

/// XI2 raw motion: the only delta source that works while the pointer
/// is confined to the barrier strip, since raw events are not affected
/// by grabs.
fn handle_generic_event(state: &mut ConnectionState, cookie: &xlib::XGenericEventCookie) {
    if state.xi_opcode == 0 || cookie.extension != state.xi_opcode {
        return;
    }
    if cookie.evtype != xinput2::XI_RawMotion
        && cookie.evtype != xinput2::XI_ButtonPress
        && cookie.evtype != xinput2::XI_ButtonRelease
    {
        /* XI_Motion (absolute device events from the grab) is noise:
        raw motion supplies the deltas */
        return;
    }
    let Some(pos) = state.active else {
        return;
    };
    unsafe {
        let mut cookie = *cookie;
        if xlib::XGetEventData(state.dpy, &mut cookie) == 0 {
            return;
        }
        if cookie.evtype == xinput2::XI_RawMotion {
            if !state.xi2 {
                xlib::XFreeEventData(state.dpy, &mut cookie);
                return;
            }
            let raw = cookie.data as *const XIRawEvent;
            if raw.is_null() {
                xlib::XFreeEventData(state.dpy, &mut cookie);
                return;
            }
            let (dx, dy) = raw_motion_delta(&*raw);
            xlib::XFreeEventData(state.dpy, &mut cookie);
            if dx == 0.0 && dy == 0.0 {
                return;
            }
            state.emit(
                pos,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { time: 0, dx, dy })),
            );
        } else {
            /* XI button events from the XI device grab: `detail` uses the
            same numbering as core buttons (1=left, 4..=wheel) */
            let dev = cookie.data as *const XIDeviceEvent;
            if dev.is_null() {
                xlib::XFreeEventData(state.dpy, &mut cookie);
                return;
            }
            let detail = (*dev).detail;
            xlib::XFreeEventData(state.dpy, &mut cookie);
            handle_button(
                state,
                detail.max(0) as u32,
                cookie.evtype == xinput2::XI_ButtonPress,
            );
        }
    }
}

/// Extract (dx, dy) from an XIRawEvent. Pointer valuators are x = 0,
/// y = 1. `raw_values` is indexed by valuator number (one entry per
/// possible valuator, the layout libXi produces for cookie data).
///
/// All index arithmetic is bounds-checked: a malformed event yields
/// (0, 0) instead of a panic.
fn raw_motion_delta(raw: &XIRawEvent) -> (f64, f64) {
    let valuators: &XIValuatorState = &raw.valuators;
    if valuators.mask_len <= 0 || valuators.mask.is_null() || raw.raw_values.is_null() {
        return (0.0, 0.0);
    }
    let mask = unsafe { slice::from_raw_parts(valuators.mask, valuators.mask_len as usize) };
    let n = mask.len() * 8;
    let raw_values = unsafe { slice::from_raw_parts(raw.raw_values, n) };
    super::extract_raw_delta(mask, raw_values)
}

/// Buffer an event for delivery, coalescing consecutive motion deltas
/// for the same position (same discipline as the windows backend's hook
/// buffer), then trim the buffer to [`MAX_PENDING`].
impl ConnectionState {
    fn emit(&mut self, pos: Position, ev: CaptureEvent) {
        coalesce_motion(&mut self.pending, pos, ev);
        while self.pending.len() > MAX_PENDING {
            drop_oldest_motion(&mut self.pending);
        }
    }
}

/// Drop the oldest buffered motion event to stay within [`MAX_PENDING`]:
/// fast mouse input degrades gracefully (the cursor jumps), while
/// `Begin`/button/key events must not be lost.
fn drop_oldest_motion(pending: &mut VecDeque<(Position, CaptureEvent)>) {
    let victim = pending
        .iter()
        .position(|(_, ev)| {
            matches!(
                ev,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { .. }))
            )
        })
        .unwrap_or(0);
    match pending.remove(victim) {
        Some((_, dropped)) => {
            log::warn!("x11 event buffer full; dropping buffered event ({dropped})");
        }
        None => log::warn!("x11 event buffer full; could not drop an event"),
    }
}

/// Coalesce consecutive pointer-motion deltas for the same position
/// into the last buffered event. Exposed for the geometry/logic unit
/// tests in the parent module.
pub(crate) fn coalesce_motion(
    pending: &mut VecDeque<(Position, CaptureEvent)>,
    pos: Position,
    ev: CaptureEvent,
) {
    if let (
        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, dy, .. })),
        Some((
            last_pos,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                dx: last_dx,
                dy: last_dy,
                ..
            })),
        )),
    ) = (&ev, pending.back_mut())
    {
        if *last_pos == pos {
            *last_dx += *dx;
            *last_dy += *dy;
            return;
        }
    }
    pending.push_back((pos, ev));
}

/// Send all buffered events to the async consumer with bounded
/// `try_send` (never blocks the thread). When the channel is full the
/// remainder stays buffered and is retried on the next loop iteration;
/// when the consumer is gone the buffer is dropped.
fn flush_pending(state: &mut ConnectionState) {
    while let Some(&(pos, ev)) = state.pending.front() {
        match state.event_tx.try_send((pos, ev)) {
            Ok(()) => {
                state.pending.pop_front();
            }
            Err(TrySendError::Full(_)) => break,
            Err(TrySendError::Closed(_)) => {
                state.pending.clear();
                break;
            }
        }
    }
}

fn teardown(state: &mut ConnectionState) {
    release_capture(state, false, false);
    flush_pending(state);
    for (_, win) in state.strips.drain() {
        unsafe {
            xlib::XDestroyWindow(state.dpy, win);
        }
    }
    unsafe {
        xlib::XFlush(state.dpy);
        if !state.dpy.is_null() {
            xlib::XCloseDisplay(state.dpy);
        }
    }
    state.dpy = ptr::null_mut();
    log::debug!("x11 capture thread exited");
}

/// X protocol errors are contained: logged, then processing continues.
unsafe extern "C" fn x_error_handler(
    _dpy: *mut xlib::Display,
    event: *mut xlib::XErrorEvent,
) -> c_int {
    if !event.is_null() {
        let e = &*event;
        log::warn!(
            "x11 error (code {}, request {}, minor {}) - ignored",
            e.error_code,
            e.request_code,
            e.minor_code
        );
    }
    0
}

/// The X connection is dead (server restarted / session over). There is
/// no way back into a running Xlib on this connection; exiting keeps the
/// failure visible to the service manager instead of silently limping
/// along with a broken grab. Mirrors the default Xlib behavior, but with
/// a clear log line.
unsafe extern "C" fn x_io_error_handler(_dpy: *mut xlib::Display) -> c_int {
    log::error!("x11 connection lost (fatal IO error); exiting");
    std::process::exit(1);
}
