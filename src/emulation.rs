use crate::config::local_commit;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCreationError};
use futures::StreamExt;
use input_emulation::{EmulationHandle, InputEmulation, InputEmulationError};
use input_event::Event;
use lan_mouse_proto::{Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::Cell,
    collections::HashMap,
    net::SocketAddr,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{
    select,
    task::{JoinHandle, spawn_local},
};

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
}

// `large_enum_variant`: the forwarded clipboard frame event embeds a
// fixed-size `ProtoEvent` (see the note on `ProtoEvent`).
#[allow(clippy::large_enum_variant)]
pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    ConnectionAttempt {
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: lan_mouse_ipc::Position,
        /// certificate fingerprint of the connection
        fingerprint: String,
    },
    /// Stop emulating this peer after its input times out.
    Disconnected {
        addr: SocketAddr,
    },
    TransportClosed(SocketAddr),
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled,
    /// emulation was enabled
    EmulationEnabled,
    /// capture should be released
    ReleaseNotify,
    /// peer sent us a Hello with its build commit hash. Used to
    /// populate `client_manager.peer_commit` from the listen side
    /// too — without this, peer-version visibility silently fails
    /// whenever the outgoing connection in the *other* direction is
    /// broken (one-way setups, asymmetric NAT, peer's TCP listener
    /// down). The connect-side path stays as the primary source;
    /// this is the defensive fallback.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
        /// capability bitmask the peer advertised in its Hello
        capabilities: u8,
    },
    /// transfer sync frames (clipboard grab/chunk/done, file
    /// offer/chunk/done/resume) from a peer that connected to our
    /// listener, plus remote-lock control events (LockPeer);
    /// forwarded to the service, which reassembles and applies them
    /// keyed by the peer address
    PeerTransfer {
        addr: SocketAddr,
        event: ProtoEvent,
    },
}

// `large_enum_variant`: the reply request embeds a fixed-size
// `ProtoEvent` (see the note on `ProtoEvent`).
#[allow(clippy::large_enum_variant)]
enum EmulationRequest {
    Reenable,
    Release(SocketAddr),
    /// release every peer's keys and tear the backend down (the
    /// "Reload session" action); the following Reenable rebuilds it
    Reload,
    ChangePort(u16),
    Terminate,
    /// send an event to a specific peer over its listener connection
    /// (file-transfer resume requests from the service)
    Reply(SocketAddr, ProtoEvent),
}

impl Emulation {
    pub(crate) fn new(
        backend: Option<input_emulation::Backend>,
        listener: LanMouseListener,
    ) -> Self {
        let emulation_proxy = EmulationProxy::new(backend);
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_task = ListenTask {
            listener,
            emulation_proxy,
            request_rx,
            event_tx,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
        }
    }

    pub(crate) fn send_leave_event(&self, addr: SocketAddr) {
        if let Err(e) = self.request_tx.send(EmulationRequest::Release(addr)) {
            log::warn!("emulation request channel closed: {e}");
        }
    }

    /// Send an event to a peer over its listener connection (the
    /// reverse path for peers that dialed us: file-transfer resume
    /// requests).
    pub(crate) async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
        if let Err(e) = self.request_tx.send(EmulationRequest::Reply(addr, event)) {
            log::warn!("emulation request channel closed: {e}");
        }
    }

    pub(crate) fn reenable(&self) {
        if let Err(e) = self.request_tx.send(EmulationRequest::Reenable) {
            log::warn!("emulation request channel closed: {e}");
        }
    }

    /// "Reload session": release every peer's keys and rebuild the
    /// emulation backend fresh (the queued Reenable does the rebuild).
    pub(crate) fn reload(&self) {
        if let Err(e) = self.request_tx.send(EmulationRequest::Reload) {
            log::warn!("emulation request channel closed: {e}");
        }
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        if let Err(e) = self.request_tx.send(EmulationRequest::ChangePort(port)) {
            log::warn!("emulation request channel closed: {e}");
        }
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        match self.event_rx.recv().await {
            Some(event) => event,
            None => {
                // the listen task is gone (torn down); park instead of
                // panicking — shutdown is the single exit path
                log::error!("emulation event channel closed, parking");
                std::future::pending::<EmulationEvent>().await
            }
        }
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        if let Err(e) = self.request_tx.send(EmulationRequest::Terminate) {
            log::warn!("emulation request channel closed: {e}");
        }
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

/// How long a peer may stay silent before we treat it as gone and
/// release all keys held for it. Per spec §state machine: release
/// happens only after confirmed death (the connect-side heartbeat
/// declares a peer dead after 30 s of total inbound silence) plus a
/// 3 s grace period, so transient loss on a slow link never releases
/// keys mid-typing. Note the connect side never drops the link for
/// latency — this window only flushes keys, the link itself survives.
const PEER_RETAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Pure retain predicate: a peer is released once its last response is
/// older than `threshold`. `now` is injected so the boundary is
/// directly testable without waiting on real timers.
fn retain_decision(last_response: Instant, now: Instant, threshold: Duration) -> bool {
    now.duration_since(last_response) > threshold
}

struct ListenTask {
    listener: LanMouseListener,
    emulation_proxy: EmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
}

impl ListenTask {
    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        let mut last_response = HashMap::new();
        let mut rejected_connections = HashMap::new();
        loop {
            select! {
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        last_response.insert(addr, Instant::now());
                        match event {
                            ProtoEvent::Enter(pos) => {
                                if let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await {
                                    log::info!("releasing capture: {addr} entered this device");
                                    if let Err(e) = self.event_tx.send(EmulationEvent::ReleaseNotify) {
                                        log::warn!("emulation event channel closed: {e}");
                                    }
                                    self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                                    if let Err(e) = self.event_tx.send(EmulationEvent::Entered{addr, pos: to_ipc_pos(pos), fingerprint}) {
                                        log::warn!("emulation event channel closed: {e}");
                                    }
                                }
                            }
                            ProtoEvent::Leave(_) => {
                                self.emulation_proxy.remove(addr);
                                self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                            }
                            ProtoEvent::Input(event) => self.emulation_proxy.consume(event, addr),
                            ProtoEvent::Ping => self.listener.reply(addr, ProtoEvent::Pong(self.emulation_proxy.emulation_active.get())).await,
                            // Peer's version handshake. Echo our own
                            // commit + capabilities back so the
                            // peer's connect-side receive_loop
                            // populates its `peer_commit` and
                            // `peer_capabilities`, AND publish a
                            // PeerHello upward so our service can
                            // populate ours from the listen side too.
                            ProtoEvent::Hello {
                                commit,
                                capabilities,
                            } => {
                                self.listener
                                    .reply(
                                        addr,
                                        ProtoEvent::Hello {
                                            commit: local_commit(),
                                            capabilities: crate::clipboard::capability_bit(),
                                        },
                                    )
                                    .await;
                                if let Err(e) = self.event_tx.send(EmulationEvent::PeerHello {
                                    addr,
                                    commit,
                                    capabilities,
                                }) {
                                    log::warn!("emulation event channel closed: {e}");
                                }
                            }
                            ProtoEvent::ClipboardGrab { .. }
                            | ProtoEvent::ClipboardChunk { .. }
                            | ProtoEvent::ClipboardDone { .. }
                            | ProtoEvent::FileOffer { .. }
                            | ProtoEvent::FileChunk { .. }
                            | ProtoEvent::FileDone { .. }
                            | ProtoEvent::FileResume { .. }
                            // remote-lock control event: forwarded like the
                            // transfer sync frames, regardless of emulation state
                            | ProtoEvent::LockPeer
                            // screen-shape sync: a link property, forwarded
                            // like the transfer sync frames
                            | ProtoEvent::ScreenSize { .. } => {
                                if let Err(e) = self
                                    .event_tx
                                    .send(EmulationEvent::PeerTransfer { addr, event })
                                {
                                    log::warn!("emulation event channel closed: {e}");
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Accept { addr, fingerprint }) => {
                        // Fresh TLS handshake from this peer: tear down
                        // any emulation state it left behind. A
                        // reconnect can arrive while keys are still
                        // held from before the blip (the peer's
                        // release-all synthesis was lost with the old
                        // transport); trusting the peer's fresh state
                        // over our stale bitmap is the ledger item 1
                        // reconnect rule. Removing the handle releases
                        // every held key locally and resets the
                        // modifier state; the next Input event lazily
                        // recreates a clean handle.
                        self.emulation_proxy.remove(addr);
                        if let Err(e) = self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }) {
                            log::warn!("emulation event channel closed: {e}");
                        }
                    }
                    Some(ListenEvent::Closed(addr)) => {
                        last_response.remove(&addr);
                        self.emulation_proxy.remove(addr);
                        if let Err(e) = self.event_tx.send(EmulationEvent::TransportClosed(addr)) {
                            log::warn!("emulation event channel closed: {e}");
                        }
                    }
                    Some(ListenEvent::Rejected { fingerprint }) => {
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                if let Err(e) = self.event_tx.send(EmulationEvent::ConnectionAttempt { fingerprint }) {
                                    log::warn!("emulation event channel closed: {e}");
                                }
                            }
                    }
                    None => break
                }}
                event = self.emulation_proxy.event() => {
                    if let Err(e) = self.event_tx.send(event) {
                        log::warn!("emulation event channel closed: {e}");
                    }
                }
                request = self.request_rx.recv() => match request {
                    // the service dropped us; park instead of panicking,
                    // terminate() is the single exit path
                    None => {
                        log::error!("emulation request channel closed, parking");
                        std::future::pending::<()>().await
                    }
                    // reenable emulation
                    Some(EmulationRequest::Reenable) => self.emulation_proxy.reenable(),
                    // reload: release every peer's keys and rebuild the
                    // backend fresh via the queued Reenable
                    Some(EmulationRequest::Reload) => self.emulation_proxy.reload(),
                    // notify the other end that we hit a barrier (should release capture)
                    Some(EmulationRequest::Release(addr)) => self.listener.reply(addr, ProtoEvent::Leave(0)).await,
                    // send an event to a specific peer over its listener connection
                    Some(EmulationRequest::Reply(addr, event)) => self.listener.reply(addr, event).await,
                    Some(EmulationRequest::ChangePort(port)) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        if let Err(e) = self.event_tx.send(EmulationEvent::PortChanged(result)) {
                            log::warn!("emulation event channel closed: {e}");
                        }
                    }
                    Some(EmulationRequest::Terminate) => break,
                },
                _ = interval.tick() => {
                    let now = Instant::now();
                    last_response.retain(|&addr, instant| {
                        if !retain_decision(*instant, now, PEER_RETAIN_TIMEOUT) {
                            return true;
                        }
                        log::warn!("releasing keys: {addr} not responding!");
                        self.emulation_proxy.remove(addr);
                        if let Err(e) = self.event_tx.send(EmulationEvent::Disconnected { addr }) {
                            log::warn!("emulation event channel closed: {e}");
                        }
                        false
                    });
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }
}

/// proxy handling the actual input emulation,
/// discarding events when it is disabled
pub(crate) struct EmulationProxy {
    emulation_active: Rc<Cell<bool>>,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Input(Event, SocketAddr),
    Remove(SocketAddr),
    Terminate,
    Reenable,
    /// release every handle (keys flushed) and end the session so the
    /// backend is rebuilt fresh by the queued Reenable
    Reload,
}

impl EmulationProxy {
    fn new(backend: Option<input_emulation::Backend>) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_active = Rc::new(Cell::new(false));
        let exit_requested = Rc::new(Cell::new(false));
        let emulation_task = EmulationTask {
            backend,
            exit_requested: exit_requested.clone(),
            request_rx,
            event_tx,
            handles: Default::default(),
            next_id: 0,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            emulation_active,
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    async fn event(&mut self) -> EmulationEvent {
        match self.event_rx.recv().await {
            Some(event) => {
                if let EmulationEvent::EmulationEnabled = event {
                    self.emulation_active.replace(true);
                }
                if let EmulationEvent::EmulationDisabled = event {
                    self.emulation_active.replace(false);
                }
                event
            }
            None => {
                // the emulation task is gone; park instead of panicking,
                // terminate() is the single exit path
                log::error!("emulation proxy event channel closed, parking");
                std::future::pending::<EmulationEvent>().await
            }
        }
    }

    fn consume(&self, event: Event, addr: SocketAddr) {
        // ignore events if emulation is currently disabled
        if self.emulation_active.get() {
            if let Err(e) = self.request_tx.send(ProxyRequest::Input(event, addr)) {
                log::warn!("emulation proxy request channel closed: {e}");
            }
        }
    }

    fn remove(&self, addr: SocketAddr) {
        if let Err(e) = self.request_tx.send(ProxyRequest::Remove(addr)) {
            log::warn!("emulation proxy request channel closed: {e}");
        }
    }

    fn reenable(&self) {
        if let Err(e) = self.request_tx.send(ProxyRequest::Reenable) {
            log::warn!("emulation proxy request channel closed: {e}");
        }
    }

    /// "Reload session": release every peer's keys and tear the
    /// emulation backend down; a queued Reenable rebuilds it fresh.
    fn reload(&self) {
        if let Err(e) = self.request_tx.send(ProxyRequest::Reload) {
            log::warn!("emulation proxy request channel closed: {e}");
        }
    }

    async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        if let Err(e) = self.request_tx.send(ProxyRequest::Terminate) {
            log::warn!("emulation proxy request channel closed: {e}");
        }
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    backend: Option<input_emulation::Backend>,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    event_tx: Sender<EmulationEvent>,
    handles: HashMap<SocketAddr, EmulationHandle>,
    next_id: EmulationHandle,
}

impl EmulationTask {
    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_emulation().await {
                log::warn!("input emulation exited: {e}");
            }
            if self.exit_requested.get() {
                break;
            }
            // wait for reenable request
            loop {
                match self.request_rx.recv().await {
                    Some(ProxyRequest::Reenable) => break,
                    Some(ProxyRequest::Terminate) => return,
                    Some(ProxyRequest::Input(..)) => { /* emulation inactive => ignore */ }
                    Some(ProxyRequest::Remove(..)) => { /* emulation inactive => ignore */ }
                    Some(ProxyRequest::Reload) => { /* backend already down; the queued Reenable rebuilds it */
                    }
                    // the proxy is being torn down; end this task
                    None => return,
                }
            }
        }
    }

    async fn do_emulation(&mut self) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let mut emulation = tokio::select! {
            r = InputEmulation::new(self.backend) => r?,
            // allow termination event while requesting input emulation
            _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
        };

        // used to send enabled and disabled events
        let _emulation_guard = DropGuard::new(
            self.event_tx.clone(),
            EmulationEvent::EmulationEnabled,
            EmulationEvent::EmulationDisabled,
        );

        // create active handles
        if let Err(e) = self.create_clients(&mut emulation).await {
            emulation.terminate().await;
            return Err(e);
        }

        let res = self.do_emulation_session(&mut emulation).await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        res
    }

    async fn create_clients(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        for handle in self.handles.values() {
            tokio::select! {
                _ = emulation.create(*handle) => {},
                _ = wait_for_termination(&mut self.request_rx) => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                e = self.request_rx.recv() => match e {
                    Some(ProxyRequest::Input(event, addr)) => {
                        let handle = match self.handles.get(&addr) {
                            Some(&handle) => handle,
                            None => {
                                let handle = self.next_id;
                                self.next_id += 1;
                                emulation.create(handle).await;
                                self.handles.insert(addr, handle);
                                handle
                            }
                        };
                        emulation.consume(event, handle).await?;
                    },
                    Some(ProxyRequest::Remove(addr)) => {
                        if let Some(handle) = self.handles.remove(&addr) {
                            emulation.destroy(handle).await;
                        }
                    }
                    Some(ProxyRequest::Terminate) => break Ok(()),
                    Some(ProxyRequest::Reenable) => continue,
                    Some(ProxyRequest::Reload) => {
                        // "Reload session": destroy every handle (each
                        // destroy flushes that peer's held keys) and
                        // end the session; `run` then waits for the
                        // queued Reenable and rebuilds the backend
                        // fresh.
                        for handle in self.handles.values().copied().collect::<Vec<_>>() {
                            emulation.destroy(handle).await;
                        }
                        self.handles.clear();
                        break Ok(());
                    }
                    // the proxy is being torn down; end this session
                    None => break Ok(()),
                },
            }
        }
    }
}

fn to_ipc_pos(pos: Position) -> lan_mouse_ipc::Position {
    match pos {
        Position::Left => lan_mouse_ipc::Position::Left,
        Position::Right => lan_mouse_ipc::Position::Right,
        Position::Top => lan_mouse_ipc::Position::Top,
        Position::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

async fn wait_for_termination(rx: &mut Receiver<ProxyRequest>) {
    loop {
        match rx.recv().await {
            Some(ProxyRequest::Terminate) => return,
            Some(ProxyRequest::Input(_, _)) => continue,
            Some(ProxyRequest::Remove(_)) => continue,
            Some(ProxyRequest::Reenable) => continue,
            Some(ProxyRequest::Reload) => continue,
            // the requester is gone; treat as termination
            None => return,
        }
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        if let Err(e) = tx.send(on_new) {
            log::warn!("emulation event channel closed: {e}");
        }
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        if let Some(event) = self.on_drop.take() {
            if let Err(e) = self.tx.send(event) {
                log::warn!("emulation event channel closed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec §state machine: held keys are released only after
    /// confirmed death + grace. A peer silent for 2.9 s must still
    /// have its keys retained; silent for 3.1 s they must be
    /// released.
    #[test]
    fn retain_window_boundary() {
        let start = Instant::now();
        let threshold = PEER_RETAIN_TIMEOUT;
        // silent for 2.9 s => keys retained
        assert!(!retain_decision(
            start,
            start + Duration::from_millis(2900),
            threshold
        ));
        // silent for 3.1 s => keys released
        assert!(retain_decision(
            start,
            start + Duration::from_millis(3100),
            threshold
        ));
    }
}
