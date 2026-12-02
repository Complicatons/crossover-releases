use crate::backoff::Backoff;
use crate::client::ClientManager;
use crate::config::local_commit;
use crate::crypto;
use crate::transport::{self, PeerRef};
use lan_mouse_ipc::{ClientHandle, DEFAULT_PORT};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    net::SocketAddr,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{
    net::TcpStream,
    sync::Notify,
    task::{JoinSet, spawn_local},
};

use crate::crypto::Certificate;

#[derive(Debug, Error)]
pub(crate) enum LanMouseConnectionError {
    #[error(transparent)]
    Bind(#[from] io::Error),
    #[error("not connected")]
    NotConnected,
    #[error("emulation is disabled on the target device")]
    TargetEmulationDisabled,
    #[error("Connection timed out")]
    Timeout,
    #[error("connection rejected: peer certificate fingerprint `{fingerprint}` is not authorized")]
    Unauthorized { fingerprint: String },
}

const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
/// interval between heartbeat pings
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(250);
/// a peer is considered dead only after this much **total inbound
/// silence** — no Pongs, no input events, no Hello, no inbound frames
/// of any kind. High latency or missed pings never disconnect a peer
/// on their own; only complete silence does.
const MAX_INBOUND_SILENCE: Duration = Duration::from_secs(30);
/// reconnect backoff cap, mirrored from [`crate::backoff::Backoff`] for
/// the at-cap warning (kept in sync by its own test)
pub(crate) const MAX_BACKOFF_DELAY: Duration = Duration::from_secs(10);

/// Pure liveness logic: the link is considered dead once *more* than
/// `limit` time has passed since the last inbound frame. Latency and
/// packet loss only degrade responsiveness; they never kill the link
/// as long as *something* keeps arriving.
fn silence_expired(last_inbound: Instant, now: Instant, limit: Duration) -> bool {
    now.duration_since(last_inbound) > limit
}

/// Per-client reconnect bookkeeping. Only the first attempt skips the backoff.
#[derive(Default)]
struct Reconnect {
    backoff: Backoff,
    attempted: bool,
}

async fn connect(
    addr: SocketAddr,
    tls: rustls::ClientConfig,
) -> Result<(PeerRef, SocketAddr), (SocketAddr, LanMouseConnectionError)> {
    log::info!("connecting to {addr} ...");
    let timeout = tokio::time::sleep(DEFAULT_CONNECTION_TIMEOUT);
    tokio::select! {
        _ = timeout => Err((addr, LanMouseConnectionError::Timeout)),
        result = dial(addr, tls) => match result {
            Ok(conn) => Ok((conn, addr)),
            Err(e) => Err((addr, e.into())),
        },
    }
}

/// Dial a single address: TCP connect (bounded by
/// [`DEFAULT_CONNECTION_TIMEOUT`]), then TLS handshake and framed
/// transport. Note: tokio removed `TcpStream::connect_timeout`, so the
/// timeout is applied with `tokio::time::timeout`; the outer per-attempt
/// deadline in [`connect`] additionally bounds the TLS handshake.
async fn dial(addr: SocketAddr, tls: rustls::ClientConfig) -> io::Result<PeerRef> {
    let stream =
        tokio::time::timeout(DEFAULT_CONNECTION_TIMEOUT, TcpStream::connect(addr)).await??;
    let conn = transport::dial(stream, tls).await?;
    Ok(Arc::new(conn) as PeerRef)
}

/// Dial all `addrs` in parallel, first success wins.
///
/// A dial task that panics or is aborted is contained and logged; the
/// remaining candidates are still considered.
async fn connect_any(
    addrs: &[SocketAddr],
    tls: rustls::ClientConfig,
    rejected: crypto::RejectedFingerprint,
) -> Result<(PeerRef, SocketAddr), LanMouseConnectionError> {
    let mut joinset = JoinSet::new();
    for &addr in addrs {
        joinset.spawn_local(connect(addr, tls.clone()));
    }
    let mut last_err = LanMouseConnectionError::NotConnected;
    while let Some(result) = joinset.join_next().await {
        match result {
            // first successful dial wins; the still-pending candidates
            // are aborted when the join set is dropped
            Ok(Ok(conn)) => return Ok(conn),
            Ok(Err((a, e))) => {
                log::warn!("failed to connect to {a}: `{e}`");
                last_err = e;
            }
            Err(e) => log::warn!("dial task failed: {e}"),
        }
    }
    // surface a rejected fingerprint as a precise error if any dial
    // failed the client-side pinning check
    let fingerprint = rejected.lock().ok().and_then(|mut f| f.take());
    if let Some(fingerprint) = fingerprint {
        log::warn!("connection attempt rejected: unauthorized peer fingerprint {fingerprint}");
        return Err(LanMouseConnectionError::Unauthorized { fingerprint });
    }
    Err(last_err)
}

pub(crate) struct LanMouseConnection {
    connector: PeerConnector,
    recv_rx: Receiver<(ClientHandle, ProtoEvent)>,
}

/// Shared by the service's background connection checks and the input sender.
#[derive(Clone)]
pub(crate) struct PeerConnector {
    client_manager: ClientManager,
    cert: Certificate,
    conns: Rc<RefCell<HashMap<ClientHandle, PeerRef>>>,
    connecting: Rc<RefCell<HashMap<ClientHandle, Rc<Notify>>>>,
    tx: Sender<(ClientHandle, ProtoEvent)>,
    reconnects: Rc<RefCell<HashMap<ClientHandle, Reconnect>>>,
}

impl LanMouseConnection {
    pub(crate) fn new(cert: Certificate, client_manager: ClientManager) -> Self {
        let (recv_tx, recv_rx) = channel();
        Self {
            connector: PeerConnector {
                cert,
                client_manager,
                conns: Default::default(),
                connecting: Default::default(),
                tx: recv_tx,
                reconnects: Default::default(),
            },
            recv_rx,
        }
    }

    pub(crate) fn connector(&self) -> PeerConnector {
        self.connector.clone()
    }

    pub(crate) async fn recv(&mut self) -> (ClientHandle, ProtoEvent) {
        loop {
            match self.recv_rx.recv().await {
                Some(event) => return event,
                // all senders dropped: the connection is shutting down.
                // park forever instead of panicking; the service is on
                // its way out either way.
                None => {
                    log::error!("connection event channel closed, parking receiver");
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    pub(crate) async fn send(
        &self,
        event: ProtoEvent,
        handle: ClientHandle,
    ) -> Result<(), LanMouseConnectionError> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let buf = &buf[..len];
        let connector = &self.connector;
        if let Some(addr) = connector.client_manager.active_addr(handle) {
            let conn = connector.conns.borrow().get(&handle).cloned();
            if let Some(conn) = conn {
                if !connector.client_manager.alive(handle) {
                    return Err(LanMouseConnectionError::TargetEmulationDisabled);
                }
                match conn.send(buf).await {
                    Ok(_) => {
                        log::trace!("{event} >->->->->- {addr}");
                        return Ok(());
                    }
                    Err(e) => {
                        log::warn!("client {handle} failed to send: {e}");
                        connector.disconnect(handle, addr, &conn);
                        conn.close().await;
                        return Ok(());
                    }
                }
            }
        }

        connector.start_connect(handle, false);
        Err(LanMouseConnectionError::NotConnected)
    }
}

impl PeerConnector {
    pub(crate) fn connect_enabled(&self, handle: ClientHandle) {
        self.start_connect(handle, true);
    }

    pub(crate) fn peer_reachable(&self, handle: ClientHandle) {
        self.connect_enabled(handle);
        if let Some(wake) = self.connecting.borrow().get(&handle) {
            wake.notify_one();
        }
    }

    pub(crate) fn forget(&self, handle: ClientHandle) {
        self.reconnects.borrow_mut().remove(&handle);
        let conn = self.conns.borrow_mut().remove(&handle);
        if let Some(conn) = conn {
            spawn_local(async move { conn.close().await });
        }
    }

    fn start_connect(&self, handle: ClientHandle, require_enabled: bool) {
        if self.client_manager.active_addr(handle).is_some()
            || self
                .client_manager
                .get_ips(handle)
                .is_none_or(|ips| ips.is_empty())
            || (require_enabled && !self.client_manager.is_active(handle))
        {
            return;
        }
        let mut connecting = self.connecting.borrow_mut();
        if let std::collections::hash_map::Entry::Vacant(entry) = connecting.entry(handle) {
            let wake = Rc::new(Notify::new());
            entry.insert(wake.clone());
            spawn_local(connect_to_handle(
                self.clone(),
                handle,
                require_enabled,
                wake,
            ));
        }
    }

    fn disconnect(&self, handle: ClientHandle, addr: SocketAddr, conn: &PeerRef) {
        if !self.is_current(handle, conn) {
            return;
        }
        self.conns.borrow_mut().remove(&handle);
        log::info!("client ({handle}) @ {addr} connection closed");
        self.client_manager.set_active_addr(handle, None);
        self.client_manager.set_peer_commit(handle, None);
        self.client_manager.set_peer_link(handle, false);
        self.client_manager.set_peer_input_ready(handle, false);
    }

    fn is_current(&self, handle: ClientHandle, conn: &PeerRef) -> bool {
        self.conns
            .borrow()
            .get(&handle)
            .is_some_and(|current| Arc::ptr_eq(current, conn))
    }
}

/// Background task dialing a client: applies the backoff order and
/// delay, pins the peer fingerprint, then spawns the heartbeat and
/// receive loop. Always removes `handle` from `connecting` when done.
async fn connect_to_handle(
    task: PeerConnector,
    handle: ClientHandle,
    require_enabled: bool,
    wake: Rc<Notify>,
) -> Result<(), LanMouseConnectionError> {
    let result = dial_for_handle(task.clone(), handle, require_enabled, &wake).await;
    task.connecting.borrow_mut().remove(&handle);
    if let Err(e) = &result {
        log::warn!("client {handle} connection attempt failed: {e}");
    }
    result
}

async fn dial_for_handle(
    task: PeerConnector,
    handle: ClientHandle,
    require_enabled: bool,
    wake: &Notify,
) -> Result<(), LanMouseConnectionError> {
    let client_manager = &task.client_manager;
    let Some(ips) = client_manager.get_ips(handle) else {
        return Err(LanMouseConnectionError::NotConnected);
    };
    let port = client_manager.get_port(handle).unwrap_or(DEFAULT_PORT);
    let addrs: Vec<SocketAddr> = ips
        .into_iter()
        .map(|a| SocketAddr::new(a, port))
        .collect::<Vec<_>>();

    // Deactivated while the dial task was pending: bail out BEFORE
    // consuming backoff state. An abandoned round must not inflate the
    // delay of the peer's next genuine attempt (integration review
    // finding 2). Deactivation during the backoff sleep below is still
    // caught by the post-connect freshness check.
    if require_enabled && !client_manager.is_active(handle) {
        return Ok(());
    }

    let (addrs, delay, retry) = {
        let mut reconnects = task.reconnects.borrow_mut();
        let reconnect = reconnects.entry(handle).or_default();
        let (addrs, delay) = reconnect.backoff.next_addrs(addrs);
        let retry = std::mem::replace(&mut reconnect.attempted, true);
        (addrs, delay, retry)
    };
    if retry {
        // Loud log at the backoff cap (upstream ledger item 4, IL #2188
        // connection-cycling churn): a peer stuck at the maximum delay
        // for a long time is a real condition the user must be able to
        // diagnose from the logs.
        if delay >= MAX_BACKOFF_DELAY * 9 / 10 {
            log::warn!(
                "client ({handle}) reconnect backoff is at its cap ({delay:?}); the peer has been unreachable for a while"
            );
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {},
            _ = wake.notified() => {},
        }
    }

    log::info!("client ({handle}) connecting ... (ips: {addrs:?})");

    // TLS client configuration with peer fingerprint pinning; fail
    // closed if the authorized-fingerprints map is not installed
    let Some(authorized) = crypto::authorized_keys() else {
        log::error!("authorized fingerprints not installed, refusing to dial without peer pinning");
        return Err(LanMouseConnectionError::NotConnected);
    };
    let (tls, rejected) = match crypto::client_config(&task.cert, authorized) {
        Ok(config) => config,
        Err(e) => {
            log::error!("failed to build TLS client config: {e}");
            return Err(LanMouseConnectionError::NotConnected);
        }
    };

    match connect_any(&addrs, tls, rejected).await {
        Ok((conn, addr)) => {
            if (require_enabled && !client_manager.is_active(handle))
                || client_manager.get_port(handle) != Some(addr.port())
                || !client_manager
                    .get_ips(handle)
                    .is_some_and(|ips| ips.contains(&addr.ip()))
            {
                conn.close().await;
                // The dial itself succeeded against `addr`; abandoning
                // the connection for freshness reasons must not count
                // as a failed round, or a config change while a dial
                // was in flight would inflate the delay of the next
                // genuine attempt (integration review finding 2).
                {
                    let mut reconnects = task.reconnects.borrow_mut();
                    if let Some(reconnect) = reconnects.get_mut(&handle) {
                        reconnect.backoff.record_success(addr);
                    }
                }
                return Ok(());
            }
            log::info!("client ({handle}) connected @ {addr}");
            {
                let mut reconnects = task.reconnects.borrow_mut();
                if let Some(reconnect) = reconnects.get_mut(&handle) {
                    reconnect.backoff.record_success(addr);
                }
            }
            let previous = task.conns.borrow_mut().insert(handle, conn.clone());
            client_manager.set_active_addr(handle, Some(addr));
            if let Some(previous) = previous {
                previous.close().await;
            }

            // Best-effort version handshake. Send our commit hash and
            // capability bitmask once immediately after the TLS
            // handshake; the listen side mirrors a Hello back so the
            // receive loop can populate `peer_commit` and
            // `peer_capabilities`. Old peers will silently skip this
            // event per the forward-compat handler in [`receive_loop`].
            let (buf, len) = ProtoEvent::Hello {
                commit: local_commit(),
                capabilities: crate::clipboard::capability_bit(),
            }
            .into();
            if let Err(e) = conn.send(&buf[..len]).await {
                log::debug!("hello send to {addr} failed: {e}");
            }

            spawn_local(async move {
                let last_inbound = Cell::new(Instant::now());
                tokio::select! {
                    _ = heartbeat_task(addr, &conn, &last_inbound) => {},
                    _ = receive_loop(&task, handle, addr, &conn, &last_inbound) => {},
                }
                task.disconnect(handle, addr, &conn);
                conn.close().await;
            });
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Heartbeat: ping `addr` every [`HEARTBEAT_INTERVAL`] (NAT keepalive
/// and latency visibility). Missed pings NEVER disconnect the peer; the
/// connection is closed only after [`MAX_INBOUND_SILENCE`] of total
/// inbound silence. Returning ends the connection and allows a retry.
async fn heartbeat_task(addr: SocketAddr, conn: &PeerRef, last_inbound: &Cell<Instant>) {
    loop {
        // send the ping for a new round
        let (buf, len) = ProtoEvent::Ping.into();
        if let Err(e) = conn.send(&buf[..len]).await {
            log::warn!("{addr}: ping send error `{e}`, closing connection");
            return;
        }
        log::trace!("PING >->->->->- {addr}");

        tokio::time::sleep(HEARTBEAT_INTERVAL).await;

        // latency never kills: only *total* inbound silence does.
        // Anything arriving (Pong, input, Hello, ...) refreshes the
        // timer from the receive loop.
        if silence_expired(last_inbound.get(), Instant::now(), MAX_INBOUND_SILENCE) {
            log::warn!("{addr}: no inbound frames for {MAX_INBOUND_SILENCE:?}, closing connection");
            return;
        }
    }
}

async fn receive_loop(
    connector: &PeerConnector,
    handle: ClientHandle,
    addr: SocketAddr,
    conn: &PeerRef,
    last_inbound: &Cell<Instant>,
) {
    let client_manager = &connector.client_manager;
    let mut buf = [0u8; MAX_EVENT_SIZE];
    loop {
        match conn.recv(&mut buf).await {
            // clean EOF: the peer closed the connection
            Ok(0) => break,
            Ok(len) => {
                if !connector.is_current(handle, conn) {
                    break;
                }
                // any inbound frame (decoded or not) proves the link
                // is alive: refresh the total-silence timer
                last_inbound.set(Instant::now());
                // LINK up: the peer is answering
                client_manager.set_peer_link(handle, true);
                // decode ONLY the received payload: bytes beyond `len`
                // are stale leftovers from previous frames and must
                // never influence decoding (e.g. the capability byte
                // a legacy Hello does not carry)
                match buf[..len].try_into() {
                    Ok(event) => {
                        log::trace!("{addr} <==<==<== {event}");
                        match event {
                            ProtoEvent::Pong(b) => {
                                client_manager.set_active_addr(handle, Some(addr));
                                // link=true was already set for this
                                // inbound frame two lines up; the bool
                                // only carries the CONTROL layer
                                client_manager.set_peer_input_ready(handle, b);
                            }
                            ProtoEvent::Hello {
                                commit,
                                capabilities,
                            } => {
                                client_manager.set_peer_commit(handle, Some(commit));
                                client_manager.set_peer_capabilities(handle, capabilities);
                            }
                            event => {
                                if connector.tx.send((handle, event)).is_err() {
                                    log::warn!(
                                        "event channel closed, stopping receive loop for {addr}"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                    // Skip undecodable frames without dropping the
                    // connection. Each `recv` yields exactly one framed
                    // message, so skipping is safe and keeps us forward-
                    // compatible with peers that send event types we don't
                    // yet know about.
                    Err(e) => log::debug!("ignoring undecodable event from {addr}: {e}"),
                }
            }
            Err(e) => {
                log::warn!("recv error from {addr}: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::Peer;
    use std::sync::RwLock;
    use tokio::{net::TcpListener, task::LocalSet, time::timeout};

    fn test_certificate() -> Certificate {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["ignored".to_owned()]).unwrap();
        Certificate::from_pem(&format!("{}{}", key_pair.serialize_pem(), cert.pem())).unwrap()
    }

    #[tokio::test]
    async fn enabled_peer_connects_and_reconnects_without_sending_input() {
        LocalSet::new()
            .run_until(async {
                let server_cert = test_certificate();
                let client_cert = test_certificate();
                let keys = Arc::new(RwLock::new(HashMap::from([
                    (
                        crypto::certificate_fingerprint(&server_cert),
                        "server".into(),
                    ),
                    (
                        crypto::certificate_fingerprint(&client_cert),
                        "client".into(),
                    ),
                ])));
                crypto::share_authorized_keys(keys.clone());
                let tls = crypto::server_config(&server_cert, keys, Default::default()).unwrap();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let clients = ClientManager::default();
                let handle = clients.add_client();
                clients.set_fix_ips(handle, vec![addr.ip()]);
                clients.set_port(handle, addr.port());
                clients.activate_client(handle);
                let connection = LanMouseConnection::new(client_cert, clients.clone());
                let connector = connection.connector();

                for _ in 0..2 {
                    connector.connect_enabled(handle);
                    let peer = timeout(Duration::from_secs(3), async {
                        let (stream, _) = listener.accept().await.unwrap();
                        let peer = transport::accept(stream, tls.clone()).await.unwrap();
                        let mut buf = [0; MAX_EVENT_SIZE];
                        loop {
                            let len = peer.recv(&mut buf).await.unwrap();
                            if matches!(
                                ProtoEvent::try_from(&buf[..len]).unwrap(),
                                ProtoEvent::Ping
                            ) {
                                break;
                            }
                        }
                        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) =
                            ProtoEvent::Pong(true).into();
                        peer.send(&buf[..len]).await.unwrap();
                        loop {
                            clients.live_changed().await;
                            let (_, state) = clients.get_state(handle).unwrap();
                            if state.alive && state.peer_input_ready {
                                return peer;
                            }
                        }
                    })
                    .await
                    .expect("enabled peer should reach Input ready without sending input");
                    peer.close().await;
                    timeout(Duration::from_secs(3), async {
                        loop {
                            clients.live_changed().await;
                            let (_, state) = clients.get_state(handle).unwrap();
                            if !state.alive {
                                assert!(!state.peer_input_ready);
                                break;
                            }
                        }
                    })
                    .await
                    .expect("disconnect should be reported immediately");
                }
            })
            .await;
    }

    /// TDD RED boundary test: 29.9 s of total inbound silence — the
    /// peer is still considered alive (strictly under the 30 s limit).
    #[test]
    fn silence_just_under_limit_peer_still_alive() {
        let now = Instant::now();
        let last_inbound = now - Duration::from_millis(29_900);
        assert!(!silence_expired(last_inbound, now, MAX_INBOUND_SILENCE));
    }

    /// TDD RED boundary test: 30.1 s of total inbound silence — the
    /// peer is considered dead and the connection may be closed.
    #[test]
    fn silence_just_over_limit_peer_dead() {
        let now = Instant::now();
        let last_inbound = now - Duration::from_millis(30_100);
        assert!(silence_expired(last_inbound, now, MAX_INBOUND_SILENCE));
    }

    /// Exactly at the limit is still alive: death requires *more* than
    /// `MAX_INBOUND_SILENCE` of total inbound silence.
    #[test]
    fn silence_exactly_at_limit_peer_still_alive() {
        let now = Instant::now();
        let last_inbound = now - MAX_INBOUND_SILENCE;
        assert!(!silence_expired(last_inbound, now, MAX_INBOUND_SILENCE));
    }

    /// Integration review finding 2: dial attempts abandoned before a
    /// real dial (peer deactivated while the dial task was pending)
    /// must not consume backoff state. Five abandoned rounds would
    /// otherwise park the next genuine attempt at the 10 s delay cap.
    #[tokio::test]
    async fn deactivated_dial_does_not_inflate_backoff() {
        LocalSet::new()
            .run_until(async {
                let clients = ClientManager::default();
                let handle = clients.add_client();
                // an unbound port: if another test concurrently
                // installed the global authorized-fingerprints map, the
                // genuine dial proceeds to a connection-refused error
                // instead of stopping at the pinning check — both paths
                // fail fast; the assertion below only rules out the
                // inflated backoff sleep
                clients.set_fix_ips(handle, vec![[127, 0, 0, 1].into()]);
                clients.set_port(handle, 1);
                // deliberately NOT activated: every dial bails before it
                // would consume backoff state
                let connection = LanMouseConnection::new(test_certificate(), clients.clone());
                let connector = connection.connector();

                let wake = Notify::new();
                for _ in 0..5 {
                    dial_for_handle(connector.clone(), handle, true, &wake)
                        .await
                        .unwrap();
                }

                // the peer becomes active: the first genuine dial must
                // go out immediately, not after the inflated backoff
                // delay (refused port: the dial itself fails fast)
                clients.activate_client(handle);
                let started = Instant::now();
                dial_for_handle(connector.clone(), handle, true, &wake)
                    .await
                    .unwrap_err();
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "fresh dial after abandoned rounds must not inherit inflated backoff (took {:?})",
                    started.elapsed()
                );
            })
            .await;
    }
}
