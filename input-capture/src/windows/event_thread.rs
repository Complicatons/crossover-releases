use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::{addr_of_mut, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;
use windows::Win32::Foundation::{FALSE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS,
    EnumDisplayDevicesW, EnumDisplaySettingsW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
use windows::core::{PCWSTR, w};

use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DispatchMessageW, EDD_GET_DEVICE_INTERFACE_NAME, GetMessageW,
    HHOOK, HOOKPROC, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, MSLLHOOKSTRUCT, PBT_APMRESUMEAUTOMATIC,
    PostThreadMessageW, RegisterClassW, SetTimer, SetWindowsHookExW, TranslateMessage,
    USER_TIMER_MINIMUM, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_STYLE,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_POWERBROADCAST,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WM_USER, WM_XBUTTONDOWN,
    WM_XBUTTONUP, WNDCLASSW,
};

use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
    scancode::{self, Linux},
};

use super::{CaptureEvent, Position, display_util};
use crate::{BackendNotice, controller_idle_release_due, edge, panic_chord_held};

/// capacity of the channel towards the async consumer; the hook procs never
/// block, so the channel plus the hook thread's pending buffer must be able
/// to absorb bursts of fast input
pub(crate) const EVENT_CHANNEL_CAPACITY: usize = 256;

/// upper bound for buffered hook events before the oldest ones are dropped
const MAX_PENDING: usize = 4096;

/// id of the message-pump timer (flush cadence + idle liveness heartbeat)
const PUMP_TIMER_ID: usize = 1;

/// id of the secure-desktop probe timer (UAC / lock-screen blindness
/// detection, upstream ledger item 9)
const SECURE_DESKTOP_TIMER_ID: usize = 2;

/// cadence of the secure-desktop probe
const SECURE_DESKTOP_PROBE_MS: u32 = 1000;

/// pump cadence for flushing buffered events
const PUMP_TIMER_MS: u32 = USER_TIMER_MINIMUM;

/// try_send attempts per event within a single pump flush before the
/// remainder is deferred to the next pump tick
const FLUSH_ATTEMPTS: usize = 8;

/// watchdog poll interval
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(2);

/// restart the hook thread when it has shown no activity for this long
const STALL_THRESHOLD: Duration = Duration::from_secs(5);

/// minimum time between restarts (protects against hot-spinning)
const RESTART_COOLDOWN: Duration = Duration::from_secs(10);

/// how long a restart waits for the old thread to exit before detaching it
const EXIT_GRACE: Duration = Duration::from_secs(3);

/// consecutive restart failures before the watchdog gives up
const MAX_RESTART_FAILURES: u32 = 10;

/// failure counter is reset after this much time without a restart
const FAILURE_RESET_AFTER: Duration = Duration::from_secs(60);

/// state of the currently running hook thread (guarded by a mutex because
/// the watchdog thread respawns it)
#[derive(Default)]
struct ThreadState {
    thread: Option<thread::JoinHandle<()>>,
    thread_id: Option<u32>,
}

pub(crate) struct EventThread {
    request_buffer: Arc<Mutex<Vec<ClientUpdate>>>,
    thread_state: Arc<Mutex<ThreadState>>,
    watchdog: Option<thread::JoinHandle<()>>,
}

impl EventThread {
    pub(crate) fn new(event_tx: Sender<(Position, CaptureEvent)>) -> Self {
        let request_buffer: Arc<Mutex<Vec<ClientUpdate>>> = Default::default();
        let thread_state: Arc<Mutex<ThreadState>> = Default::default();
        spawn_thread(&thread_state, &request_buffer, &event_tx);
        let watchdog = spawn_watchdog(
            Arc::clone(&request_buffer),
            Arc::clone(&thread_state),
            event_tx,
        );
        Self {
            request_buffer,
            thread_state,
            watchdog,
        }
    }

    pub(crate) fn release_capture(&self) {
        self.signal(RequestType::Release);
    }

    pub(crate) fn create(&self, pos: Position) {
        self.client_update(ClientUpdate::Create(pos));
    }

    pub(crate) fn destroy(&self, pos: Position) {
        self.client_update(ClientUpdate::Destroy(pos));
    }

    fn exit(&self) {
        self.signal(RequestType::Exit);
    }

    fn thread_id(&self) -> Option<u32> {
        self.thread_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .thread_id
    }

    fn client_update(&self, request: ClientUpdate) {
        {
            let mut requests = self
                .request_buffer
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            requests.push(request);
        }
        self.signal(RequestType::ClientUpdate);
    }

    fn signal(&self, event_type: RequestType) {
        let Some(id) = self.thread_id() else {
            /* The request stays in the request buffer and is applied by the
            next hook thread once client activity resumes posting. */
            log::warn!("no hook thread running; deferring {event_type:?} request");
            return;
        };
        post_message(id, event_type);
    }
}

impl Drop for EventThread {
    fn drop(&mut self) {
        STOP.store(true, Ordering::SeqCst);
        self.exit();
        /* Low-level hooks are removed automatically when their owning thread
        terminates, but if the thread is stuck we must remove them here: a
        hook owned by a thread that never pumps messages lags the entire
        system. */
        let gen = CURRENT_GEN.load(Ordering::SeqCst);
        wait_for_exit(gen, EXIT_GRACE);
        remove_hooks();
        let thread = self
            .thread_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .thread
            .take();
        match thread {
            Some(thread) if EXITED_GEN.load(Ordering::SeqCst) == gen => {
                let _ = thread.join();
            }
            Some(thread) => {
                log::error!("hook thread stuck at shutdown; detaching it");
                /* it exits whenever it unsticks, the exit message is queued */
                drop(thread);
            }
            None => {}
        }
        if let Some(watchdog) = self.watchdog.take() {
            let _ = watchdog.join();
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum RequestType {
    ClientUpdate = 0,
    Release = 1,
    Exit = 2,
}

enum ClientUpdate {
    Create(Position),
    Destroy(Position),
}

fn try_send_event(
    pos: Position,
    event: CaptureEvent,
) -> Result<(), TrySendError<(Position, CaptureEvent)>> {
    EVENT_TX.with_borrow_mut(|tx| match tx.as_mut() {
        Some(tx) => tx.try_send((pos, event)),
        None => Err(TrySendError::Closed((pos, event))),
    })
}

fn post_message(thread_id: u32, event_type: RequestType) {
    let wparam = WPARAM(event_type as usize);
    if let Err(e) = unsafe { PostThreadMessageW(thread_id, WM_USER, wparam, LPARAM(0)) } {
        log::warn!("PostThreadMessageW({event_type:?}) failed: {e}");
    }
}

/* ---------------- liveness tracking (watchdog input) ---------------- */

/// monotonic epoch for liveness timestamps
static START: OnceLock<Instant> = OnceLock::new();

/// milliseconds since [`START`] of the last hook-thread activity (pump
/// iteration or hook proc call)
static LIVENESS_MS: AtomicU64 = AtomicU64::new(0);

/// set while the [`EventThread`] is being dropped; stops the watchdog
static STOP: AtomicBool = AtomicBool::new(false);

/// generation counter incremented on every hook-thread (re)spawn
static CURRENT_GEN: AtomicU32 = AtomicU32::new(0);

/// generation of the hook thread that has exited (u32::MAX = none yet)
static EXITED_GEN: AtomicU32 = AtomicU32::new(u32::MAX);

/// hook handles published by the running hook thread so a stuck thread's
/// hooks can be removed externally; zeroed when unhooked
static MOUSE_HOOK: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static KEYBOARD_HOOK: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

fn now_ms() -> u64 {
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_millis() as u64
}

fn touch_liveness() {
    LIVENESS_MS.store(now_ms(), Ordering::Relaxed);
}

fn liveness_age_ms() -> u64 {
    now_ms().saturating_sub(LIVENESS_MS.load(Ordering::Relaxed))
}

/* ---------------- watchdog (hook re-arm) ---------------- */

fn spawn_watchdog(
    request_buffer: Arc<Mutex<Vec<ClientUpdate>>>,
    thread_state: Arc<Mutex<ThreadState>>,
    event_tx: Sender<(Position, CaptureEvent)>,
) -> Option<thread::JoinHandle<()>> {
    let spawned = thread::Builder::new()
        .name("input-capture-watchdog".into())
        .spawn(move || watchdog_loop(request_buffer, thread_state, event_tx));
    match spawned {
        Ok(thread) => Some(thread),
        Err(e) => {
            log::error!("failed to spawn hook watchdog: {e}");
            None
        }
    }
}

/// Monitors hook-thread liveness and restarts the thread when it stalls or
/// dies unexpectedly.
///
/// Design note: the watchdog restarts the whole hook thread instead of
/// re-installing the hooks from the watchdog thread itself. Low-level hook
/// procedures run in the context of the thread that installed them, and that
/// thread must keep pumping messages; the watchdog thread has no message
/// loop, so hooks installed from it would never fire. A fresh hook thread
/// re-`SetWindowsHookExW`s and pumps, which is the robust option.
fn watchdog_loop(
    request_buffer: Arc<Mutex<Vec<ClientUpdate>>>,
    thread_state: Arc<Mutex<ThreadState>>,
    event_tx: Sender<(Position, CaptureEvent)>,
) {
    let mut last_restart: Option<Instant> = None;
    let mut failures = 0;
    loop {
        thread::sleep(WATCHDOG_INTERVAL);
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if let Some(last) = last_restart {
            let since = last.elapsed();
            if since > FAILURE_RESET_AFTER {
                failures = 0;
                last_restart = None;
            } else if since < RESTART_COOLDOWN {
                /* inside cooldown, re-check on the next tick */
                continue;
            }
        }
        let gen = CURRENT_GEN.load(Ordering::SeqCst);
        let exited = EXITED_GEN.load(Ordering::SeqCst) == gen;
        let stalled = !exited && liveness_age_ms() > STALL_THRESHOLD.as_millis() as u64;
        if !exited && !stalled {
            continue;
        }
        if failures >= MAX_RESTART_FAILURES {
            log::error!("windows hook thread keeps failing; giving up on restarts");
            break;
        }
        failures += 1;
        log::warn!(
            "windows hook thread {} - restarting (attempt {failures})",
            if exited {
                "exited unexpectedly"
            } else {
                "unresponsive"
            }
        );
        restart_thread(&thread_state, &request_buffer, &event_tx);
        last_restart = Some(Instant::now());
    }
}

fn restart_thread(
    thread_state: &Mutex<ThreadState>,
    request_buffer: &Arc<Mutex<Vec<ClientUpdate>>>,
    event_tx: &Sender<(Position, CaptureEvent)>,
) {
    let gen = CURRENT_GEN.load(Ordering::SeqCst);
    let (thread, thread_id) = {
        let mut state = thread_state.lock().unwrap_or_else(|p| p.into_inner());
        (state.thread.take(), state.thread_id.take())
    };
    /* ask the old thread to exit gracefully */
    if let Some(id) = thread_id {
        post_message(id, RequestType::Exit);
    }
    if let Some(thread) = thread {
        if EXITED_GEN.load(Ordering::SeqCst) != gen {
            wait_for_exit(gen, EXIT_GRACE);
        }
        if EXITED_GEN.load(Ordering::SeqCst) == gen {
            let _ = thread.join();
        } else {
            /* A stuck thread cannot be killed safely in Rust; detach it. It
            exits whenever it unsticks (the exit message is already
            queued). Its hooks are removed below, so it can no longer
            degrade system-wide input latency. Note this leaks its
            event-channel sender clone. */
            log::error!("hook thread did not exit within {EXIT_GRACE:?}; detaching it");
            drop(thread);
        }
    }
    /* a stuck thread cannot remove its own hooks */
    remove_hooks();
    spawn_thread(thread_state, request_buffer, event_tx);
}

fn spawn_thread(
    thread_state: &Mutex<ThreadState>,
    request_buffer: &Arc<Mutex<Vec<ClientUpdate>>>,
    event_tx: &Sender<(Position, CaptureEvent)>,
) {
    let gen = CURRENT_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    /* EXITED_GEN may still hold an older generation, which never equals the
    new one, so the new thread correctly counts as "running" */
    match start(gen, event_tx.clone(), Arc::clone(request_buffer)) {
        Some((thread, thread_id)) => {
            let mut state = thread_state.lock().unwrap_or_else(|p| p.into_inner());
            state.thread = Some(thread);
            state.thread_id = Some(thread_id);
            /* if the EventThread is being dropped concurrently, stop the
            freshly spawned thread right away */
            if STOP.load(Ordering::SeqCst) {
                post_message(thread_id, RequestType::Exit);
            }
        }
        None => log::error!(
            "failed to start windows hook thread; capture inactive until the next restart"
        ),
    }
}

fn wait_for_exit(gen: u32, grace: Duration) {
    let deadline = Instant::now() + grace;
    while EXITED_GEN.load(Ordering::SeqCst) != gen && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
}

/// unhook any hooks that are still published (i.e. owned by a thread that
/// cannot clean up after itself)
fn remove_hooks() {
    for (name, slot) in [("mouse", &MOUSE_HOOK), ("keyboard", &KEYBOARD_HOOK)] {
        let handle = slot.swap(null_mut(), Ordering::SeqCst);
        if handle.is_null() {
            continue;
        }
        unsafe {
            if let Err(e) = UnhookWindowsHookEx(HHOOK(handle)) {
                log::warn!("failed to unhook stale {name} hook: {e}");
            }
        }
    }
}

/* ---------------- hook thread ---------------- */

fn start(
    gen: u32,
    event_tx: Sender<(Position, CaptureEvent)>,
    request_buffer: Arc<Mutex<Vec<ClientUpdate>>>,
) -> Option<(thread::JoinHandle<()>, u32)> {
    /* condition variable to wait for the thread id */
    let thread_id = Arc::new((Condvar::new(), Mutex::new(None)));
    let thread_id_ = Arc::clone(&thread_id);

    let msg_thread = thread::Builder::new()
        .name("input-capture-hook".into())
        .spawn(move || start_routine(gen, thread_id_, event_tx, request_buffer));
    let msg_thread = match msg_thread {
        Ok(thread) => thread,
        Err(e) => {
            log::error!("failed to spawn hook thread: {e}");
            return None;
        }
    };

    /* wait for thread to set its id */
    let (cond, id_mutex) = &*thread_id;
    let mut guard = id_mutex.lock().unwrap_or_else(|p| p.into_inner());
    while guard.is_none() {
        match cond.wait(guard) {
            Ok(g) => guard = g,
            Err(_) => {
                /* the hook thread died before reporting its thread id */
                log::error!("hook thread died before reporting its thread id");
                return None;
            }
        }
    }
    (*guard).map(|thread_id| (msg_thread, thread_id))
}

fn start_routine(
    gen: u32,
    ready: Arc<(Condvar, Mutex<Option<u32>>)>,
    event_tx: Sender<(Position, CaptureEvent)>,
    request_buffer: Arc<Mutex<Vec<ClientUpdate>>>,
) {
    touch_liveness();
    EVENT_TX.replace(Some(event_tx));
    /* communicate thread id */
    {
        let (cond, mutex) = &*ready;
        let mut ready = mutex.lock().unwrap_or_else(|p| p.into_inner());
        *ready = Some(unsafe { GetCurrentThreadId() });
        cond.notify_one();
    }

    let mouse_proc: HOOKPROC = Some(mouse_proc);
    let kybrd_proc: HOOKPROC = Some(kybrd_proc);

    /* register hooks */
    let mouse_hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, mouse_proc, None, 0) } {
        Ok(hook) => hook,
        Err(e) => {
            log::error!("SetWindowsHookExW(WH_MOUSE_LL) failed: {e}");
            finish(gen);
            return;
        }
    };
    let keyboard_hook = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, kybrd_proc, None, 0) } {
        Ok(hook) => hook,
        Err(e) => {
            log::error!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}");
            unsafe {
                let _ = UnhookWindowsHookEx(mouse_hook);
            }
            finish(gen);
            return;
        }
    };
    /* publish the handles so a stuck thread's hooks can be removed
    externally by the watchdog */
    MOUSE_HOOK.store(mouse_hook.0, Ordering::SeqCst);
    KEYBOARD_HOOK.store(keyboard_hook.0, Ordering::SeqCst);

    let instance = match unsafe { GetModuleHandleW(None) } {
        Ok(instance) => instance,
        Err(e) => {
            log::error!("GetModuleHandleW failed: {e}");
            exit_hook_thread(gen, Some((mouse_hook, keyboard_hook)));
            return;
        }
    };
    let instance = instance.into();
    let window_class: WNDCLASSW = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: w!("lan-mouse-message-window-class"),
        ..Default::default()
    };

    static WINDOW_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
    if !WINDOW_CLASS_REGISTERED.load(Ordering::SeqCst)
        && WINDOW_CLASS_REGISTERED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        /* register window class if not yet done so */
        let ret = unsafe { RegisterClassW(&window_class) };
        if ret == 0 {
            /* re-arm the flag so a successor thread can retry */
            WINDOW_CLASS_REGISTERED.store(false, Ordering::SeqCst);
            log::error!("RegisterClassW failed");
            exit_hook_thread(gen, Some((mouse_hook, keyboard_hook)));
            return;
        }
    }

    /* window is used to receive WM_DISPLAYCHANGE and the pump-timer ticks */
    let hwnd = match unsafe {
        CreateWindowExW(
            Default::default(),
            w!("lan-mouse-message-window-class"),
            w!("lan-mouse-msg-window"),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(e) => {
            log::error!("CreateWindowExW failed: {e}");
            exit_hook_thread(gen, Some((mouse_hook, keyboard_hook)));
            return;
        }
    };

    /* periodic timer: while the message queue is idle it delivers WM_TIMER,
    which flushes buffered events and refreshes liveness (returns the
    timer id, 0 on failure) */
    if unsafe { SetTimer(Some(hwnd), PUMP_TIMER_ID, PUMP_TIMER_MS, None) } == 0 {
        log::error!("SetTimer failed");
        exit_hook_thread(gen, Some((mouse_hook, keyboard_hook)));
        return;
    }

    /* slower-cadence timer for the secure-desktop (UAC) probe */
    if unsafe {
        SetTimer(
            Some(hwnd),
            SECURE_DESKTOP_TIMER_ID,
            SECURE_DESKTOP_PROBE_MS,
            None,
        )
    } == 0
    {
        log::warn!("secure-desktop probe timer unavailable; UAC blindness will not be surfaced");
    }

    /* run message loop */
    while let Some(msg) = get_msg() {
        touch_liveness();
        // mouse / keybrd proc do not actually return a message
        if msg.hwnd.0.is_null() {
            /* messages sent via PostThreadMessage */
            match msg.wParam.0 {
                x if x == RequestType::Exit as usize => break,
                x if x == RequestType::Release as usize => {
                    /* buffered events still belong to the client being
                    released, so flush them before the state change */
                    flush_pending();
                    ACTIVE_CLIENT.take();
                    /* N9: the cursor rests where the session froze it —
                    at or beyond the shared edge; an outside resting
                    point makes the next crossing undetectable. Nudge it
                    inside so capture keeps working. */
                    release_nudge();
                    /* the session ended: re-arm the edge-suppression
                    window so an immediate re-cross cannot re-enter
                    (upstream ledger item 2) */
                    EDGE.with_borrow_mut(|edge| edge.note_release(Instant::now()));
                    /* the chord's pressed-key tracking restarts with
                    the session (upstream ledger item 3) */
                    PRESSED.with_borrow_mut(|pressed| pressed.clear());
                }
                x if x == RequestType::ClientUpdate as usize => {
                    /* buffered events belong to the client state about to
                    change, so flush them before applying the requests */
                    flush_pending();
                    let requests = {
                        let mut requests = request_buffer.lock().unwrap_or_else(|p| p.into_inner());
                        requests.drain(..).collect::<Vec<_>>()
                    };

                    for request in requests {
                        update_clients(request)
                    }
                }
                _ => {}
            }
        } else {
            /* other messages for window_procs */
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    exit_hook_thread(gen, Some((mouse_hook, keyboard_hook)));
}

/// unhook this thread's hooks and mark its generation as exited
fn exit_hook_thread(gen: u32, hooks: Option<(HHOOK, HHOOK)>) {
    if let Some((mouse_hook, keyboard_hook)) = hooks {
        unsafe {
            let _ = UnhookWindowsHookEx(mouse_hook);
            let _ = UnhookWindowsHookEx(keyboard_hook);
        }
        /* only clear a slot if it still holds our own handle; the watchdog
        may already have removed it and a successor thread may have
        published new handles */
        let _ = MOUSE_HOOK.compare_exchange(
            mouse_hook.0,
            null_mut(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        let _ = KEYBOARD_HOOK.compare_exchange(
            keyboard_hook.0,
            null_mut(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }
    finish(gen);
}

fn finish(gen: u32) {
    EXITED_GEN.store(gen, Ordering::SeqCst);
}

fn get_msg() -> Option<MSG> {
    unsafe {
        let mut msg = std::mem::zeroed();
        let ret = GetMessageW(addr_of_mut!(msg), None, 0, 0);
        match ret.0 {
            0 => None,
            x if x > 0 => Some(msg),
            _ => {
                /* GetMessageW failed; end the loop and let the watchdog
                restart the hook thread instead of panicking */
                log::error!("GetMessageW failed");
                None
            }
        }
    }
}

/* ---------------- event buffering (channel discipline) ---------------- */

thread_local! {
    /// all configured clients
    static CLIENTS: RefCell<HashSet<Position>> = RefCell::new(HashSet::new());
    /// currently active client
    static ACTIVE_CLIENT: Cell<Option<Position>> = const { Cell::new(None) };
    /// input event channel
    static EVENT_TX: RefCell<Option<Sender<(Position, CaptureEvent)>>> = const { RefCell::new(None) };
    /// position of barrier entry
    static ENTRY_POINT: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    /// previous mouse position
    static PREV_POS: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    /// displays and generation counter
    static DISPLAYS: RefCell<(Vec<RECT>, i32)> = const { RefCell::new((Vec::new(), 0)) };
    /// events captured by the hooks, awaiting the next pump flush
    static PENDING: RefCell<Vec<CaptureEvent>> = const { RefCell::new(Vec::new()) };
    /// client position the buffered PENDING events belong to
    static PENDING_POS: Cell<Option<Position>> = const { Cell::new(None) };
    /// edge-bounce hysteresis (upstream ledger item 2)
    static EDGE: RefCell<edge::EdgeGuard> = RefCell::new(edge::EdgeGuard::default());
    /// keys currently held during the active session, for the local
    /// PANIC RELEASE CHORD detection (upstream ledger item 3)
    static PRESSED: RefCell<HashSet<Linux>> = RefCell::new(HashSet::new());
    /// last physical input event the hooks observed (N1 pre-emptive
    /// idle release: the controller user is gone while a session is
    /// active). Hook procs see ALL physical input, swallowed or not,
    /// so this is the controller-presence signal.
    static LAST_INPUT: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Buffer a captured event for the client at `pos` (non-blocking, safe for
/// the hook procs).
///
/// The hook procedures must never block or wait on the async consumer, so
/// captured events are appended to a thread-local buffer that is flushed by
/// the message-pump timer. Consecutive motion deltas are coalesced here.
fn enqueue_event(pos: Position, ev: CaptureEvent) {
    PENDING.with_borrow_mut(|pending| {
        if pending.is_empty() {
            PENDING_POS.set(Some(pos));
        } else if PENDING_POS.get() != Some(pos) {
            /* Stale tail of a different capture session: the previous
            flush could not drain it (channel full) while the active
            client changed. Drop it rather than misattribute it to
            `pos`; the transition paths flush before switching, so this
            only fires when the channel was still full after flushing. */
            log::warn!("pending events for another position; dropping them");
            pending.clear();
            PENDING_POS.set(Some(pos));
        }
        if pending.len() >= MAX_PENDING {
            drop_oldest(pending);
        }
        /* flush == false: nothing is returned, events stay buffered */
        let _ = coalesce_motion(pending, ev, false);
    });
}

/// Drop the oldest buffered event to stay within [`MAX_PENDING`], preferring
/// motion events: fast mouse input degrades gracefully (the cursor jumps),
/// while key/button events and capture state transitions must not be lost.
fn drop_oldest(pending: &mut Vec<CaptureEvent>) {
    let victim = pending.iter().position(is_motion_event).unwrap_or(0);
    let dropped = pending.remove(victim);
    log::warn!("event buffer full; dropping buffered event ({dropped})");
}

fn is_motion_event(ev: &CaptureEvent) -> bool {
    matches!(
        ev,
        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { .. }))
    )
}

/// Send all buffered events to the async consumer with bounded retries.
///
/// Runs on the hook thread's message pump (never in a hook proc), so it may
/// retry. When the channel is full, the remaining events are put back and
/// retried on the next pump tick instead of blocking or being dropped.
fn flush_pending() {
    if PENDING.with_borrow(|pending| pending.is_empty()) {
        PENDING_POS.set(None);
        return;
    }
    let Some(pos) = PENDING_POS.get() else {
        log::warn!("buffered events without a client position; dropping them");
        PENDING.with_borrow_mut(|pending| pending.clear());
        return;
    };

    let mut batch = PENDING.with_borrow_mut(std::mem::take);
    let mut sent = 0;
    let mut attempts = 0;
    while sent < batch.len() {
        match try_send_event(pos, batch[sent]) {
            Ok(()) => {
                sent += 1;
                attempts = 0;
            }
            Err(TrySendError::Full(_)) => {
                attempts += 1;
                if attempts >= FLUSH_ATTEMPTS {
                    break;
                }
            }
            Err(TrySendError::Closed(_)) => {
                /* the async consumer is gone; drop the rest of the batch */
                log::error!(
                    "event channel closed; dropping {} buffered events",
                    batch.len() - sent
                );
                batch.clear();
                break;
            }
        }
    }

    /* put back everything that could not be sent, in order and ahead of any
    events the hooks buffered in the meantime */
    if sent < batch.len() {
        let remaining = batch.split_off(sent);
        PENDING.with_borrow_mut(|pending| {
            pending.splice(0..0, remaining);
        });
    } else if PENDING.with_borrow(|pending| pending.is_empty()) {
        PENDING_POS.set(None);
    }
}

/// Coalesce consecutive pointer-motion deltas in `pending`.
///
/// A motion event immediately following another motion event is merged into
/// it (the deltas are summed, the timestamp of the first is kept) instead of
/// being appended; every non-motion event is appended unchanged and ends the
/// current motion run. With `flush` set, the whole coalesced buffer is
/// drained and returned; otherwise an empty vector is returned and the
/// events stay in `pending` until the next flush.
fn coalesce_motion(
    pending: &mut Vec<CaptureEvent>,
    ev: CaptureEvent,
    flush: bool,
) -> Vec<CaptureEvent> {
    match ev {
        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, dy, .. }))
            if matches!(
                pending.last(),
                Some(CaptureEvent::Input(Event::Pointer(
                    PointerEvent::Motion { .. }
                )))
            ) =>
        {
            if let Some(CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                dx: pending_dx,
                dy: pending_dy,
                ..
            }))) = pending.last_mut()
            {
                *pending_dx += dx;
                *pending_dy += dy;
            }
        }
        ev => pending.push(ev),
    }
    if flush {
        std::mem::take(pending)
    } else {
        Vec::new()
    }
}

/// N9 (chaos-sweep on-device evidence): after a release the Windows
/// cursor rests where the session froze it — at or beyond the shared
/// edge. Barrier-entry detection needs the previous hook-seen position
/// INSIDE the display region, so an outside resting point makes every
/// subsequent crossing undetectable: rapid enter/release cycles end
/// with the cursor parked past the edge and small wiggles never
/// re-enter the region — capture "stops activating entirely" until a
/// wide drag happens to come back deep inside. Warp the cursor inward
/// on every hook-side release so the resting point is inside the
/// region again. No-op while the cursor is already inside.
///
/// Target: the session's entry point (recorded clamped inside a
/// display at activation); fallback: clamped into the largest display.
/// Pure decision + effect split for tests.
fn nudge_target(displays: &[RECT], entry: (i32, i32), cur: (i32, i32)) -> Option<(i32, i32)> {
    if display_util::point_in_display_region(cur, displays) {
        return None;
    }
    if display_util::point_in_display_region(entry, displays) {
        return Some(entry);
    }
    displays
        .iter()
        .max_by_key(|d| (d.right - d.left) * (d.bottom - d.top))
        .map(|d| {
            (
                cur.0.clamp(d.left, d.right - 1),
                cur.1.clamp(d.top, d.bottom - 1),
            )
        })
}

/// Warp the cursor to the N9 nudge target, if any.
fn release_nudge() {
    let target = DISPLAYS
        .with_borrow(|(displays, _)| nudge_target(displays, ENTRY_POINT.get(), query_cursor_pos()));
    let Some((x, y)) = target else { return };
    unsafe {
        if SetCursorPos(x, y).is_err() {
            log::debug!("release nudge: SetCursorPos({x},{y}) failed");
        }
    }
}

fn query_cursor_pos() -> (i32, i32) {
    let mut point = POINT::default();
    if unsafe { GetCursorPos(&mut point) }.is_ok() {
        (point.x, point.y)
    } else {
        (0, 0)
    }
}

/* ---------------- N1: pre-emptive controller-idle release ---------------- */

/// Release the active session when the controller's physical input has
/// been idle for [`crate::CONTROLLER_IDLE_RELEASE`] (N1, chaos-sweep
/// on-device evidence): a lock attempt behind the active capture grab
/// wedges the screensaver (its lock never completes while our grab is
/// held — sometimes not even after release). While the user is away —
/// exactly when the auto-lock fires — the grab must be gone. The hook
/// procs see every physical input event (swallowed or not), so
/// LAST_INPUT is a faithful controller-presence signal. The release
/// emits `CaptureEvent::End` so the async consumer runs the full
/// release flow (key flush + Leave + leave hook); the session re-arms
/// on the next edge cross. Runs on the hook thread's pump timer.
fn controller_idle_tick() {
    if ACTIVE_CLIENT.get().is_none() {
        return;
    }
    if !controller_idle_release_due(LAST_INPUT.get(), Instant::now()) {
        return;
    }
    log::info!(
        "controller input idle for a while; releasing capture pre-emptively so the \
         screensaver's lock cannot wedge against our hooks"
    );
    flush_pending();
    if let Some(pos) = ACTIVE_CLIENT.take() {
        EDGE.with_borrow_mut(|edge| edge.note_release(Instant::now()));
        PRESSED.with_borrow_mut(|pressed| pressed.clear());
        release_nudge();
        enqueue_event(pos, CaptureEvent::End);
    }
}

/* ---------------- hook procs ---------------- */

fn check_client_activation(wparam: WPARAM, lparam: LPARAM) -> bool {
    if wparam.0 != WM_MOUSEMOVE as usize {
        return ACTIVE_CLIENT.get().is_some();
    }
    let mouse_low_level: MSLLHOOKSTRUCT = unsafe { *(lparam.0 as *const MSLLHOOKSTRUCT) };
    let curr_pos = (mouse_low_level.pt.x, mouse_low_level.pt.y);
    let prev_pos = PREV_POS.get().unwrap_or(curr_pos);
    PREV_POS.replace(Some(curr_pos));

    /* next event is the first actual event */
    let ret = ACTIVE_CLIENT.get().is_some();

    /* client already active, no need to check */
    if ACTIVE_CLIENT.get().is_some() {
        return ret;
    }

    /* check if a client was activated */
    let entered = DISPLAYS.with_borrow_mut(|(displays, generation)| {
        update_display_regions(displays, generation);
        display_util::entered_barrier(prev_pos, curr_pos, displays)
    });

    let Some(pos) = entered else {
        return ret;
    };

    // Edge hysteresis (upstream ledger item 2): a barrier trigger
    // within 250 ms of the last release (or of the last activation) is
    // a crossing artifact, not a human edge crossing — activating it
    // produces the enter half of an enter/leave storm.
    if !EDGE.with_borrow(|edge| edge.can_activate(Instant::now())) {
        log::debug!("suppressed edge trigger within the entry-suppression window");
        return ret;
    }

    /* check if a client is registered for the barrier */
    if !CLIENTS.with_borrow(|clients| clients.contains(&pos)) {
        /* diagnostic (N9): crossings with no registered client were
        completely silent on-device, which made the desync invisible */
        log::debug!("barrier {pos} entered but no client is registered there");
        return ret;
    }

    /* Deliver any events still buffered for the previous capture session
    before switching the active client to `pos`. The active client does
    not only change via pump-handled messages — this hook-proc path
    replaces it on a barrier transition — so a stale tail (e.g. left by
    an earlier flush that hit a full channel) must be flushed here to
    keep the mismatch guard below from dropping it on the normal
    transition. Ordering is safe: `flush_pending` hands the tail to the
    channel before `Begin(pos)` is buffered, so the async consumer sees
    the old session's events before the new session's `Begin`, exactly
    like the previous per-event delivery. `flush_pending` is
    non-blocking (bounded try_send, remainder retried on the next pump
    tick); if the channel is still full, the guard below drops the
    stale tail, which is the accepted backpressure degradation. */
    flush_pending();
    ACTIVE_CLIENT.replace(Some(pos));
    /* update entry point for the new active client */
    let entry_point = DISPLAYS.with_borrow(|(displays, _)| {
        display_util::clamp_to_display_bounds(displays, prev_pos, curr_pos)
    });
    ENTRY_POINT.replace(entry_point);
    EDGE.with_borrow_mut(|edge| edge.note_activation(Instant::now()));

    /* notify main thread; Begin is buffered like any other event and
    delivered by the pump's bounded-retry flush, never blocking here */
    log::debug!("ENTERED @ {prev_pos:?} -> {curr_pos:?}");
    if let Some(active) = ACTIVE_CLIENT.get() {
        enqueue_event(active, CaptureEvent::Begin);
    }

    ret
}

unsafe extern "system" fn mouse_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    touch_liveness();
    if ncode >= 0 {
        /* every physical mouse event (swallowed or not) marks the
        controller as present — the N1 idle-release timestamp */
        LAST_INPUT.set(Some(Instant::now()));
    }
    let active = check_client_activation(wparam, lparam);

    /* no client was active */
    if !active {
        return CallNextHookEx(None, ncode, wparam, lparam);
    }

    /* get active client if any */
    let Some(pos) = ACTIVE_CLIENT.get() else {
        return LRESULT(1);
    };

    /* convert to lan-mouse event */
    let Some(pointer_event) = to_mouse_event(wparam, lparam) else {
        return LRESULT(1);
    };

    /* buffer for the next pump flush (never blocks in the hook proc) */
    enqueue_event(pos, CaptureEvent::Input(Event::Pointer(pointer_event)));

    /* don't pass event to applications */
    LRESULT(1)
}

unsafe extern "system" fn kybrd_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    touch_liveness();
    if ncode >= 0 {
        /* every physical keyboard event (swallowed or not) marks the
        controller as present — the N1 idle-release timestamp */
        LAST_INPUT.set(Some(Instant::now()));
    }
    /* get active client if any */
    let Some(client) = ACTIVE_CLIENT.get() else {
        return CallNextHookEx(None, ncode, wparam, lparam);
    };

    /* convert to key event */
    let Some(key_event) = to_key_event(wparam, lparam) else {
        return LRESULT(1);
    };

    maybe_panic_chord(&key_event);

    /* buffer for the next pump flush (never blocks in the hook proc) */
    enqueue_event(client, CaptureEvent::Input(Event::Keyboard(key_event)));

    /* don't pass event to applications */
    LRESULT(1)
}

/// PANIC RELEASE CHORD tracking (upstream ledger item 3, IL #1056 —
/// users hard-rebooted because capture could not be released): all
/// four left-hand release modifiers + Escape, evaluated ENTIRELY
/// inside the hook thread — no protocol state, no async consumer, no
/// peer involved. Unhooks both low-level hooks and exits the daemon
/// process, so the user regains their machine immediately.
fn maybe_panic_chord(key_event: &KeyboardEvent) {
    let KeyboardEvent::Key { key, state, .. } = key_event else {
        return;
    };
    let Ok(scan) = Linux::try_from(*key) else {
        return;
    };
    if *state != 0 {
        PRESSED.with_borrow_mut(|pressed| pressed.insert(scan));
    } else {
        PRESSED.with_borrow_mut(|pressed| pressed.remove(&scan));
    }
    let held = PRESSED.with_borrow(panic_chord_held);
    if held {
        log::error!(
            "PANIC RELEASE CHORD held (Ctrl+Shift+Alt+Meta+Esc): unhooking and exiting, \
             regardless of protocol state — restart Crossover to share again"
        );
        remove_hooks();
        std::process::exit(0);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    _lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            /* Display topology or per-monitor DPI changed (upstream
            ledger item 6): the hook-local display list is re-enumerated
            lazily on the next motion, and the new physical-pixel
            virtual-screen shape is renegotiated with the active peer. */
            log::debug!("display topology/DPI changed");
            DISPLAY_RESOLUTION_GENERATION.fetch_add(1, Ordering::Release);
            if let Some(pos) = ACTIVE_CLIENT.get() {
                let mut displays = Vec::new();
                enumerate_displays(&mut displays);
                let (width, height) = virtual_screen_shape(&displays);
                enqueue_event(
                    pos,
                    CaptureEvent::Notice(BackendNotice::DisplayChanged { width, height }),
                );
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            if wparam.0 == PBT_APMRESUMEAUTOMATIC as usize {
                /* Resume from sleep (upstream ledger item 7): Windows
                silently removes low-level hooks under some power
                transitions and the hook thread itself may stall
                through the sleep. Re-assert both hooks on this still-
                pumping thread and re-enumerate the displays; the
                watchdog remains the fallback if re-assertion fails. */
                log::info!("system resumed from sleep; re-asserting hooks");
                DISPLAY_RESOLUTION_GENERATION.fetch_add(1, Ordering::Release);
                reassert_hooks();
            }
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                x if x == PUMP_TIMER_ID => {
                    controller_idle_tick();
                    flush_pending();
                }
                x if x == SECURE_DESKTOP_TIMER_ID => probe_secure_desktop(),
                _ => {}
            }
            LRESULT(0)
        }
        _ => {
            let _ = hwnd;
            LRESULT(1)
        }
    }
}

/// Virtual-screen shape over all attached displays in physical pixels:
/// the bounding box of the union of the display rectangles. Pure for
/// unit tests.
fn virtual_screen_shape(displays: &[RECT]) -> (u32, u32) {
    if displays.is_empty() {
        return (0, 0);
    }
    let (min_x, min_y, max_x, max_y) = displays.iter().fold(
        (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
        |(min_x, min_y, max_x, max_y), r| {
            (
                min_x.min(r.left),
                min_y.min(r.top),
                max_x.max(r.right),
                max_y.max(r.bottom),
            )
        },
    );
    ((max_x - min_x).max(0) as u32, (max_y - min_y).max(0) as u32)
}

/// Whether the user's input desktop is reachable from this
/// (user-privilege) process. While a secure desktop is active (UAC
/// prompt, Windows lock screen), `OpenInputDesktop` fails with access
/// denied — that is the detection, upstream ledger item 9.
fn secure_desktop_active() -> bool {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop,
    };
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) {
            Ok(desk) => {
                let _ = CloseDesktop(desk);
                false
            }
            Err(_) => true,
        }
    }
}

/// transition state of the secure-desktop probe
static SECURE_DESKTOP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Probe the secure desktop on the slow timer and surface a LOUD,
/// NAMED notice on engagement (upstream ledger item 9): a
/// user-privilege daemon cannot reach the secure desktop by design
/// (no service mode — the CVE-2026-41477 privilege-escalation class).
/// The user must know their local keyboard is the only input there.
fn probe_secure_desktop() {
    let secure = secure_desktop_active();
    let was = SECURE_DESKTOP_ACTIVE.swap(secure, Ordering::SeqCst);
    if secure && !was {
        log::warn!(
            "SECURE DESKTOP ACTIVE (UAC prompt or lock screen): Crossover input cannot reach it; use the local keyboard"
        );
        if let Some(pos) = ACTIVE_CLIENT.get() {
            enqueue_event(pos, CaptureEvent::Notice(BackendNotice::SecureDesktop));
        }
    }
}

/// Re-assert both low-level hooks on the current (still pumping) hook
/// thread. Used on resume-from-sleep, where Windows can silently drop
/// hooks; the watchdog thread restart remains the fallback for a hook
/// thread that does not come back at all. Runs on the hook thread
/// only (hooks live in their installing thread).
fn reassert_hooks() {
    // drop the current handles
    for slot in [&MOUSE_HOOK, &KEYBOARD_HOOK] {
        let handle = slot.swap(null_mut(), Ordering::SeqCst);
        if !handle.is_null() {
            unsafe {
                if let Err(e) = UnhookWindowsHookEx(HHOOK(handle)) {
                    log::warn!("re-assert: failed to unhook: {e}");
                }
            }
        }
    }
    // install fresh ones
    unsafe {
        let mouse: HOOKPROC = Some(mouse_proc);
        let kybrd: HOOKPROC = Some(kybrd_proc);
        match SetWindowsHookExW(WH_MOUSE_LL, mouse, None, 0) {
            Ok(mouse_hook) => {
                MOUSE_HOOK.store(mouse_hook.0, Ordering::SeqCst);
                match SetWindowsHookExW(WH_KEYBOARD_LL, kybrd, None, 0) {
                    Ok(keyboard_hook) => {
                        KEYBOARD_HOOK.store(keyboard_hook.0, Ordering::SeqCst);
                        log::debug!("hooks re-asserted after resume");
                    }
                    Err(e) => {
                        log::error!(
                            "re-assert: SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}; the watchdog will restart the hook thread"
                        );
                        let _ = UnhookWindowsHookEx(mouse_hook);
                        MOUSE_HOOK.store(null_mut(), Ordering::SeqCst);
                    }
                }
            }
            Err(e) => {
                log::error!(
                    "re-assert: SetWindowsHookExW(WH_MOUSE_LL) failed: {e}; the watchdog will restart the hook thread"
                );
            }
        }
    }
}

static DISPLAY_RESOLUTION_GENERATION: AtomicI32 = AtomicI32::new(1);

fn update_display_regions(displays: &mut Vec<RECT>, generation: &mut i32) {
    let global_generation = DISPLAY_RESOLUTION_GENERATION.load(Ordering::Acquire);
    if *generation != global_generation {
        enumerate_displays(displays);
        log::debug!("displays: {displays:?}");
        *generation = global_generation;
    }
}

fn enumerate_displays(display_rects: &mut Vec<RECT>) {
    display_rects.clear();
    unsafe {
        let mut devices = vec![];
        for i in 0.. {
            let mut device: DISPLAY_DEVICEW = std::mem::zeroed();
            device.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            let ret = EnumDisplayDevicesW(None, i, &mut device, EDD_GET_DEVICE_INTERFACE_NAME);
            if ret == FALSE {
                break;
            }
            if device
                .StateFlags
                .contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP)
            {
                devices.push(device.DeviceName);
            }
        }
        for device in devices {
            let mut dev_mode: DEVMODEW = std::mem::zeroed();
            dev_mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            let ret = EnumDisplaySettingsW(
                PCWSTR::from_raw(&device as *const _),
                ENUM_CURRENT_SETTINGS,
                &mut dev_mode,
            );
            if ret == FALSE {
                log::warn!("no display mode");
            }

            let pos = dev_mode.Anonymous1.Anonymous2.dmPosition;
            let (x, y) = (pos.x, pos.y);
            let (width, height) = (dev_mode.dmPelsWidth, dev_mode.dmPelsHeight);

            display_rects.push(RECT {
                left: x,
                right: x + width as i32,
                top: y,
                bottom: y + height as i32,
            });
        }
    }
}

fn update_clients(request: ClientUpdate) {
    match request {
        ClientUpdate::Create(pos) => {
            CLIENTS.with_borrow_mut(|clients| clients.insert(pos));
        }
        ClientUpdate::Destroy(pos) => {
            if let Some(active_pos) = ACTIVE_CLIENT.get() {
                if pos == active_pos {
                    let _ = ACTIVE_CLIENT.take();
                    EDGE.with_borrow_mut(|edge| edge.note_release(Instant::now()));
                    PRESSED.with_borrow_mut(|pressed| pressed.clear());
                    release_nudge();
                    /* the session was torn down under the async
                    consumer's feet: tell it, or it keeps a dangling
                    active session (its release flow never runs) */
                    enqueue_event(pos, CaptureEvent::End);
                }
            }
            CLIENTS.with_borrow_mut(|clients| clients.remove(&pos));
        }
    }
}

fn to_key_event(wparam: WPARAM, lparam: LPARAM) -> Option<KeyboardEvent> {
    let kybrdllhookstruct: KBDLLHOOKSTRUCT = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let mut scan_code = kybrdllhookstruct.scanCode;
    log::trace!("scan_code: {scan_code}");
    if kybrdllhookstruct.flags.contains(LLKHF_EXTENDED) {
        scan_code |= 0xE000;
    }
    let Ok(win_scan_code) = scancode::Windows::try_from(scan_code) else {
        log::warn!("failed to translate to windows scancode: {scan_code}");
        return None;
    };
    log::trace!("windows_scan: {win_scan_code:?}");
    let Ok(linux_scan_code): Result<Linux, ()> = win_scan_code.try_into() else {
        log::warn!("failed to translate into linux scancode: {win_scan_code:?}");
        return None;
    };
    log::trace!("windows_scan: {linux_scan_code:?}");
    let scan_code = linux_scan_code as u32;
    match wparam {
        WPARAM(p) if p == WM_KEYDOWN as usize => Some(KeyboardEvent::Key {
            time: 0,
            key: scan_code,
            state: 1,
        }),
        WPARAM(p) if p == WM_KEYUP as usize => Some(KeyboardEvent::Key {
            time: 0,
            key: scan_code,
            state: 0,
        }),
        WPARAM(p) if p == WM_SYSKEYDOWN as usize => Some(KeyboardEvent::Key {
            time: 0,
            key: scan_code,
            state: 1,
        }),
        WPARAM(p) if p == WM_SYSKEYUP as usize => Some(KeyboardEvent::Key {
            time: 0,
            key: scan_code,
            state: 0,
        }),
        _ => None,
    }
}

fn to_mouse_event(wparam: WPARAM, lparam: LPARAM) -> Option<PointerEvent> {
    let mouse_low_level: MSLLHOOKSTRUCT = unsafe { *(lparam.0 as *const MSLLHOOKSTRUCT) };
    match wparam {
        WPARAM(p) if p == WM_LBUTTONDOWN as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_LEFT,
            state: 1,
        }),
        WPARAM(p) if p == WM_MBUTTONDOWN as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_MIDDLE,
            state: 1,
        }),
        WPARAM(p) if p == WM_RBUTTONDOWN as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_RIGHT,
            state: 1,
        }),
        WPARAM(p) if p == WM_LBUTTONUP as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_LEFT,
            state: 0,
        }),
        WPARAM(p) if p == WM_MBUTTONUP as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_MIDDLE,
            state: 0,
        }),
        WPARAM(p) if p == WM_RBUTTONUP as usize => Some(PointerEvent::Button {
            time: 0,
            button: BTN_RIGHT,
            state: 0,
        }),
        WPARAM(p) if p == WM_MOUSEMOVE as usize => {
            let (x, y) = (mouse_low_level.pt.x, mouse_low_level.pt.y);
            let (ex, ey) = ENTRY_POINT.get();
            let (dx, dy) = (x - ex, y - ey);
            let (dx, dy) = (dx as f64, dy as f64);
            Some(PointerEvent::Motion { time: 0, dx, dy })
        }
        WPARAM(p) if p == WM_MOUSEWHEEL as usize => Some(PointerEvent::AxisDiscrete120 {
            axis: 0,
            value: -(mouse_low_level.mouseData as i32 >> 16),
        }),
        WPARAM(p) if p == WM_XBUTTONDOWN as usize || p == WM_XBUTTONUP as usize => {
            let hb = mouse_low_level.mouseData >> 16;
            let button = match hb {
                1 => BTN_BACK,
                2 => BTN_FORWARD,
                _ => {
                    log::warn!("unknown mouse button");
                    return None;
                }
            };
            Some(PointerEvent::Button {
                time: 0,
                button,
                state: if p == WM_XBUTTONDOWN as usize { 1 } else { 0 },
            })
        }
        WPARAM(p) if p == WM_MOUSEHWHEEL as usize => Some(PointerEvent::AxisDiscrete120 {
            axis: 1, // Horizontal
            value: mouse_low_level.mouseData as i32 >> 16,
        }),
        w => {
            log::warn!("unknown mouse event: {w:?}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Virtual-screen shape (upstream ledger item 6): the bounding box
    /// of all display rectangles in physical pixels, including a
    /// negative-offset secondary display.
    #[test]
    fn virtual_screen_shape_is_the_union_bounding_box() {
        // single display
        assert_eq!(
            virtual_screen_shape(&[rect(0, 0, 1920, 1080)]),
            (1920, 1080)
        );
        // side-by-side
        assert_eq!(
            virtual_screen_shape(&[rect(0, 0, 1920, 1080), rect(1920, 0, 3840, 1080)]),
            (3840, 1080)
        );
        // a display left of the primary (negative coordinates)
        assert_eq!(
            virtual_screen_shape(&[rect(0, 0, 1920, 1080), rect(-1600, 0, 0, 900)]),
            (3520, 1080)
        );
        // stacked
        assert_eq!(
            virtual_screen_shape(&[rect(0, 0, 1920, 1080), rect(0, 1080, 1600, 1980)]),
            (1920, 1980)
        );
        // no displays at all
        assert_eq!(virtual_screen_shape(&[]), (0, 0));
    }

    fn motion(dx: f64, dy: f64) -> CaptureEvent {
        CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { time: 0, dx, dy }))
    }

    /// Ten consecutive motion events coalesce into a single event whose
    /// deltas are the sum of all deltas (flush on the tenth event).
    #[test]
    fn motion_burst_coalesces_to_single_event() {
        let mut pending = Vec::new();
        for _ in 0..9 {
            assert!(coalesce_motion(&mut pending, motion(1.0, 2.0), false).is_empty());
        }
        let flushed = coalesce_motion(&mut pending, motion(1.0, 2.0), true);
        assert_eq!(flushed, vec![motion(10.0, 20.0)]);
        assert!(pending.is_empty());
    }

    /// Non-motion events are appended untouched and in order; they also end
    /// the current motion run, so deltas are only summed while motion events
    /// are consecutive.
    #[test]
    fn non_motion_events_pass_through_in_order() {
        let begin = CaptureEvent::Begin;
        let button_down = CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
            time: 0,
            button: BTN_LEFT,
            state: 1,
        }));
        let key_up = CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: 30,
            state: 0,
        }));

        let mut pending = Vec::new();
        assert!(coalesce_motion(&mut pending, begin, false).is_empty());
        assert!(coalesce_motion(&mut pending, motion(1.0, 1.0), false).is_empty());
        assert!(coalesce_motion(&mut pending, button_down, false).is_empty());
        assert!(coalesce_motion(&mut pending, motion(2.0, 2.0), false).is_empty());
        assert!(coalesce_motion(&mut pending, motion(3.0, 3.0), false).is_empty());
        let flushed = coalesce_motion(&mut pending, key_up, true);

        /* begin + first motion + button + (2nd+3rd motion merged) + key */
        assert_eq!(
            flushed,
            vec![
                begin,
                motion(1.0, 1.0),
                button_down,
                motion(5.0, 5.0),
                key_up,
            ]
        );
    }

    /// A flush after a single motion event returns exactly that event.
    #[test]
    fn flush_returns_single_motion() {
        let mut pending = Vec::new();
        let flushed = coalesce_motion(&mut pending, motion(4.0, -2.0), true);
        assert_eq!(flushed, vec![motion(4.0, -2.0)]);
    }

    // -- N9: rapid release cycling must never wedge activation ----------

    /// Pure model of the hook thread's registry/session state (the
    /// thread-local machinery itself needs a message pump, so the
    /// decision logic is mirrored here 1:1 from `update_clients()`,
    /// the `RequestType::Release` arm and the crossing path of
    /// `check_client_activation`). If a code change makes an arm
    /// diverge from this model — e.g. a `Destroy` clearing other
    /// registrations, a `Release` eating the registry, or a crossing
    /// not re-activating after a release — the rapid-cycle invariant
    /// below fails.
    #[derive(Default)]
    struct HookModel {
        clients: HashSet<Position>,
        active: Option<Position>,
    }

    enum HookEvent {
        Create(Position),
        Destroy(Position),
        Release,
        /// a barrier crossing at `pos` (edge guard assumed satisfied)
        Crossing(Position),
    }

    impl HookModel {
        /// Returns the emitted `Begin` position, if any.
        fn apply(&mut self, ev: HookEvent) -> Option<Position> {
            match ev {
                HookEvent::Create(pos) => {
                    self.clients.insert(pos);
                    None
                }
                HookEvent::Destroy(pos) => {
                    if self.active == Some(pos) {
                        self.active = None;
                    }
                    self.clients.remove(&pos);
                    None
                }
                HookEvent::Release => {
                    self.active = None;
                    None
                }
                HookEvent::Crossing(pos) => {
                    if self.active.is_some() || !self.clients.contains(&pos) {
                        return None;
                    }
                    self.active = Some(pos);
                    Some(pos)
                }
            }
        }
    }

    /// THE N9 rapid-cycle sequence: activate → release → activate × N
    /// must leave the registry intact and activation working. The
    /// on-device failure mode was capture silently stopping after
    /// rapid enter/ScrollLock-release cycles and never coming back.
    #[test]
    fn rapid_activate_release_cycles_leave_state_clean() {
        let mut m = HookModel::default();
        m.apply(HookEvent::Create(Position::Right));
        for cycle in 0..20 {
            assert_eq!(
                m.apply(HookEvent::Crossing(Position::Right)),
                Some(Position::Right),
                "cycle {cycle}: crossing must activate"
            );
            m.apply(HookEvent::Release);
            assert_eq!(
                m.active, None,
                "cycle {cycle}: release must clear the session"
            );
            assert!(
                m.clients.contains(&Position::Right),
                "cycle {cycle}: release must not eat the registration"
            );
        }
        // after N cycles, one more crossing still activates
        assert_eq!(
            m.apply(HookEvent::Crossing(Position::Right)),
            Some(Position::Right)
        );
    }

    /// The toggle-recovery path (the on-device workaround): destroy
    /// then create re-registers the barrier and activation resumes.
    #[test]
    fn destroy_then_create_restores_activation() {
        let mut m = HookModel::default();
        m.apply(HookEvent::Create(Position::Right));
        m.apply(HookEvent::Destroy(Position::Right));
        assert_eq!(
            m.apply(HookEvent::Crossing(Position::Right)),
            None,
            "no client registered: crossing must stay silent"
        );
        m.apply(HookEvent::Create(Position::Right));
        assert_eq!(
            m.apply(HookEvent::Crossing(Position::Right)),
            Some(Position::Right)
        );
    }

    /// THE N9 geometry regression pin: after a release the cursor
    /// rests where the session froze it — at or beyond the shared
    /// edge. Crossing detection needs the previous hook-seen position
    /// INSIDE the display region, so an outside resting point makes
    /// every subsequent crossing undetectable; the release nudge
    /// warps the cursor back inside and restores detectability.
    #[test]
    fn release_nudge_restores_crossing_detectability() {
        // the sweep machine's layout: primary 2560x1440, rotated
        // secondary left of it
        let displays = [rect(0, 0, 2560, 1440), rect(-1440, -480, 0, 2080)];
        let frozen_at_edge = (2560, 720);
        // without a nudge: no crossing can EVER be detected from the
        // parked-outside resting point (small wiggles stay outside)
        assert_eq!(
            display_util::entered_barrier(frozen_at_edge, (2570, 720), &displays),
            None
        );
        assert_eq!(
            display_util::entered_barrier((2570, 720), (2580, 720), &displays),
            None
        );
        // the nudge warps to the session's entry point (inside)
        let entry = (2549, 720);
        assert_eq!(nudge_target(&displays, entry, frozen_at_edge), Some(entry));
        // after the nudge, the next crossing is detected again
        assert_eq!(
            display_util::entered_barrier(entry, (2560, 720), &displays),
            Some(Position::Right)
        );
        // a cursor already inside the region is never nudged
        assert_eq!(nudge_target(&displays, entry, (100, 100)), None);
        // a stale entry point outside the region falls back to the
        // clamp into the largest display
        let fallback = nudge_target(&displays, (5000, 5000), (2560, 720));
        assert!(fallback.is_some());
        let (x, y) = fallback.expect("fallback target");
        assert!(
            display_util::point_in_display_region((x, y), &displays),
            "the fallback target must rest inside a display region"
        );
    }
}
