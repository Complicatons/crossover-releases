//! TCP+TLS listener.
//!
//! Replaces the previous DTLS listener. Incoming connections are plain
//! TCP with a TLS 1.3 handshake on top; the handshake is bounded by a
//! hard 10 s timeout, so a client that connects but never completes the
//! handshake (broken network, port scanner, an old peer expecting UDP)
//! cannot wedge the listener.
//!
//! Every event is sent as a single length-prefixed frame over the TLS
//! stream, exactly one frame per [`crate::transport::Peer::recv`] call.

use crate::crypto::{self, Certificate};
use crate::transport::{self, Peer, TlsServerConn};
use futures::{Stream, StreamExt};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    rc::Rc,
    sync::{Arc, RwLock},
    time::Duration,
};
use thiserror::Error;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Mutex as AsyncMutex,
    task::{JoinHandle, spawn_local},
};
#[derive(Error, Debug)]
pub enum ListenerCreationError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Crypto(#[from] crypto::Error),
}

/// hard deadline for completing the TLS handshake
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// One live listener-side connection slot.
#[derive(Clone)]
struct ListenSlot {
    addr: SocketAddr,
    /// fingerprint of the peer certificate, captured at handshake time
    /// (the stream no longer exposes the session after the split)
    fingerprint: String,
    conn: Arc<TlsServerConn>,
}

/// shared list of live incoming connections
type Conns = Rc<AsyncMutex<Vec<ListenSlot>>>;

/// NEWEST-WINS peer-slot selection (upstream ledger item 4, Barrier
/// #1043 zombie slot): given the live `(addr, fingerprint)` slots,
/// return the indices that a fresh accept for `addr`/`fingerprint`
/// replaces — every slot holding the same peer identity, i.e. the same
/// address OR the same certificate fingerprint (the fingerprint
/// survives the peer reconnecting from an ephemeral port). The old
/// transports are torn down with the fresh one taking over, never
/// reject-and-wait. Pure for tests.
fn stale_slot_indices(
    slots: &[(SocketAddr, String)],
    addr: &SocketAddr,
    fingerprint: &str,
) -> Vec<usize> {
    slots
        .iter()
        .enumerate()
        .filter(|(_, (a, fp))| *a == *addr || fp == fingerprint)
        .map(|(i, _)| i)
        .collect()
}

// `large_enum_variant`: the forwarded clipboard frame event embeds a
// fixed-size `ProtoEvent` (see the note on `ProtoEvent`).
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum ListenEvent {
    Msg {
        event: ProtoEvent,
        addr: SocketAddr,
    },
    Accept {
        addr: SocketAddr,
        fingerprint: String,
    },
    Closed(SocketAddr),
    Rejected {
        fingerprint: String,
    },
}

pub(crate) struct LanMouseListener {
    listen_rx: Receiver<ListenEvent>,
    listen_tx: Sender<ListenEvent>,
    listen_task: JoinHandle<()>,
    conns: Conns,
    request_port_change: Sender<u16>,
    port_changed: Receiver<Result<u16, ListenerCreationError>>,
}

impl LanMouseListener {
    pub(crate) async fn new(
        port: u16,
        cert: Certificate,
        authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    ) -> Result<Self, ListenerCreationError> {
        let (listen_tx, listen_rx) = channel();
        let (request_port_change, mut request_port_change_rx) = channel();
        let (port_changed_tx, port_changed) = channel();
        let connection_attempts: crypto::RejectedAttempts = Default::default();

        // TLS server configuration with mutual pinning: incoming client
        // certificates are verified against `authorized_keys`; unknown
        // fingerprints are queued in `connection_attempts` so the accept
        // path can surface them as a rejected connection attempt.
        let tls = crypto::server_config(&cert, authorized_keys, connection_attempts.clone())
            .map_err(ListenerCreationError::from)?;

        let listen_addr = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port);
        let listener = TcpListener::bind(listen_addr).await?;

        let conns: Conns = Rc::new(AsyncMutex::new(Vec::new()));

        let conns_clone = conns.clone();
        let listen_task: JoinHandle<()> = {
            let listen_tx = listen_tx.clone();
            spawn_local(async move {
                let mut listener = listener;
                loop {
                    tokio::select! {
                        c = listener.accept() => match c {
                            Ok((stream, addr)) => {
                                log::info!("tcp client connected, ip: {addr}");
                                // the handshake is handled in its own task
                                // so a slow client cannot delay the accept
                                // of further connections
                                spawn_local(handle_connection(
                                    stream,
                                    addr,
                                    tls.clone(),
                                    conns_clone.clone(),
                                    listen_tx.clone(),
                                    connection_attempts.clone(),
                                ));
                            },
                            Err(e) => log::warn!("accept failed: {e}"),
                        },
                        port = request_port_change_rx.recv() => {
                            match port {
                                Some(port) => {
                                    let listen_addr =
                                        SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port);
                                    match TcpListener::bind(listen_addr).await {
                                        Ok(new_listener) => {
                                            // the old listener stops accepting
                                            // as soon as it is dropped here
                                            listener = new_listener;
                                            if port_changed_tx.send(Ok(port)).is_err() {
                                                log::warn!("port changed channel closed");
                                            }
                                        }
                                        Err(e) => {
                                            log::warn!("unable to change port: {e}");
                                            if port_changed_tx.send(Err(e.into())).is_err() {
                                                log::warn!("port changed channel closed");
                                            }
                                        }
                                    }
                                }
                                None => {
                                    // request channel closed: the listener is
                                    // being torn down. park forever instead of
                                    // panicking; abort() is the single exit path
                                    log::error!("port change channel closed, parking");
                                    std::future::pending::<()>().await;
                                }
                            }
                        },
                    };
                }
            })
        };

        Ok(Self {
            conns,
            listen_rx,
            listen_tx,
            listen_task,
            port_changed,
            request_port_change,
        })
    }

    pub(crate) fn request_port_change(&mut self, port: u16) {
        if self.request_port_change.send(port).is_err() {
            log::warn!("port change request channel closed");
        }
    }

    pub(crate) async fn port_changed(&mut self) -> Result<u16, ListenerCreationError> {
        match self.port_changed.recv().await {
            Some(result) => result,
            None => {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "port changed channel closed").into())
            }
        }
    }

    pub(crate) async fn terminate(&mut self) {
        self.listen_task.abort();
        let conns = self.conns.lock().await;
        for slot in conns.iter() {
            slot.conn.close().await;
        }
        self.listen_tx.close();
    }

    pub(crate) async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
        log::trace!("reply {event} >=>=>=>=>=> {addr}");
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        let conns = self.conns.lock().await;
        for slot in conns.iter() {
            if slot.addr == addr {
                if let Err(e) = slot.conn.send(&buf[..len]).await {
                    log::debug!("reply to {addr} failed: {e}");
                }
            }
        }
    }

    pub(crate) async fn get_certificate_fingerprint(&self, addr: SocketAddr) -> Option<String> {
        // captured at handshake time; no per-lookup certificate re-read
        // (Task 4 parked minor: peer-certificate lock contention)
        self.conns
            .lock()
            .await
            .iter()
            .find(|slot| slot.addr == addr)
            .map(|slot| slot.fingerprint.clone())
    }
}

impl Stream for LanMouseListener {
    type Item = ListenEvent;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.listen_rx.poll_next_unpin(cx)
    }
}

/// Accept a single TCP connection: TLS handshake with a hard timeout,
/// then register the connection and spawn its read loop.
///
/// If the handshake fails or times out, a fingerprint queued by the
/// pinning verifier (a client certificate was presented but not
/// authorized) is surfaced as a `Rejected` event — the UI approval
/// path; otherwise the connection is simply closed.
async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    tls: rustls::ServerConfig,
    conns: Conns,
    listen_tx: Sender<ListenEvent>,
    connection_attempts: crypto::RejectedAttempts,
) {
    let accept = tokio::time::timeout(HANDSHAKE_TIMEOUT, transport::accept(stream, tls));
    let conn = match accept.await {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            log::warn!("TLS handshake with {addr} failed: {e}");
            surface_rejected(addr, &connection_attempts, &listen_tx);
            return;
        }
        Err(_) => {
            log::warn!("TLS handshake with {addr} timed out after {HANDSHAKE_TIMEOUT:?}");
            surface_rejected(addr, &connection_attempts, &listen_tx);
            return;
        }
    };

    let conn = Arc::new(conn);

    // The handshake requires a client certificate, so this should always
    // be present; fail closed regardless. Captured once, at handshake
    // time, before the stream is split.
    let fingerprint = match conn
        .peer_certificate()
        .await
        .map(|cert| crypto::generate_fingerprint(cert.as_ref()))
    {
        Some(fingerprint) => fingerprint,
        None => {
            log::warn!("client {addr} completed the handshake without a certificate, closing");
            conn.close().await;
            return;
        }
    };

    // NEWEST-WINS peer slot (upstream ledger item 4, Barrier #1043
    // zombie slot): a fresh TLS handshake for an occupied peer identity
    // tears down the old transport and takes over its slot — never
    // reject-and-wait. Without this, a peer that reconnects (blip,
    // restart) can find its old zombie slot still registered: replies
    // go into the dead transport, the read loop of the fresh
    // connection fights it, and the peer is stuck in a reconnect loop.
    let stale = {
        let mut conns = conns.lock().await;
        let pairs: Vec<(SocketAddr, String)> = conns
            .iter()
            .map(|s| (s.addr, s.fingerprint.clone()))
            .collect();
        // indices are collected ascending; removal shifts later
        // indices, so tear the slots down in reverse order
        let mut indices = stale_slot_indices(&pairs, &addr, &fingerprint);
        indices.sort_unstable_by_key(|&i| std::cmp::Reverse(i));
        let stale: Vec<_> = indices.into_iter().map(|i| conns.remove(i)).collect();
        conns.push(ListenSlot {
            addr,
            fingerprint: fingerprint.clone(),
            conn: conn.clone(),
        });
        stale
    };

    log::info!("tls client connected, ip: {addr}, fingerprint: {fingerprint}");
    if listen_tx
        .send(ListenEvent::Accept { addr, fingerprint })
        .is_err()
    {
        log::warn!("listen event channel closed");
        return;
    }
    for old in stale {
        if old.addr != addr {
            let _ = listen_tx.send(ListenEvent::Closed(old.addr));
        }
        spawn_local(async move { old.conn.close().await });
    }
    spawn_local(read_loop(conns, addr, conn, listen_tx));
}

/// Surface a rejected connection attempt, if any.
///
/// Returns whether a fingerprint was surfaced.
fn surface_rejected(
    addr: SocketAddr,
    attempts: &crypto::RejectedAttempts,
    listen_tx: &Sender<ListenEvent>,
) -> bool {
    let fingerprint = attempts
        .lock()
        .ok()
        .and_then(|mut attempts| attempts.pop_front());
    match fingerprint {
        Some(fingerprint) => {
            log::info!(
                "connection attempt from {addr} rejected: unauthorized fingerprint {fingerprint}"
            );
            if listen_tx
                .send(ListenEvent::Rejected { fingerprint })
                .is_err()
            {
                log::warn!("listen event channel closed");
            }
            true
        }
        None => false,
    }
}

async fn read_loop(
    conns: Conns,
    addr: SocketAddr,
    conn: Arc<TlsServerConn>,
    listen_tx: Sender<ListenEvent>,
) {
    let mut b = [0u8; MAX_EVENT_SIZE];

    loop {
        match conn.recv(&mut b).await {
            // clean EOF: the peer closed the connection
            Ok(0) => break,
            Ok(len) => {
                // decode ONLY the received payload: bytes beyond `len`
                // are stale leftovers from previous frames and must
                // never influence decoding (e.g. the capability byte
                // a legacy Hello does not carry)
                match b[..len].try_into() {
                    Ok(event) => {
                        if listen_tx.send(ListenEvent::Msg { event, addr }).is_err() {
                            log::warn!(
                                "listen event channel closed, stopping read loop for {addr}"
                            );
                            break;
                        }
                    }
                    Err(e) => {
                        // Skip the malformed/unknown frame and keep
                        // listening. Each `recv` returns exactly one full
                        // frame, so a parse error here can't desync the
                        // stream; the next call gets a fresh, framed
                        // message. This makes the protocol forward-
                        // compatible: a peer running a newer version can
                        // introduce additional event types and old peers
                        // will simply ignore them rather than dropping the
                        // connection.
                        log::debug!("ignoring undecodable event from {addr}: {e}");
                    }
                }
            }
            Err(e) => {
                log::warn!("recv error from {addr}: {e}");
                break;
            }
        }
    }
    conn.close().await;
    // Remove THIS connection's slot, identified by the connection
    // itself (`Arc::ptr_eq`) — never by address alone. A newest-wins
    // reconnect that reuses the same address (peer restart with
    // source-port reuse — the exact Barrier #1043 zombie-restart
    // scenario) may already have replaced the slot: the fresh accept
    // removed the old slot and pushed its own. Removing by address
    // here would then delete the FRESH connection's slot, leaving it
    // registered for inbound reads but invisible to reply() and
    // get_certificate_fingerprint() — lost Pongs/Acks, reconnect
    // churn. The entry may also already be gone entirely (terminate()
    // ran concurrently) — retain tolerates that, never panics.
    let mut conns = conns.lock().await;
    if let Some(index) = conns
        .iter()
        .position(|slot| should_remove_slot(slot, &conn))
    {
        conns.remove(index);
        let _ = listen_tx.send(ListenEvent::Closed(addr));
    }
    log::info!("tls client disconnected {addr:?}");
}

/// Identity-based slot-removal predicate (Task 12 review fix): a
/// read loop may remove only the slot holding ITS OWN connection.
/// Address matching is NOT identity — see the comment in
/// [`read_loop`]. Pure for tests.
fn should_remove_slot(slot: &ListenSlot, exiting_conn: &Arc<TlsServerConn>) -> bool {
    Arc::ptr_eq(&slot.conn, exiting_conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::RejectedAttempts;

    fn slot(addr: &str, fingerprint: &str) -> (SocketAddr, String) {
        (addr.parse().unwrap(), fingerprint.to_owned())
    }

    #[test]
    fn newest_wins_replaces_same_addr_and_same_fingerprint() {
        let slots = vec![
            slot("192.0.2.1:1000", "aa:aa"),
            slot("192.0.2.2:2000", "bb:bb"),
        ];
        // same address (ephemeral-port-less reconnect) is replaced
        assert_eq!(
            stale_slot_indices(&slots, &"192.0.2.1:1000".parse().unwrap(), "cc:cc"),
            vec![0]
        );
        // same fingerprint from a NEW ephemeral port is also replaced —
        // the identity survives the port change
        assert_eq!(
            stale_slot_indices(&slots, &"192.0.2.9:9999".parse().unwrap(), "bb:bb"),
            vec![1]
        );
        // an unrelated peer replaces nothing
        assert!(stale_slot_indices(&slots, &"192.0.2.3:3000".parse().unwrap(), "cc:cc").is_empty());
        // duplicate identity both ways: everything stale goes at once
        assert_eq!(
            stale_slot_indices(&slots, &"192.0.2.1:1000".parse().unwrap(), "bb:bb"),
            vec![0, 1]
        );
    }

    // -- identity-based cleanup (Task 12 review fix) -------------------------

    /// Two distinct, real server-side TLS connections over loopback.
    /// A hand-built stand-in is impossible (private fields); real
    /// handshakes keep the test honest about Arc identity.
    async fn server_conn_for_tests() -> Arc<TlsServerConn> {
        use crate::crypto::{
            Certificate, RejectedAttempts, client_config, generate_fingerprint, server_config,
        };
        use rustls::pki_types::PrivatePkcs8KeyDer;
        use tokio::net::{TcpListener, TcpStream};

        let self_signed = || {
            let rcgen::CertifiedKey { cert, key_pair } =
                rcgen::generate_simple_self_signed(vec!["ignored".to_owned()]).unwrap();
            Certificate {
                certificate: vec![cert.der().to_owned()],
                private_key: PrivatePkcs8KeyDer::from(key_pair.serialize_der()),
            }
        };
        let (server_cert, client_cert) = (self_signed(), self_signed());
        // mutual pinning: the server authorizes the client's
        // fingerprint, the client pins the server's — otherwise the
        // handshake is rejected by design
        let pin = |peer: &Certificate| {
            Arc::new(RwLock::new(HashMap::from([(
                generate_fingerprint(peer.certificate[0].as_ref()),
                "test".to_owned(),
            )])))
        };
        let rejected: RejectedAttempts = Default::default();
        let server_tls =
            server_config(&server_cert, pin(&client_cert), rejected).expect("server config");
        let (client_tls, _) =
            client_config(&client_cert, pin(&server_cert)).expect("client config");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client_stream, server_stream) = tokio::join!(TcpStream::connect(addr), async {
            listener.accept().await.unwrap().0
        });
        let (_, server) = tokio::join!(
            crate::transport::dial(client_stream.unwrap(), client_tls),
            crate::transport::accept(server_stream, server_tls)
        );
        Arc::new(server.expect("handshake"))
    }

    /// THE reviewed scenario: a reconnect reuses the SAME address (peer
    /// restart with source-port reuse). The fresh accept already
    /// replaced the old slot (newest-wins) and pushed its own; the OLD
    /// read loop then wakes on the closed transport and runs its exit
    /// cleanup. The cleanup must remove ONLY the slot holding the old
    /// connection — the fresh slot must survive, or reply() and
    /// get_certificate_fingerprint() would find nothing (lost
    /// Pongs/Acks → reconnect churn: the feature recreating the
    /// symptom it fixes).
    #[tokio::test]
    async fn old_read_loop_cleanup_never_removes_a_fresh_same_addr_slot() {
        let old_conn = server_conn_for_tests().await;
        let fresh_conn = server_conn_for_tests().await;
        assert!(
            !Arc::ptr_eq(&old_conn, &fresh_conn),
            "the two handshakes must yield distinct connections"
        );

        let addr: SocketAddr = "192.0.2.7:4242".parse().unwrap();
        // state after the fresh newest-wins accept: the old slot was
        // removed and the fresh one pushed, same address, same fingerprint
        let mut slots = vec![
            ListenSlot {
                addr,
                fingerprint: "aa:aa".to_owned(),
                conn: fresh_conn.clone(),
            },
            ListenSlot {
                addr,
                fingerprint: "aa:aa".to_owned(),
                conn: old_conn.clone(),
            },
        ];

        // the OLD read loop exits: identity-based cleanup
        slots.retain(|slot| !should_remove_slot(slot, &old_conn));
        assert_eq!(slots.len(), 1, "exactly one slot must survive");
        assert!(
            Arc::ptr_eq(&slots[0].conn, &fresh_conn),
            "the FRESH slot must survive the old read loop's cleanup"
        );
        // and the fresh read loop's own cleanup removes it (symmetry)
        slots.retain(|slot| !should_remove_slot(slot, &fresh_conn));
        assert!(slots.is_empty());
    }

    /// The predicate is identity, not equality of address or
    /// fingerprint: two distinct connections at the same address must
    /// never remove each other.
    #[tokio::test]
    async fn removal_predicate_is_arc_identity() {
        let a = server_conn_for_tests().await;
        let b = server_conn_for_tests().await;
        let slot = ListenSlot {
            addr: "192.0.2.7:4242".parse().unwrap(),
            fingerprint: "aa:aa".to_owned(),
            conn: a.clone(),
        };
        assert!(
            should_remove_slot(&slot, &a),
            "a slot is its own connection"
        );
        assert!(
            !should_remove_slot(&slot, &b),
            "a distinct connection at the same address must not match"
        );
    }

    #[tokio::test]
    async fn rejected_fingerprint_is_surfaced_once() {
        let (listen_tx, mut listen_rx) = channel();
        let attempts: RejectedAttempts = Default::default();
        attempts.lock().unwrap().push_back("aa:bb".to_owned());
        let addr: SocketAddr = "192.0.2.1:4242".parse().unwrap();

        assert!(surface_rejected(addr, &attempts, &listen_tx));
        match listen_rx.recv().await {
            Some(ListenEvent::Rejected { fingerprint }) => assert_eq!(fingerprint, "aa:bb"),
            other => panic!("expected Rejected event, got {other:?}"),
        }
        // the fingerprint was consumed from the queue
        assert!(attempts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_rejected_fingerprint_is_quiet() {
        let (listen_tx, mut listen_rx) = channel();
        let attempts: RejectedAttempts = Default::default();
        let addr: SocketAddr = "192.0.2.1:4242".parse().unwrap();

        // no client certificate was rejected => nothing is surfaced
        assert!(!surface_rejected(addr, &attempts, &listen_tx));
        drop(listen_tx);
        assert!(listen_rx.recv().await.is_none());
    }
}
