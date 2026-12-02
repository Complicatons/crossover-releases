use std::{
    collections::{HashMap, HashSet},
    env::VarError,
    fmt::Display,
    io,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};
use thiserror::Error;

#[cfg(unix)]
use std::{
    env,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

mod connect;
mod connect_async;
mod listen;

pub use connect::{FrontendEventReader, FrontendRequestWriter, connect, try_connect};
pub use connect_async::{AsyncFrontendEventReader, AsyncFrontendRequestWriter, connect_async};
pub use listen::AsyncFrontendListener;

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error(transparent)]
    SocketPath(#[from] SocketPathError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("connection timed out")]
    Timeout,
}

#[derive(Debug, Error)]
pub enum IpcListenerCreationError {
    #[error("could not determine socket-path: `{0}`")]
    SocketPath(#[from] SocketPathError),
    #[error("service already running!")]
    AlreadyRunning,
    #[error("failed to bind lan-mouse socket: `{0}`")]
    Bind(io::Error),
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io error occured: `{0}`")]
    Io(#[from] io::Error),
    #[error("invalid json: `{0}`")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Listen(#[from] IpcListenerCreationError),
}

pub const DEFAULT_PORT: u16 = 4242;

#[derive(Debug, Default, Eq, Hash, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Position::Right,
            Position::Right => Position::Left,
            Position::Top => Position::Bottom,
            Position::Bottom => Position::Top,
        }
    }
}

#[derive(Debug, Error)]
#[error("not a valid position: {pos}")]
pub struct PositionParseError {
    pos: String,
}

impl FromStr for Position {
    type Err = PositionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            _ => Err(PositionParseError { pos: s.into() }),
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Position::Left => "left",
                Position::Right => "right",
                Position::Top => "top",
                Position::Bottom => "bottom",
            }
        )
    }
}

impl TryFrom<&str> for Position {
    type Error = ();

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "left" => Ok(Position::Left),
            "right" => Ok(Position::Right),
            "top" => Ok(Position::Top),
            "bottom" => Ok(Position::Bottom),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// hostname of this client
    pub hostname: Option<String>,
    /// fix ips, determined by the user
    pub fix_ips: Vec<IpAddr>,
    /// both active_addr and addrs can be None / empty so port needs to be stored seperately
    pub port: u16,
    /// position of a client on screen
    pub pos: Position,
    /// enter hook
    pub cmd: Option<String>,
    /// leave hook
    pub leave_cmd: Option<String>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            hostname: Default::default(),
            fix_ips: Default::default(),
            pos: Default::default(),
            cmd: None,
            leave_cmd: None,
        }
    }
}

impl ClientConfig {
    /// Match a device draft even when fixed addresses were reloaded in a different order.
    pub fn same_device_config(&self, other: &Self) -> bool {
        self.hostname == other.hostname
            && self.port == other.port
            && self.pos == other.pos
            && self.cmd == other.cmd
            && self.leave_cmd == other.leave_cmd
            && self.fix_ips.len() == other.fix_ips.len()
            && self.fix_ips.iter().all(|ip| other.fix_ips.contains(ip))
    }
}

pub type ClientHandle = u64;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ClientState {
    /// events should be sent to and received from the client
    pub active: bool,
    /// `active` address of the client, used to send data to.
    /// This should generally be the socket address where data
    /// was last received from.
    pub active_addr: Option<SocketAddr>,
    /// LINK layer: the peer is answering (inbound frames arriving
    /// within the silence window). Unreachable = `false`.
    pub alive: bool,
    /// This device has an authenticated incoming link from this peer.
    #[serde(default)]
    pub incoming_connected: bool,
    /// CONTROL layer: the peer's input emulation is enabled, so input
    /// can actually be delivered. Independent of `alive`: a peer can
    /// answer pings while its emulation backend is off.
    #[serde(default = "default_true")]
    pub peer_input_ready: bool,
    /// ips from dns
    pub dns_ips: Vec<IpAddr>,
    /// all ip addresses associated with a particular client
    /// e.g. Laptops usually have at least an ethernet and a wifi port
    /// which have different ip addresses
    pub ips: HashSet<IpAddr>,
    /// dns resolving in progress
    pub resolving: bool,
    /// Peer's build short commit hash from the [`Hello`] proto
    /// event. `None` means we haven't received a Hello yet — either
    /// the connection is fresh, or the peer is on an older build
    /// that predates the Hello event. The frontend uses this to
    /// soft-warn on version mismatch.
    pub peer_commit: Option<[u8; 8]>,
    /// Capability bitmask advertised by the peer in its `Hello`
    /// event (bit 0 = clipboard sync). `0` means the peer is either
    /// legacy (no capability byte) or has no features enabled — such
    /// a peer never receives the corresponding events.
    #[serde(default)]
    pub peer_capabilities: u8,
}

/// serde default for [`ClientState::peer_input_ready`] — optimistic so a
/// mixed old-daemon/new-frontend pair does not show a bogus "not ready".
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrontendEvent {
    /// a client was created
    Created(ClientHandle, ClientConfig, ClientState),
    /// no such client
    NoSuchClient(ClientHandle),
    /// state changed
    State(ClientHandle, ClientConfig, ClientState),
    /// the client was deleted
    Deleted(ClientHandle),
    /// new port, reason of failure (if failed)
    PortChanged(u16, Option<String>),
    /// list of all clients, used for initial state synchronization
    Enumerate(Vec<(ClientHandle, ClientConfig, ClientState)>),
    /// an error occured
    Error(String),
    /// capture status
    CaptureStatus(Status),
    /// emulation status
    EmulationStatus(Status),
    /// authorized public key fingerprints have been updated
    AuthorizedUpdated(HashMap<String, String>),
    /// public key fingerprint of this device
    PublicKeyFingerprint(String),
    /// new device connected
    DeviceConnected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// incoming device entered the screen
    DeviceEntered {
        fingerprint: String,
        addr: SocketAddr,
        pos: Position,
    },
    /// incoming disconnected
    IncomingDisconnected(SocketAddr),
    /// failed connection attempt (approval for fingerprint required)
    ConnectionAttempt { fingerprint: String },
    /// a file transfer started (outbound send accepted or inbound
    /// offer auto-accepted into `~/Downloads/crossover/`)
    TransferStarted {
        /// unique id of the transfer
        id: u32,
        /// file name
        name: String,
        /// file size in bytes
        size: u64,
        /// direction of the transfer
        direction: TransferDirection,
        /// display label of the remote peer (hostname or address)
        peer: String,
    },
    /// transfer progress; emitted at most every 250 ms per transfer
    TransferProgress {
        /// unique id of the transfer
        id: u32,
        /// bytes transferred so far
        done: u64,
        /// total bytes
        total: u64,
    },
    /// an inbound transfer was delivered atomically
    /// (temp + rename) to `path`
    TransferFinished { id: u32, path: String },
    /// a transfer failed (CRC mismatch, refused, stalled, io error) —
    /// the link itself is unaffected
    TransferFailed { id: u32, reason: String },
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub enum FrontendRequest {
    /// activate/deactivate client
    Activate(ClientHandle, bool),
    /// add a new client
    Create,
    /// Apply the desktop editor's complete draft in one local IPC request.
    /// A missing handle adds a device. Existing field-by-field requests stay available.
    ConfigureDevice {
        handle: Option<ClientHandle>,
        config: ClientConfig,
        active: bool,
    },
    /// change the listen port (recreate udp listener)
    ChangePort(u16),
    /// remove a client
    Delete(ClientHandle),
    /// request an enumeration of all clients
    Enumerate(),
    /// resolve dns
    ResolveDns(ClientHandle),
    /// update hostname
    UpdateHostname(ClientHandle, Option<String>),
    /// update port
    UpdatePort(ClientHandle, u16),
    /// update position
    UpdatePosition(ClientHandle, Position),
    /// update fix-ips
    UpdateFixIps(ClientHandle, Vec<IpAddr>),
    /// request reenabling input capture
    EnableCapture,
    /// request reenabling input emulation
    EnableEmulation,
    /// release capture and emulation cleanly (the same safe-release
    /// path every teardown uses), then rebuild both backends fresh
    /// with re-registered hooks/barriers. The user's escape hatch when
    /// anything looks stuck (the N9 "input stops crossing" class) —
    /// no daemon restart required. Additive variant: older daemons log
    /// a decode error for it and keep running.
    ReloadSession,
    /// synchronize all state
    Sync,
    /// authorize fingerprint (description, fingerprint)
    AuthorizeKey(String, String),
    /// remove fingerprint (fingerprint)
    RemoveAuthorizedKey(String),
    /// change the hook command
    UpdateEnterHook(u64, Option<String>),
    /// change the leave hook command
    UpdateLeaveHook(u64, Option<String>),
    /// save config file
    SaveConfiguration,
    /// push the local clipboard text to all capable peers again
    /// (clipboard desync recovery)
    ResyncClipboard,
    /// beam a local file to the given client: the daemon validates
    /// size/name/capability, then streams it to the peer's
    /// `~/Downloads/crossover/` with progress reporting
    SendFile(ClientHandle, String),
    /// ask the given client to lock its local device (remote lock).
    /// The daemon routes the request over the live link; an
    /// unreachable peer or one without the remote-lock capability bit
    /// (legacy build) is refused with a clean error event instead.
    LockPeer(ClientHandle),
}

/// Direction of a file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    /// this device sends the file
    Send,
    /// this device receives the file
    Receive,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Disabled,
    Enabled,
}

impl From<Status> for bool {
    fn from(status: Status) -> Self {
        match status {
            Status::Enabled => true,
            Status::Disabled => false,
        }
    }
}

#[cfg(unix)]
const LAN_MOUSE_SOCKET_NAME: &str = "lan-mouse-socket.sock";

#[derive(Debug, Error)]
pub enum SocketPathError {
    #[error("could not determine $XDG_RUNTIME_DIR: `{0}`")]
    XdgRuntimeDirNotFound(VarError),
    #[error("could not determine $HOME: `{0}`")]
    HomeDirNotFound(VarError),
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let xdg_runtime_dir =
        env::var("XDG_RUNTIME_DIR").map_err(SocketPathError::XdgRuntimeDirNotFound)?;
    Ok(Path::new(xdg_runtime_dir.as_str()).join(LAN_MOUSE_SOCKET_NAME))
}

#[cfg(all(unix, target_os = "macos"))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let home = env::var("HOME").map_err(SocketPathError::HomeDirNotFound)?;
    Ok(Path::new(home.as_str())
        .join("Library")
        .join("Caches")
        .join(LAN_MOUSE_SOCKET_NAME))
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(unix)]
pub fn is_service_running() -> bool {
    let Ok(socket_path) = default_socket_path() else {
        return false;
    };
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

/// How long the IPC health probe may take to connect (N11): this probe
/// runs in the UI's bring-up/reconnect health loop, and an unbounded
/// `TcpStream::connect` on Windows waits out the full SYN-retry cycle
/// (~21 s) against a busy or wedged accept backlog — the UI then looks
/// frozen while the daemon itself is healthy.
#[cfg(windows)]
const PROBE_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// Check if a lan-mouse service is already running by probing the IPC
/// socket. Bounded connect: a wedged/blocked listener must read as
/// "not running" after a fraction of a second, never hang the caller.
#[cfg(windows)]
pub fn is_service_running() -> bool {
    use std::net::{Ipv4Addr, SocketAddr};
    let addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 5252);
    std::net::TcpStream::connect_timeout(&addr, PROBE_CONNECT_TIMEOUT).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// N11 regression pin: the health probe must be BOUNDED on
    /// Windows. A live local listener answers within the timeout, and
    /// a dead port fails fast (connection refused) — neither call may
    /// take anywhere near the ~21 s unbounded SYN-retry cycle this fix
    /// removes.
    #[test]
    #[cfg(windows)]
    fn service_probe_is_bounded() {
        let start = std::time::Instant::now();
        // a dead, unbound port: refused immediately
        assert!(
            !is_service_running_bound(9),
            "dead port must read as not running"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "the probe must fail fast, not SYN-retry"
        );

        // a live listener on a random port answers the probe quickly
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let start = std::time::Instant::now();
        assert!(
            is_service_running_bound(port),
            "a live listener must read as running"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "the probe must succeed promptly"
        );
    }

    /// The probe body parameterized over the port (the shipped
    /// `is_service_running` probes the fixed IPC port; the test needs
    /// an ephemeral one).
    #[cfg(windows)]
    fn is_service_running_bound(port: u16) -> bool {
        use std::net::{Ipv4Addr, SocketAddr};
        let addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
        std::net::TcpStream::connect_timeout(&addr, PROBE_CONNECT_TIMEOUT).is_ok()
    }
}
