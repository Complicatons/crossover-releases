use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
    edge::EdgeGuard,
};
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_proto::ProtoEvent;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::{
    sync::mpsc as async_mpsc,
    task::{JoinHandle, spawn_local},
};
use tokio_util::sync::CancellationToken;

use crate::connect::LanMouseConnection;

/// capacity of the bounded file-chunk channel into the capture task.
/// Bounded on purpose: the transfer task blocks on
/// [`async_mpsc::Sender::send`] when full, so the sender can never
/// outrun the wire and queue gigabytes of chunk events in RAM — and
/// each queued send is awaited, giving input frames a yield point to
/// interleave (the input-starvation review pin).
const FILE_CHUNK_CHANNEL_CAP: usize = 8;

pub(crate) struct Capture {
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    /// bounded channel for file-transfer chunk sends (backpressure;
    /// see [`FILE_CHUNK_CHANNEL_CAP`])
    chunk_tx: async_mpsc::Sender<(ProtoEvent, CaptureHandle)>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
}

// `large_enum_variant`: the forwarded clipboard frame event embeds a
// fixed-size `ProtoEvent` (see the note on `ProtoEvent`).
#[allow(clippy::large_enum_variant)]
pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle),
    /// capture disabled
    CaptureDisabled,
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is only triggered when the capture was
    /// explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// The previously active client was left, i.e. capture
    /// was released for the given handle. Mirrors
    /// [`ICaptureEvent::ClientEntered`] for the leave side
    /// and fires on every release path (release-bind chord,
    /// remote `Leave`, explicit `Release` request, send
    /// failure, or destroy of the active capture).
    ClientLeft(u64),
    /// transfer sync frames (clipboard grab/chunk/done, file
    /// offer/chunk/done/resume) received from a client over the
    /// outgoing connection; forwarded to the service, which
    /// reassembles and applies them. Forwarded independently of the
    /// currently active client — a transfer has nothing to do with
    /// which device currently owns the mouse.
    PeerTransfer(CaptureHandle, ProtoEvent),
    /// a backend condition that is not an input event and not a
    /// release (upstream ledger items 6 and 9): secure-desktop
    /// blindness and display-topology changes, for the service to
    /// render / renegotiate.
    PeerNotice(CaptureHandle, input_capture::BackendNotice),
}

/// Whether an inbound frame must be forwarded to the service regardless
/// of the capture state: transfer sync (clipboard grab/chunk/done, file
/// offer/chunk/done/resume), remote-lock control events and screen-shape
/// sync. These frames have no business being gated on capture sessions
/// (the outbound side already is not): a lock request must reach the
/// service even while capture is being torn down (the user is walking
/// away), and a screen-shape announcement is a link property, not a
/// session property.
fn is_forwarded_frame(event: &ProtoEvent) -> bool {
    matches!(
        event,
        ProtoEvent::ClipboardGrab { .. }
            | ProtoEvent::ClipboardChunk { .. }
            | ProtoEvent::ClipboardDone { .. }
            | ProtoEvent::FileOffer { .. }
            | ProtoEvent::FileChunk { .. }
            | ProtoEvent::FileDone { .. }
            | ProtoEvent::FileResume { .. }
            | ProtoEvent::LockPeer
            | ProtoEvent::ScreenSize { .. }
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

// `large_enum_variant`: the queued clipboard frame embeds a
// fixed-size `ProtoEvent` (see the note on `ProtoEvent`).
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub(crate) enum CaptureRequest {
    /// capture must release the mouse
    Release,
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// release everything cleanly and tear the backend down (the
    /// "Reload session" action); the following Reenable rebuilds it
    /// fresh
    Reload,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    /// send an arbitrary proto event to a client over the outgoing
    /// connection (clipboard sync path)
    Send(ProtoEvent, CaptureHandle),
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let (chunk_tx, chunk_rx) = async_mpsc::channel(FILE_CHUNK_CHANNEL_CAP);
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            chunk_rx,
            request_rx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            edge: EdgeGuard::default(),
            state: Default::default(),
        };
        let task = spawn_local(capture_task.run());
        Self {
            cancellation_token,
            request_tx,
            chunk_tx,
            task,
            event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        if let Err(e) = self.request_tx.send(CaptureRequest::Reenable) {
            log::warn!("capture request channel closed: {e}");
        }
    }

    /// "Reload session": cleanly release everything and tear the
    /// capture backend down; a queued [`CaptureRequest::Reenable`]
    /// rebuilds it fresh (fresh hook thread / barrier registration).
    pub(crate) fn reload(&self) {
        if let Err(e) = self.request_tx.send(CaptureRequest::Reload) {
            log::warn!("capture request channel closed: {e}");
        }
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: lan_mouse_ipc::Position,
        capture_type: CaptureType,
    ) {
        let pos = to_capture_pos(pos);
        if let Err(e) = self
            .request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
        {
            log::warn!("capture request channel closed: {e}");
        }
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        if let Err(e) = self.request_tx.send(CaptureRequest::Destroy(handle)) {
            log::warn!("capture request channel closed: {e}");
        }
    }

    pub(crate) fn release(&self) {
        if let Err(e) = self.request_tx.send(CaptureRequest::Release) {
            log::warn!("capture request channel closed: {e}");
        }
    }

    /// A clonable handle to the request channel, so background tasks
    /// (e.g. clipboard transfers) can queue sends without holding the
    /// whole [`Capture`]. Queued events are sent by the capture task
    /// (`CaptureRequest::Send`), interleaved with input traffic.
    pub(crate) fn sender(&self) -> Sender<CaptureRequest> {
        self.request_tx.clone()
    }

    /// A clonable handle to the bounded file-chunk channel, so file
    /// transfer tasks can stream chunks with backpressure: when the
    /// channel is full the sender blocks, so a fast disk can never
    /// queue an unbounded number of chunk events behind a slow link.
    pub(crate) fn chunk_sender(&self) -> async_mpsc::Sender<(ProtoEvent, CaptureHandle)> {
        self.chunk_tx.clone()
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        match self.event_rx.recv().await {
            Some(event) => event,
            None => {
                // the capture task is gone (torn down); park instead of
                // panicking — shutdown is the single exit path
                log::error!("capture event channel closed, parking");
                std::future::pending::<ICaptureEvent>().await
            }
        }
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }
}

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    active_client: Option<CaptureHandle>,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    conn: LanMouseConnection,
    event_tx: Sender<ICaptureEvent>,
    chunk_rx: async_mpsc::Receiver<(ProtoEvent, CaptureHandle)>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    /// edge-bounce hysteresis for the leave half of enter/leave storms
    /// (upstream ledger item 2)
    edge: EdgeGuard,
    state: State,
}

/// What to do with a captured event before it is forwarded to the peer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChordDecision {
    /// release the capture (release-bind chord held)
    Release,
    /// lock the remote peer (Ctrl+Shift+L with nothing else held)
    LockPeer,
    /// forward the event to the peer as usual
    Forward,
}

/// Pure chord + release-bind decision for a captured event, evaluated
/// BEFORE the release-bind verdict so the chord can never misfire into
/// a release (review pin a): the release bind is a modifier chord, so
/// Ctrl+Shift+L would otherwise satisfy a Ctrl+Shift-shaped bind and
/// release instead of locking.
///
/// Decision order:
/// 1. **LockPeer** — the event is the L key-down and exactly the
///    Ctrl+Shift+L keys are held (no other key), and there is an
///    active peer to lock. The L keystroke is consumed, never
///    forwarded (the peer is about to lock and must not receive it).
/// 2. **Release** — the ordinary release-bind verdict, unchanged from
///    the pre-chord behavior for every non-chord case: capture
///    releases when every configured release key is held (a pure
///    two-modifier hold still releases exactly as today).
/// 3. **Forward** — anything else flows to the peer as usual.
///
/// `event` is `None` for non-key events (mouse motion, Begin, …) and
/// for keyboard scancodes that fail to decode — neither can be the
/// chord's `L`, so only the release verdict applies to them.
fn chord_decision(
    pressed: &HashSet<scancode::Linux>,
    event: Option<(scancode::Linux, u8)>,
    release_bind: &[scancode::Linux],
    active: bool,
) -> ChordDecision {
    if active && event == Some((scancode::Linux::KeyL, 1)) && is_lock_chord_held(pressed) {
        return ChordDecision::LockPeer;
    }
    if release_bind.iter().all(|k| pressed.contains(k)) {
        return ChordDecision::Release;
    }
    ChordDecision::Forward
}

/// Exactly the chord's three keys are held — the two left-hand chord
/// modifiers plus `L` — and nothing else.
fn is_lock_chord_held(pressed: &HashSet<scancode::Linux>) -> bool {
    pressed.len() == 3
        && pressed.contains(&scancode::Linux::KeyLeftCtrl)
        && pressed.contains(&scancode::Linux::KeyLeftShift)
        && pressed.contains(&scancode::Linux::KeyL)
}

/// how often the capture task re-asserts its backend barrier
/// registrations (N9 self-heal; backends opt in via
/// `self_healing_create`)
const BARRIER_REASSERT_INTERVAL: Duration = Duration::from_secs(5);

impl CaptureTask {
    fn add_capture(&mut self, handle: CaptureHandle, pos: Position, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    fn get_pos(&self, handle: CaptureHandle) -> Option<Position> {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .map(|&(_, p, _)| p)
    }

    fn get_type(&self, handle: CaptureHandle) -> Option<CaptureType> {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .map(|&(_, _, t)| t)
    }

    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_capture().await {
                log::warn!("input capture exited: {e}");
            }
            loop {
                tokio::select! {
                    r = self.request_rx.recv() => match r {
                        Some(CaptureRequest::Reenable) => break,
                        Some(CaptureRequest::Reload) => { /* backend already down; the queued Reenable rebuilds it */ }
                        Some(CaptureRequest::Create(h, p, t)) => self.add_capture(h, p, t),
                        Some(CaptureRequest::Destroy(h)) => self.remove_capture(h),
                        Some(CaptureRequest::Release) => { /* nothing to do */ }
                        Some(CaptureRequest::SetReleaseBind(bind)) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                        Some(CaptureRequest::Send(event, handle)) => {
                            if let Err(e) = self.conn.send(event, handle).await {
                                log::debug!("failed to send {event} to client {handle}: {e}");
                            }
                        }
                        // the service dropped us; park instead of
                        // panicking — cancellation is the single exit path
                        None => {
                            log::error!("capture request channel closed, parking");
                            std::future::pending::<()>().await
                        }
                    },
                    chunk = self.chunk_rx.recv() => match chunk {
                        // file-transfer chunks share the connection with
                        // input frames: each send is awaited in turn, so
                        // input always interleaves between chunks
                        Some((event, handle)) => {
                            if let Err(e) = self.conn.send(event, handle).await {
                                log::debug!("failed to send {event} to client {handle}: {e}");
                            }
                        }
                        // every sender gone: the service is being torn
                        // down; park instead of spinning on None
                        None => {
                            log::error!("file chunk channel closed, parking");
                            std::future::pending::<()>().await
                        }
                    },
                    (handle, event) = self.conn.recv() => {
                        // Transfer sync is decoupled from capture
                        // sessions: clipboard and file frames are
                        // forwarded (and applied) immediately even while
                        // capture is down. Non-transfer frames are
                        // dropped: with no active session no Enter can
                        // be outstanding, so an Ack has nothing to
                        // complete, a Leave describes a release that
                        // already happened, and input replayed from the
                        // teardown window would be stale.
                        if is_forwarded_frame(&event) {
                            self.forward_transfer(handle, event);
                        } else {
                            log::trace!(
                                "dropping {event} from client {handle} while capture is down"
                            );
                        }
                    }
                    _ = self.cancellation_token.cancelled() => return,
                }
            }
        }
    }

    /// Forward an inbound transfer frame (clipboard or file) to the
    /// service.
    fn forward_transfer(&mut self, handle: CaptureHandle, event: ProtoEvent) {
        if let Err(e) = self
            .event_tx
            .send(ICaptureEvent::PeerTransfer(handle, event))
        {
            log::warn!("capture event channel closed: {e}");
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = tokio::select! {
            r = InputCapture::new(self.backend) => r?,
            _ = self.cancellation_token.cancelled() => return Ok(()),
        };

        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }

        let r = self.do_capture_session(&mut capture).await;

        // A session can end without the release flow having run: the
        // backend errored, its event stream ended (e.g. the X11 thread
        // tore down), or the consumer disabled capture while a client
        // was held. Without this flush the peer would keep every key
        // still held down until its own watchdog fires (upstream ledger
        // item 1: synthesize key-ups on ANY session teardown, not just
        // the clean release paths).
        let pressed = capture.take_pressed_keys();
        if let Some(handle) = self.active_client.take() {
            self.release_active(handle, pressed).await;
        }

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let captures = self.captures.clone();
        for (handle, pos, _type) in captures {
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        loop {
            tokio::select! {
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
                (handle, event) = self.conn.recv() => {
                    // Transfer sync must reach the service no
                    // matter which client is currently active on the
                    // capture side (or whether any is at all), so the
                    // frames are forwarded before the active-client
                    // filter.
                    if is_forwarded_frame(&event) {
                        self.forward_transfer(handle, event);
                    } else {
                        if let Some(active) = self.active_client {
                            if handle != active {
                                // we only care about events coming from the client we are currently connected to
                                // only `Ack` and `Leave` are relevant
                                continue
                            }
                        }

                        match event {
                            // connection acknowlegded => set state to Sending
                            ProtoEvent::Ack(_) => {
                                log::info!("client {handle} acknowledged the connection!");
                                self.state = State::Sending;
                            }
                            // client disconnected
                            ProtoEvent::Leave(_) => {
                                // Edge hysteresis (upstream ledger
                                // item 2): a Leave within 250 ms of
                                // the entry is below human-possible
                                // intervals — the leave half of an
                                // enter/leave storm. DEFER it (never
                                // drop it): a genuine release loses at
                                // most the min-hold window, a storm
                                // collapses instead of ping-ponging.
                                if let Some(delay) = self.edge.leave_delay(Instant::now()) {
                                    log::debug!(
                                        "deferring leave by {delay:?} (within the leave min-hold window)"
                                    );
                                    tokio::time::sleep(delay).await;
                                }
                                log::info!("releasing capture: left remote client device region");
                                self.release_capture(capture).await?;
                            },
                            _ => {}
                        }
                    }
                },
                e = self.request_rx.recv() => match e {
                    Some(CaptureRequest::Reenable) => { /* already active */ },
                    Some(CaptureRequest::Release) => self.release_capture(capture).await?,
                    Some(CaptureRequest::Reload) => {
                        // "Reload session": run the full safe-release
                        // flow (ungrab + key flush + Leave + leave
                        // hook) and END this capture session, so
                        // `do_capture` tears the backend down; the
                        // `Reenable` that follows (queued after this
                        // request on the same ordered channel) rebuilds
                        // it fresh with re-registered barriers.
                        log::info!("reload session: releasing capture and rebuilding the backend");
                        self.release_capture(capture).await?;
                        return Ok(());
                    }
                    Some(CaptureRequest::Send(event, handle)) => {
                        if let Err(e) = self.conn.send(event, handle).await {
                            log::debug!("failed to send {event} to client {handle}: {e}");
                        }
                    }
                    Some(CaptureRequest::Create(h, p, t)) => {
                        self.add_capture(h, p, t);
                        capture.create(h, p).await?;
                    }
                    Some(CaptureRequest::Destroy(h)) => {
                        // If the capture we're tearing down is the
                        // currently-active one, treat this as a
                        // release for hook purposes. The release_capture
                        // path also clears active_client and flushes
                        // pressed-key state to the peer; without this,
                        // `cli deactivate` (or a hostname change
                        // re-creating the client) would skip leave_hook.
                        if self.active_client == Some(h) {
                            self.release_capture(capture).await?;
                        }
                        self.remove_capture(h);
                        capture.destroy(h).await?;
                    }
                    Some(CaptureRequest::SetReleaseBind(bind)) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                    // the service dropped us; end this session, the
                    // run loop parks on the closed request channel
                    None => return Ok(()),
                },
                chunk = self.chunk_rx.recv() => match chunk {
                    // file-transfer chunks share the connection with
                    // input frames: each send is awaited in turn, so
                    // input always interleaves between chunks
                    Some((event, handle)) => {
                        if let Err(e) = self.conn.send(event, handle).await {
                            log::debug!("failed to send {event} to client {handle}: {e}");
                        }
                    }
                    // every sender gone: the service is being torn
                    // down; end this session, the run loop parks
                    None => return Ok(()),
                },
                _ = self.cancellation_token.cancelled() => break,
                _ = tokio::time::sleep(BARRIER_REASSERT_INTERVAL) => {
                    // N9 self-heal: periodically re-assert the backend
                    // barrier registrations (idempotent on the backends
                    // that opt in). A backend that lost its hook-side
                    // registration while the async side still reports
                    // everything active is repaired here, so capture
                    // never needs a deactivate/activate round-trip or a
                    // daemon restart to come back.
                    if let Err(e) = capture.reassert_barriers().await {
                        log::warn!("barrier re-assert failed: {e}");
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, event) = event;
        log::trace!("({handle}): {event:?}");

        // The backend released capture on its own (grab lost to another
        // client — e.g. the lock screen — or a fatal backend condition).
        // Run the full release flow so the peer is notified (Leave +
        // key flush + leave hook); capture re-arms on the next edge
        // cross.
        if event == CaptureEvent::End {
            return self.release_capture(capture).await;
        }

        // Backend notices (upstream ledger items 6 and 9): not input,
        // not a release — surfaced to the service, which renders them
        // (secure-desktop blindness) and renegotiates the screen shape
        // with the peer (display topology change).
        if let CaptureEvent::Notice(notice) = event {
            if let Err(e) = self
                .event_tx
                .send(ICaptureEvent::PeerNotice(handle, notice))
            {
                log::warn!("capture event channel closed: {e}");
            }
            return Ok(());
        }

        // Chord decision (BEFORE the release-bind verdict): the
        // Ctrl+Shift+L chord with nothing else held locks the remote
        // peer instead of forwarding the keystroke; every other case
        // gets the unchanged release-bind verdict. Keyboard scancodes
        // that fail to decode are treated like non-key events (they
        // can neither be the chord's L nor form a chord).
        let key_event = match &event {
            CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) => {
                scancode::Linux::try_from(*key)
                    .ok()
                    .map(|key| (key, *state))
            }
            _ => None,
        };
        let decision = {
            let release_bind = self.release_bind.borrow();
            chord_decision(
                capture.pressed_keys(),
                key_event,
                &release_bind,
                self.active_client.is_some(),
            )
        };
        match decision {
            ChordDecision::LockPeer => {
                // LockPeer requires an active client by construction
                let Some(handle) = self.active_client else {
                    return Ok(());
                };
                log::info!("lock chord: requesting remote lock on client {handle}");
                match self.conn.send(ProtoEvent::LockPeer, handle).await {
                    Ok(()) => {
                        // Release the local capture after the lock
                        // request was accepted for delivery: the peer
                        // is about to lock and the controller must not
                        // stay captured behind the user's back (the
                        // default release bind would only release once
                        // all four modifiers came up through the
                        // passthrough tap, leaving the session hanging).
                        // The flush inside release_capture also sends
                        // the chord's own key-ups, so the peer locks
                        // with a clean modifier state.
                        return self.release_capture(capture).await;
                    }
                    Err(e) => {
                        log::warn!("failed to send LockPeer to client {handle}: {e}");
                    }
                }
                return Ok(());
            }
            ChordDecision::Release => {
                log::info!("releasing capture: release-bind pressed");
                return self.release_capture(capture).await;
            }
            ChordDecision::Forward => {}
        }

        // The backend may still report events for a handle we already
        // destroyed (create/destroy race); ignore them instead of panicking.
        let Some(pos) = self.get_pos(handle) else {
            log::warn!("capture event for unknown handle {handle}, ignoring");
            return Ok(());
        };

        if event == CaptureEvent::Begin {
            if let Err(e) = self.event_tx.send(ICaptureEvent::CaptureBegin(handle)) {
                log::warn!("capture event channel closed: {e}");
            }
        }

        // enter only capture (for incoming connections)
        if self.get_type(handle) == Some(CaptureType::EnterOnly) {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self
                .get_pos(handle)
                .is_some_and(|p| self.is_default_capture_at(p))
            {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        // activated a new client
        if event == CaptureEvent::Begin && Some(handle) != self.active_client {
            self.state = State::WaitingForAck;
            self.active_client.replace(handle);
            self.edge.note_activation(Instant::now());
            if let Err(e) = self.event_tx.send(ICaptureEvent::ClientEntered(handle)) {
                log::warn!("capture event channel closed: {e}");
            }
        }

        let opposite_pos = to_proto_pos(pos.opposite());

        let event = match event {
            CaptureEvent::Begin => ProtoEvent::Enter(opposite_pos),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => ProtoEvent::Enter(opposite_pos),
                State::Sending => ProtoEvent::Input(e),
            },
            // handled above; a stray End after release is a no-op
            CaptureEvent::End => return Ok(()),
            // handled above; notices are never forwarded to the peer
            CaptureEvent::Notice(_) => return Ok(()),
        };

        if let Err(e) = self.conn.send(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
            // Funnel through release_capture so the leave_hook
            // fires and active_client is cleared (without this the
            // active_client field would stay stale until the next
            // Begin from a different handle).
            self.release_capture(capture).await?;
        }
        Ok(())
    }

    async fn release_capture(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        // Drain the capture's held-key bitmap FIRST: every key the
        // capture forwarded as down-but-not-up must be released on the
        // peer before the session ends (upstream ledger item 1, LM
        // #371 semantics: key-ups BEFORE the Leave, in this order, so
        // the peer never races a Leave against still-held modifiers).
        let pressed = capture.take_pressed_keys();
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            // the release re-arms the edge-suppression window so an
            // immediate re-cross cannot re-enter (upstream ledger item 2)
            self.edge.note_release(Instant::now());
            self.release_active(handle, pressed).await;
        }
        capture.release().await
    }

    /// Synthesize the teardown of an active capture session towards the
    /// peer: a surface-level leave notification, a synthesized key-up
    /// for every key still held (the peer would otherwise keep phantom
    /// modifiers pressed until its watchdog fires — upstream ledger
    /// item 1, LM #371 semantics: remote key-ups FIRST, then Leave), a
    /// modifier-mask reset, and the Leave event itself. Used by the
    /// clean release path and by session teardowns that bypassed the
    /// release flow.
    async fn release_active(&mut self, handle: CaptureHandle, pressed: HashSet<scancode::Linux>) {
        // Surface the leave to the service layer so it can fire
        // the per-client leave_hook. Sent before the network
        // teardown below so we never race against the peer
        // disappearing.
        if let Err(e) = self.event_tx.send(ICaptureEvent::ClientLeft(handle)) {
            log::warn!("capture event channel closed: {e}");
        }
        for key in pressed {
            let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: key as u32,
                state: 0,
            }));
            if let Err(e) = self.conn.send(key_up, handle).await {
                log::warn!("failed to send key-up to client {handle}: {e}");
            }
        }
        // Reset the modifier mask too. The peer's input-emulation
        // layer keeps a separate XKB-style modifier state that's
        // updated by KeyboardEvent::Modifiers, distinct from the
        // pressed_keys set drained above. Without this, an
        // already-locked CapsLock would survive the release.
        let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
            depressed: 0,
            latched: 0,
            locked: 0,
            group: 0,
        }));
        if let Err(e) = self.conn.send(mods_zero, handle).await {
            log::warn!("failed to reset modifiers on client {handle}: {e}");
        }

        log::info!("sending Leave event to client {handle}");
        if let Err(e) = self.conn.send(ProtoEvent::Leave(0), handle).await {
            log::warn!("failed to send Leave to client {handle}: {e}");
        }
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    WaitingForAck,
    Sending,
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        if let Err(e) = tx.send(on_new) {
            log::warn!("capture event channel closed: {e}");
        }
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        if let Some(event) = self.on_drop.take() {
            if let Err(e) = self.tx.send(event) {
                log::warn!("capture event channel closed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_proto::{CLIPBOARD_CHUNK_DATA, CLIPBOARD_MAX_SIZE, FILE_CHUNK_DATA};

    // -- lock chord decision ------------------------------------------------
    //
    // Decision table from the task brief (evaluated BEFORE the
    // release-bind verdict so the chord can never misfire into a
    // release):
    //   * 2 modifiers + L          = LockPeer
    //   * 2 modifiers alone        = Release
    //   * 1 modifier + key         = Forward
    //   * capture inactive         = Forward
    //
    // Rows 1-3 model the "any two of the four modifiers" release-bind
    // scenario (release bind configured as exactly Ctrl+Shift): without
    // the chord special case, Ctrl+Shift+L would satisfy that bind and
    // release instead of locking — the first test doubles as the
    // anti-misfire regression pin (review focus a).

    fn held(keys: &[scancode::Linux]) -> HashSet<scancode::Linux> {
        keys.iter().copied().collect()
    }

    /// 2 modifiers + L = LockPeer — and specifically NOT a release,
    /// although the two modifiers alone would satisfy the release bind.
    #[test]
    fn chord_two_modifiers_plus_l_locks_not_releases() {
        let pressed = held(&[
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyL,
        ]);
        let bind = [scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift];
        assert_eq!(
            chord_decision(&pressed, Some((scancode::Linux::KeyL, 1)), &bind, true),
            ChordDecision::LockPeer
        );
    }

    /// 2 modifiers alone = Release (pure two-modifier hold releases
    /// exactly as before the chord existed).
    #[test]
    fn chord_two_modifiers_alone_releases() {
        let pressed = held(&[scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift]);
        let bind = [scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift];
        assert_eq!(
            chord_decision(
                &pressed,
                Some((scancode::Linux::KeyLeftShift, 1)),
                &bind,
                true
            ),
            ChordDecision::Release
        );
    }

    /// 1 modifier + key = Forward.
    #[test]
    fn chord_one_modifier_plus_key_forwards() {
        let pressed = held(&[scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyA]);
        let bind = [scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift];
        assert_eq!(
            chord_decision(&pressed, Some((scancode::Linux::KeyA, 1)), &bind, true),
            ChordDecision::Forward
        );
    }

    /// capture inactive = Forward: with no peer to lock, the chord
    /// keys are neither a lock nor (under the shipped default
    /// four-key release bind) a release. Doc-table note (Task 14
    /// minor): with a *two-modifier* release bind configured and the
    /// capture inactive, the two held chord modifiers WOULD satisfy
    /// the release verdict — the "inactive = Forward" row of the doc
    /// table is about the default four-key bind; the two-modifier
    /// inactive corner is decided by the ordinary release verdict,
    /// not by the chord.
    #[test]
    fn chord_inactive_capture_forwards() {
        let pressed = held(&[
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyL,
        ]);
        let bind = [
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyLeftMeta,
            scancode::Linux::KeyLeftAlt,
        ];
        assert_eq!(
            chord_decision(&pressed, Some((scancode::Linux::KeyL, 1)), &bind, false),
            ChordDecision::Forward
        );
    }

    /// Regression pin (a): after the chord, the L key-up falls back to
    /// the plain release verdict — the chord consumes exactly one
    /// event (the L key-down) and never blocks the release path.
    #[test]
    fn chord_key_up_falls_back_to_release_verdict() {
        let pressed = held(&[scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift]);
        let bind = [scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift];
        assert_eq!(
            chord_decision(&pressed, Some((scancode::Linux::KeyL, 0)), &bind, true),
            ChordDecision::Release
        );
    }

    /// The chord requires nothing else held: a fourth key suppresses
    /// the lock (it can never fire while other keys are down).
    #[test]
    fn chord_requires_no_other_keys_held() {
        let pressed = held(&[
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyL,
            scancode::Linux::KeyA,
        ]);
        let bind = [
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyLeftMeta,
            scancode::Linux::KeyLeftAlt,
        ];
        assert_eq!(
            chord_decision(&pressed, Some((scancode::Linux::KeyL, 1)), &bind, true),
            ChordDecision::Forward
        );
    }

    /// Only the left-hand chord modifiers count; right-hand ones do
    /// not form the chord.
    #[test]
    fn chord_needs_the_left_modifiers() {
        let pressed = held(&[
            scancode::Linux::KeyRightCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyL,
        ]);
        let bind = [
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyLeftMeta,
            scancode::Linux::KeyLeftAlt,
        ];
        assert_eq!(
            chord_decision(&pressed, Some((scancode::Linux::KeyL, 1)), &bind, true),
            ChordDecision::Forward
        );
    }

    /// Non-key events (mouse motion, Begin, …) keep the plain
    /// release-bind verdict.
    #[test]
    fn non_key_events_keep_release_verdict() {
        let pressed = held(&[scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift]);
        let bind = [scancode::Linux::KeyLeftCtrl, scancode::Linux::KeyLeftShift];
        assert_eq!(
            chord_decision(&pressed, None, &bind, true),
            ChordDecision::Release
        );
    }

    /// Transfer frames are recognized for forwarding regardless of
    /// capture state — clipboard and file sync are decoupled from
    /// capture sessions.
    #[test]
    fn transfer_frames_are_recognized_for_forwarding() {
        let data = [0u8; CLIPBOARD_CHUNK_DATA];
        let file_data = [0u8; FILE_CHUNK_DATA];
        for event in [
            ProtoEvent::ClipboardGrab {
                len: CLIPBOARD_MAX_SIZE as u32,
            },
            ProtoEvent::ClipboardChunk {
                seq: 0,
                len: 1,
                data,
            },
            ProtoEvent::ClipboardDone { crc32: 0 },
            ProtoEvent::FileOffer {
                id: 1,
                size: 10,
                name_len: 4,
                name: zeroed_name(),
            },
            ProtoEvent::FileChunk {
                id: 1,
                seq: 0,
                len: 1,
                data: file_data,
            },
            ProtoEvent::FileDone { id: 1, crc32: 0 },
            ProtoEvent::FileResume { id: 1, next_seq: 0 },
            // the remote-lock control event is forwarded the same way:
            // it must reach the service regardless of capture state
            ProtoEvent::LockPeer,
            // screen-shape sync is a link property, not a session one
            ProtoEvent::ScreenSize {
                width: 1920,
                height: 1080,
            },
        ] {
            assert!(is_forwarded_frame(&event), "{event} must be forwarded");
        }
    }

    fn zeroed_name() -> [u8; lan_mouse_proto::FILE_NAME_MAX] {
        [0u8; lan_mouse_proto::FILE_NAME_MAX]
    }

    /// While capture is down, only transfer frames are forwarded;
    /// every other frame is dropped (no Enter can be outstanding, so
    /// an Ack has nothing to complete, a Leave describes an
    /// already-done release, and input replayed from the teardown
    /// window would be stale).
    #[test]
    fn non_transfer_frames_are_dropped_while_capture_is_down() {
        for event in [
            ProtoEvent::Enter(lan_mouse_proto::Position::Left),
            ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key: 0,
                state: 0,
            })),
            ProtoEvent::Ack(0),
            ProtoEvent::Leave(0),
            ProtoEvent::Ping,
            ProtoEvent::Pong(true),
            ProtoEvent::Hello {
                commit: [0; 8],
                capabilities: 0,
            },
        ] {
            assert!(
                !is_forwarded_frame(&event),
                "{event} must be dropped while capture is down"
            );
        }
    }
}
