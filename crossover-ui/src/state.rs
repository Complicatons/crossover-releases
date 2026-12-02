//! Pure UI state + event reducer.
//!
//! [`reduce`] consumes every [`FrontendEvent`] from the daemon and
//! folds it into [`UiState`]. It is deliberately free of I/O and of
//! any egui dependencies so it stays unit-testable (and thread-agnostic).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};

use lan_mouse_ipc::{
    ClientConfig, ClientHandle, ClientState, FrontendEvent, Position, Status, TransferDirection,
};

/// Visual state of a peer's live dot — a two-layer model:
///
/// * **link** (`state.alive`): the peer is answering — reachable.
/// * **control** (`state.peer_input_ready`): the peer's input emulation
///   is enabled — input can actually be delivered.
///
/// A peer that is reachable but not ready is AMBER, never red: input
/// sharing that demonstrably works must never render as "unreachable".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dot {
    /// reachable, input ready and active — events are flowing.
    Green,
    /// reachable but not active, or reachable while the peer's input
    /// emulation is off ("input unavailable on peer").
    Amber,
    /// Authenticated incoming link without an outbound input-ready path.
    Incoming,
    /// genuinely unreachable (link down: no inbound frames in the
    /// silence window).
    Red,
    /// No usable address yet (resolving / no known ips).
    Gray,
}

/// One configured remote machine.
#[derive(Debug, Clone)]
pub struct Peer {
    pub handle: ClientHandle,
    pub config: ClientConfig,
    pub state: ClientState,
}

impl Peer {
    /// Which dot to draw for this peer, derived from [`ClientState`].
    ///
    /// Layered: link first (red only when genuinely unreachable), then
    /// control (amber when the peer's input emulation is off), then the
    /// active state.
    pub fn dot(&self) -> Dot {
        let s = &self.state;
        if s.incoming_connected && !(s.alive && s.peer_input_ready && s.active) {
            return Dot::Incoming;
        }
        if !s.alive {
            // still resolving / no addresses known yet -> gray, red once
            // we had an address and lost it
            if s.resolving || (s.ips.is_empty() && s.dns_ips.is_empty() && s.active_addr.is_none())
            {
                return Dot::Gray;
            }
            return Dot::Red;
        }
        // reachable: amber when input cannot be delivered to the peer
        // or the peer is configured but not active
        if !s.peer_input_ready || !s.active {
            return Dot::Amber;
        }
        Dot::Green
    }

    /// Human label for the peer (hostname, else first ip, else handle).
    pub fn label(&self) -> String {
        if let Some(hostname) = self.config.hostname.as_deref() {
            if !hostname.is_empty() {
                return hostname.to_owned();
            }
        }
        if let Some(addr) = self.state.active_addr {
            return addr.ip().to_string();
        }
        if let Some(ip) = self
            .config
            .fix_ips
            .first()
            .copied()
            .or_else(|| self.state.dns_ips.first().copied())
        {
            return ip.to_string();
        }
        format!("client {}", self.handle)
    }

    /// Truthful two-layer status words: link ("reachable" /
    /// "unreachable") plus control ("input ready" / "input unavailable
    /// on peer") plus the active state.
    pub fn status_text(&self) -> String {
        let s = &self.state;
        if self.dot() == Dot::Incoming {
            return "Incoming connection from this device".to_owned();
        }
        let mut parts = Vec::new();
        if s.resolving {
            parts.push("resolving dns".to_owned());
        }
        // link layer: truthful reachability
        parts.push(if s.alive { "reachable" } else { "unreachable" }.to_owned());
        // control layer: independent of the link
        if s.alive {
            if s.peer_input_ready {
                parts.push("input ready".to_owned());
            } else {
                parts.push("input unavailable on peer".to_owned());
            }
            parts.push(if s.active { "active" } else { "inactive" }.to_owned());
        }
        parts.join(" · ")
    }

    /// The peer advertised the remote-lock capability bit (bit 2 —
    /// `lan_mouse_proto::CAP_REMOTE_LOCK`, mirrored here because the
    /// UI crate does not depend on the protocol crate) in its `Hello`
    /// handshake. The "Lock device" button is only offered for peers
    /// with the bit; legacy peers get an explanatory caption instead.
    pub fn supports_remote_lock(&self) -> bool {
        self.state.peer_capabilities & PEER_CAP_REMOTE_LOCK != 0
    }

    pub fn supports_file_transfer(&self) -> bool {
        self.state.peer_capabilities & PEER_CAP_FILE_TRANSFER != 0
    }

    pub fn ip_address(&self) -> Option<IpAddr> {
        self.state.active_addr.map(|addr| addr.ip()).or_else(|| {
            self.config
                .fix_ips
                .first()
                .or_else(|| self.state.dns_ips.first())
                .copied()
        })
    }

    pub fn endpoint(&self) -> Option<String> {
        self.state
            .active_addr
            .or_else(|| {
                self.ip_address()
                    .map(|ip| SocketAddr::new(ip, self.config.port))
            })
            .map(|addr| addr.to_string())
    }
}

/// Capability bit 2 (`lan_mouse_proto::CAP_REMOTE_LOCK`): the peer can
/// execute a remote lock. Kept in sync with the protocol crate.
const PEER_CAP_REMOTE_LOCK: u8 = 1 << 2;
const PEER_CAP_FILE_TRANSFER: u8 = 1 << 1;

/// One file transfer shown in the Transfers section.
#[derive(Debug, Clone)]
pub struct TransferRow {
    pub id: u32,
    pub name: String,
    /// file size in bytes (falls back to the last reported total)
    pub size: u64,
    /// bytes transferred so far
    pub done: u64,
    pub direction: TransferDirection,
    /// display label of the remote peer
    pub peer: String,
    /// set when the transfer failed
    pub failed: Option<String>,
    /// set when an inbound transfer was delivered (local path)
    pub path: Option<String>,
}

impl TransferRow {
    /// completion fraction clamped to 0.0..1.0 (a resume rewind can
    /// transiently report fewer bytes than before)
    pub fn fraction(&self) -> f32 {
        if self.size == 0 {
            return 1.0;
        }
        ((self.done as f32 / self.size as f32) as f64).clamp(0.0, 1.0) as f32
    }

    /// short human size, e.g. "43.2 MB"
    pub fn size_text(&self) -> String {
        format_size(self.size)
    }

    pub fn done_text(&self) -> String {
        format_size(self.done)
    }
}

/// Human-readable byte size (decimal units, like most file managers).
fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Reason the UI is (dis)connected from the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonLink {
    /// Not yet connected; `true` once we spawned a daemon ourselves.
    Starting { spawned_daemon: bool },
    /// Connected to the daemon.
    Connected,
    /// Connection lost, reconnecting in the background.
    Reconnecting,
    /// A manual stop succeeded. Reopen the app to bring the service back.
    Stopped,
}

/// Everything the UI renders, folded from daemon events.
#[derive(Debug)]
pub struct UiState {
    /// peers keyed by handle, ordered by handle for stable rendering
    pub peers: BTreeMap<ClientHandle, Peer>,
    /// current listen port of the daemon
    pub port: u16,
    /// failure reason when the daemon could not bind the listen port
    pub port_error: Option<String>,
    /// input capture backend status
    pub capture: Status,
    /// input emulation backend status
    pub emulation: Status,
    /// authorized fingerprints (fingerprint -> description)
    pub authorized: HashMap<String, String>,
    /// fingerprint of this device's public key
    pub own_fingerprint: Option<String>,
    /// fingerprints of devices awaiting approval
    pub pending_approvals: Vec<String>,
    /// most recent daemon error; shown as a prominent banner
    pub last_error: Option<String>,
    /// transient event notices (device connected/entered/disconnected)
    pub notices: VecDeque<String>,
    /// the screen edge a device currently occupies, if any
    pub active_screen: Option<ActiveScreen>,
    /// file transfers (beam), newest last, capped
    pub transfers: Vec<TransferRow>,
    /// link status between UI and daemon
    pub link: DaemonLink,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            peers: Default::default(),
            port: lan_mouse_ipc::DEFAULT_PORT,
            port_error: None,
            capture: Status::Disabled,
            emulation: Status::Disabled,
            authorized: Default::default(),
            own_fingerprint: None,
            pending_approvals: Default::default(),
            last_error: None,
            notices: Default::default(),
            active_screen: None,
            transfers: Default::default(),
            link: DaemonLink::Starting {
                spawned_daemon: false,
            },
        }
    }
}

/// A device currently sharing our screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveScreen {
    pub fingerprint: String,
    pub addr: SocketAddr,
    pub pos: Position,
}

/// Transient notices capacity.
const NOTICE_CAP: usize = 4;

/// Fold a daemon event into the UI state.
///
/// Pure: no I/O, no logging, no panic paths — unknown handles and
/// malformed data are contained.
pub fn reduce(state: &mut UiState, ev: FrontendEvent) {
    match ev {
        FrontendEvent::Created(handle, config, client) => {
            state.peers.insert(
                handle,
                Peer {
                    handle,
                    config,
                    state: client,
                },
            );
        }
        FrontendEvent::State(handle, config, client) => {
            if let Some(peer) = state.peers.get_mut(&handle) {
                peer.config = config;
                peer.state = client;
            } else {
                state.peers.insert(
                    handle,
                    Peer {
                        handle,
                        config,
                        state: client,
                    },
                );
            }
        }
        FrontendEvent::NoSuchClient(_) => {
            // daemon and UI disagree transiently; the next Enumerate
            // will reconcile. Nothing sane to render here.
        }
        FrontendEvent::Deleted(handle) => {
            state.peers.remove(&handle);
        }
        FrontendEvent::PortChanged(port, failure) => {
            state.port = port;
            state.port_error = failure;
        }
        FrontendEvent::Enumerate(clients) => {
            state.peers = clients
                .into_iter()
                .map(|(handle, config, client)| {
                    (
                        handle,
                        Peer {
                            handle,
                            config,
                            state: client,
                        },
                    )
                })
                .collect();
        }
        FrontendEvent::Error(err) => {
            // Keep the most recent error — it is rendered as a banner.
            // Cap the length so a hostile/malformed daemon cannot blow
            // up the UI with a giant string.
            state.last_error = Some(truncate(&err, 512));
            push_notice(state, format!("error: {err}"));
        }
        FrontendEvent::CaptureStatus(status) => state.capture = status,
        FrontendEvent::EmulationStatus(status) => state.emulation = status,
        FrontendEvent::AuthorizedUpdated(keys) => {
            // Anything that was awaiting approval but is now authorized
            // resolves its pairing banner.
            state.pending_approvals.retain(|fp| !keys.contains_key(fp));
            state.authorized = keys;
        }
        FrontendEvent::PublicKeyFingerprint(fp) => {
            state.own_fingerprint = Some(fp);
        }
        FrontendEvent::ConnectionAttempt { fingerprint } => {
            if !state.pending_approvals.contains(&fingerprint) {
                state.pending_approvals.push(fingerprint);
            }
        }
        FrontendEvent::DeviceConnected {
            fingerprint: _,
            addr,
        } => {
            push_notice(state, format!("device connected: {addr}"));
        }
        FrontendEvent::DeviceEntered {
            fingerprint,
            addr,
            pos,
        } => {
            state.active_screen = Some(ActiveScreen {
                fingerprint,
                addr,
                pos,
            });
            push_notice(state, format!("device entered screen at {pos}: {addr}"));
        }
        FrontendEvent::IncomingDisconnected(addr) => {
            if let Some(active) = &state.active_screen {
                if active.addr == addr {
                    state.active_screen = None;
                }
            }
            push_notice(state, format!("{addr} disconnected"));
        }
        FrontendEvent::TransferStarted {
            id,
            name,
            size,
            direction,
            peer,
        } => {
            // a repeated Started for an active id (should not happen)
            // replaces the row instead of duplicating it
            state.transfers.retain(|row| row.id != id);
            state.transfers.push(TransferRow {
                id,
                name,
                size,
                done: 0,
                direction,
                peer,
                failed: None,
                path: None,
            });
            prune_transfers(state);
        }
        FrontendEvent::TransferProgress { id, done, total } => {
            if let Some(row) = state.transfers.iter_mut().find(|row| row.id == id) {
                row.done = done;
                row.size = row.size.max(total);
            }
        }
        FrontendEvent::TransferFinished { id, path } => {
            if let Some(row) = state.transfers.iter_mut().find(|row| row.id == id) {
                row.done = row.size;
                row.path = Some(path);
            }
        }
        FrontendEvent::TransferFailed { id, reason } => {
            if let Some(row) = state.transfers.iter_mut().find(|row| row.id == id) {
                row.failed = Some(truncate(&reason, 128));
            }
        }
    }
}

/// Transient transfer rows are capped: finished and failed rows are
/// pruned oldest-first; if everything is still in flight, the oldest
/// row goes (the daemon refuses new transfers beyond its own cap
/// anyway, so in practice this never triggers).
const TRANSFER_ROWS_CAP: usize = 8;

fn prune_transfers(state: &mut UiState) {
    while state.transfers.len() > TRANSFER_ROWS_CAP {
        let prune_index = state
            .transfers
            .iter()
            .position(|row| row.failed.is_some() || row.path.is_some())
            .unwrap_or(0);
        state.transfers.remove(prune_index);
    }
}

/// Transient notice, newest last, capped so the UI cannot fill up
/// forever on a noisy daemon.
fn push_notice(state: &mut UiState, msg: String) {
    let msg = truncate(&msg, 256);
    state.notices.push_back(msg);
    while state.notices.len() > NOTICE_CAP {
        state.notices.pop_front();
    }
}

/// Clip a string to `max` bytes on a char boundary (no panics).
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn cfg() -> ClientConfig {
        ClientConfig::default()
    }

    fn state_handle() -> ClientHandle {
        42
    }

    fn active_alive_state() -> ClientState {
        ClientState {
            active: true,
            alive: true,
            peer_input_ready: true,
            ..Default::default()
        }
    }

    #[test]
    fn state_active_gives_green_dot() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::State(state_handle(), cfg(), active_alive_state()),
        );
        let peer = s.peers.get(&state_handle()).expect("peer inserted");
        assert_eq!(peer.dot(), Dot::Green);
    }

    /// THE user-reported regression: link up + sharing working, but the
    /// peer's control flag was false → the UI must render AMBER
    /// ("reachable, input unavailable on peer"), never red
    /// "unreachable".
    #[test]
    fn reachable_but_not_ready_is_amber_never_red() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::State(
                state_handle(),
                cfg(),
                ClientState {
                    active: true,
                    alive: true,
                    peer_input_ready: false,
                    ..Default::default()
                },
            ),
        );
        let peer = s.peers.get(&state_handle()).expect("peer inserted");
        assert_eq!(peer.dot(), Dot::Amber, "link up must never be red");
        // the wording must be the control layer, not "unreachable"
        let text = peer.status_text();
        assert!(text.contains("reachable"));
        assert!(text.contains("input unavailable on peer"));
        assert!(!text.split('·').any(|p| p.trim() == "unreachable"));
    }

    /// link down (no inbound frames in the silence window) is the only
    /// red case.
    #[test]
    fn link_down_is_red() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::State(
                state_handle(),
                cfg(),
                ClientState {
                    active: false,
                    alive: false,
                    peer_input_ready: true,
                    ips: std::iter::once(IpAddr::V4(Ipv4Addr::LOCALHOST)).collect(),
                    ..Default::default()
                },
            ),
        );
        let peer = s.peers.get(&state_handle()).expect("peer inserted");
        assert_eq!(peer.dot(), Dot::Red);
    }

    /// a State event that flips ONLY the control layer must re-render
    /// the peer as amber "input unavailable on peer" — pins the
    /// propagation path (the daemon re-broadcasts on control drift).
    #[test]
    fn control_flip_rerenders_as_not_ready() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::State(state_handle(), cfg(), active_alive_state()),
        );
        assert_eq!(s.peers[&state_handle()].dot(), Dot::Green);
        // control flips off while link/active stay constant
        reduce(
            &mut s,
            FrontendEvent::State(
                state_handle(),
                cfg(),
                ClientState {
                    active: true,
                    alive: true,
                    peer_input_ready: false,
                    ..Default::default()
                },
            ),
        );
        let peer = s.peers.get(&state_handle()).expect("peer updated");
        assert_eq!(peer.dot(), Dot::Amber);
        assert!(peer.status_text().contains("input unavailable on peer"));
        // and back
        reduce(
            &mut s,
            FrontendEvent::State(state_handle(), cfg(), active_alive_state()),
        );
        assert_eq!(s.peers[&state_handle()].dot(), Dot::Green);
    }

    #[test]
    fn state_not_alive_gives_red_or_gray_dot() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::State(
                state_handle(),
                cfg(),
                ClientState {
                    active: false,
                    alive: false,
                    resolving: true,
                    ..Default::default()
                },
            ),
        );
        let peer = s.peers.get(&state_handle()).expect("peer inserted");
        assert_eq!(peer.dot(), Dot::Gray);

        reduce(
            &mut s,
            FrontendEvent::State(
                state_handle(),
                cfg(),
                ClientState {
                    active: false,
                    alive: false,
                    resolving: false,
                    ips: std::iter::once(IpAddr::V4(Ipv4Addr::LOCALHOST)).collect(),
                    ..Default::default()
                },
            ),
        );
        let peer = s.peers.get(&state_handle()).expect("peer updated");
        assert_eq!(peer.dot(), Dot::Red);
    }

    #[test]
    fn connection_attempt_shows_pending_approval_banner() {
        let mut s = UiState::default();
        let fp = "AA:BB".to_owned();
        reduce(
            &mut s,
            FrontendEvent::ConnectionAttempt {
                fingerprint: fp.clone(),
            },
        );
        assert!(
            s.pending_approvals.contains(&fp),
            "connection attempt must surface as a pending approval"
        );
        // no duplicates on repeated attempts
        reduce(
            &mut s,
            FrontendEvent::ConnectionAttempt {
                fingerprint: fp.clone(),
            },
        );
        assert_eq!(s.pending_approvals.iter().filter(|f| **f == fp).count(), 1);
    }

    #[test]
    fn approval_clears_pending_and_registers_authorized() {
        let mut s = UiState::default();
        let fp = "AA:BB".to_owned();
        reduce(
            &mut s,
            FrontendEvent::ConnectionAttempt {
                fingerprint: fp.clone(),
            },
        );
        let mut authorized = HashMap::new();
        authorized.insert(fp.clone(), "approved via UI".to_owned());
        reduce(&mut s, FrontendEvent::AuthorizedUpdated(authorized));
        assert!(s.pending_approvals.is_empty(), "approved fp must clear");
        assert_eq!(
            s.authorized.get(&fp).map(String::as_str),
            Some("approved via UI")
        );
    }

    #[test]
    fn deleted_removes_row() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::Created(state_handle(), cfg(), active_alive_state()),
        );
        reduce(&mut s, FrontendEvent::Deleted(state_handle()));
        assert!(
            !s.peers.contains_key(&state_handle()),
            "deleted peer must be gone"
        );
    }

    #[test]
    fn enumerate_replaces_peer_list() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::Created(state_handle(), cfg(), active_alive_state()),
        );
        reduce(
            &mut s,
            FrontendEvent::Enumerate(vec![(
                7,
                cfg(),
                ClientState {
                    active: false,
                    alive: true,
                    ..Default::default()
                },
            )]),
        );
        assert!(!s.peers.contains_key(&state_handle()));
        assert_eq!(s.peers.len(), 1);
        assert_eq!(s.peers.get(&7).expect("peer 7").dot(), Dot::Amber);
    }

    #[test]
    fn error_is_prominent() {
        let mut s = UiState::default();
        reduce(&mut s, FrontendEvent::Error("boom".to_owned()));
        assert_eq!(s.last_error.as_deref(), Some("boom"));
    }

    #[test]
    fn port_changed_updates_port_and_error() {
        let mut s = UiState::default();
        reduce(&mut s, FrontendEvent::PortChanged(4242, None));
        assert_eq!(s.port, 4242);
        assert!(s.port_error.is_none());
        reduce(
            &mut s,
            FrontendEvent::PortChanged(4242, Some("port 4242 held by sshd".to_owned())),
        );
        assert_eq!(
            s.port_error.as_deref(),
            Some("port 4242 held by sshd"),
            "port bind failures must be named"
        );
        reduce(&mut s, FrontendEvent::PortChanged(4243, None));
        assert_eq!(s.port, 4243);
        assert!(
            s.port_error.is_none(),
            "successful port change must clear the error"
        );
    }

    #[test]
    fn device_entered_tracks_live_screen() {
        let mut s = UiState::default();
        let addr: SocketAddr = "192.168.1.5:4242".parse().expect("parse addr");
        reduce(
            &mut s,
            FrontendEvent::DeviceEntered {
                fingerprint: "FP".to_owned(),
                addr,
                pos: Position::Left,
            },
        );
        assert_eq!(
            s.active_screen,
            Some(ActiveScreen {
                fingerprint: "FP".to_owned(),
                addr,
                pos: Position::Left,
            })
        );
        reduce(&mut s, FrontendEvent::IncomingDisconnected(addr));
        assert!(s.active_screen.is_none(), "disconnect ends live screen");
    }

    #[test]
    fn status_events_set_backend_status() {
        let mut s = UiState::default();
        reduce(&mut s, FrontendEvent::CaptureStatus(Status::Enabled));
        reduce(&mut s, FrontendEvent::EmulationStatus(Status::Disabled));
        assert_eq!(s.capture, Status::Enabled);
        assert_eq!(s.emulation, Status::Disabled);
    }

    /// The "Reload session" chip sequence: the daemon tears both
    /// backends down (both chips flip to Disabled) and rebuilds them
    /// (both back to Enabled). The chips must end Enabled after a
    /// reload, and must never end up BOTH disabled while the daemon is
    /// connected unless a reload is in progress.
    #[test]
    fn reload_session_chips_cycle_through_disabled_then_enabled() {
        let mut s = UiState::default();
        // healthy before the reload
        reduce(&mut s, FrontendEvent::CaptureStatus(Status::Enabled));
        reduce(&mut s, FrontendEvent::EmulationStatus(Status::Enabled));
        // the reload tears both backends down
        reduce(&mut s, FrontendEvent::CaptureStatus(Status::Disabled));
        reduce(&mut s, FrontendEvent::EmulationStatus(Status::Disabled));
        assert_eq!(s.capture, Status::Disabled);
        assert_eq!(s.emulation, Status::Disabled);
        // ... and rebuilds them
        reduce(&mut s, FrontendEvent::EmulationStatus(Status::Enabled));
        reduce(&mut s, FrontendEvent::CaptureStatus(Status::Enabled));
        assert_eq!(s.capture, Status::Enabled);
        assert_eq!(s.emulation, Status::Enabled);
    }

    #[test]
    fn fingerprint_event_sets_own_fingerprint() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::PublicKeyFingerprint("AB:CD".to_owned()),
        );
        assert_eq!(s.own_fingerprint.as_deref(), Some("AB:CD"));
    }

    // -- file transfers -----------------------------------------------------

    const TRANSFER_ID: u32 = 7;

    fn transfer_started(direction: TransferDirection) -> FrontendEvent {
        FrontendEvent::TransferStarted {
            id: TRANSFER_ID,
            name: "report.pdf".to_owned(),
            size: 1_000,
            direction,
            peer: "laptop".to_owned(),
        }
    }

    #[test]
    fn transfer_started_adds_row() {
        let mut s = UiState::default();
        reduce(&mut s, transfer_started(TransferDirection::Receive));
        let row = &s.transfers[0];
        assert_eq!(row.name, "report.pdf");
        assert_eq!(row.peer, "laptop");
        assert_eq!(row.direction, TransferDirection::Receive);
        assert_eq!(row.done, 0);
        assert!(row.failed.is_none() && row.path.is_none());
    }

    #[test]
    fn transfer_progress_and_finish_flow() {
        let mut s = UiState::default();
        reduce(&mut s, transfer_started(TransferDirection::Send));
        reduce(
            &mut s,
            FrontendEvent::TransferProgress {
                id: TRANSFER_ID,
                done: 500,
                total: 1_000,
            },
        );
        assert_eq!(s.transfers[0].done, 500);
        assert!((s.transfers[0].fraction() - 0.5).abs() < 1e-6);
        reduce(
            &mut s,
            FrontendEvent::TransferFinished {
                id: TRANSFER_ID,
                path: "/home/u/Downloads/crossover/report.pdf".to_owned(),
            },
        );
        let row = &s.transfers[0];
        assert_eq!(row.done, row.size, "finished row is complete");
        assert!(row.path.is_some());
    }

    #[test]
    fn transfer_failure_is_recorded_on_the_row() {
        let mut s = UiState::default();
        reduce(&mut s, transfer_started(TransferDirection::Receive));
        reduce(
            &mut s,
            FrontendEvent::TransferFailed {
                id: TRANSFER_ID,
                reason: "CRC mismatch".to_owned(),
            },
        );
        assert_eq!(s.transfers[0].failed.as_deref(), Some("CRC mismatch"));
    }

    /// Progress for an unknown transfer id is contained (no panic, no
    /// phantom row).
    #[test]
    fn transfer_progress_for_unknown_id_is_contained() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::TransferProgress {
                id: 999,
                done: 10,
                total: 100,
            },
        );
        assert!(s.transfers.is_empty());
    }

    /// Rows are capped: the oldest finished/failed rows go first.
    #[test]
    fn transfer_rows_are_capped() {
        let mut s = UiState::default();
        for id in 0..(TRANSFER_ROWS_CAP as u32 + 2) {
            reduce(
                &mut s,
                FrontendEvent::TransferStarted {
                    id,
                    name: format!("f{id}"),
                    size: 10,
                    direction: TransferDirection::Send,
                    peer: "p".to_owned(),
                },
            );
        }
        assert_eq!(s.transfers.len(), TRANSFER_ROWS_CAP);
        // everything still in flight: the oldest rows were dropped
        assert!(!s.transfers.iter().any(|row| row.id == 0));
        assert!(
            s.transfers
                .iter()
                .any(|row| row.id == TRANSFER_ROWS_CAP as u32 + 1)
        );
        // finishing one frees a slot on the next prune
        reduce(
            &mut s,
            FrontendEvent::TransferFailed {
                id: TRANSFER_ROWS_CAP as u32 + 1,
                reason: "x".to_owned(),
            },
        );
        reduce(
            &mut s,
            FrontendEvent::TransferStarted {
                id: 99,
                name: "late".to_owned(),
                size: 10,
                direction: TransferDirection::Send,
                peer: "p".to_owned(),
            },
        );
        assert_eq!(s.transfers.len(), TRANSFER_ROWS_CAP);
        assert!(
            !s.transfers
                .iter()
                .any(|row| row.id == TRANSFER_ROWS_CAP as u32 + 1)
        );
        assert!(s.transfers.iter().any(|row| row.id == 99));
    }

    #[test]
    fn format_size_is_human() {
        assert_eq!(super::format_size(500), "500 B");
        assert_eq!(super::format_size(20_000_000), "20.0 MB");
    }

    // -- remote lock ---------------------------------------------------------

    /// The "Lock device" gating: only a peer whose Hello advertised
    /// the remote-lock capability bit (bit 2) offers the button;
    /// legacy peers (capabilities 0) or peers with only other bits do
    /// not.
    #[test]
    fn remote_lock_requires_peer_capability_bit() {
        let mut s = UiState::default();
        reduce(
            &mut s,
            FrontendEvent::Created(state_handle(), cfg(), active_alive_state()),
        );
        // no capabilities yet (Hello pending or legacy): locked out
        assert!(!s.peers[&state_handle()].supports_remote_lock());
        // some other capability only: still locked out
        reduce(
            &mut s,
            FrontendEvent::State(
                state_handle(),
                cfg(),
                ClientState {
                    peer_capabilities: 0b0000_0010,
                    ..active_alive_state()
                },
            ),
        );
        assert!(!s.peers[&state_handle()].supports_remote_lock());
        // bit 2 advertised: lock offered
        reduce(
            &mut s,
            FrontendEvent::State(
                state_handle(),
                cfg(),
                ClientState {
                    peer_capabilities: 0b0000_0100,
                    ..active_alive_state()
                },
            ),
        );
        assert!(s.peers[&state_handle()].supports_remote_lock());
    }
}
