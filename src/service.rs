use crate::{
    capture::{Capture, CaptureRequest, CaptureType, ICaptureEvent},
    client::ClientManager,
    clipboard::{self, Clipboard},
    config::{Config, ConfigClient},
    connect::{LanMouseConnection, PeerConnector},
    crypto,
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent},
    listen::{LanMouseListener, ListenerCreationError},
    transfer::{self, ChunkAction, RxTransfer, TransferError},
};
use futures::StreamExt;
use lan_mouse_ipc::{
    AsyncFrontendListener, ClientConfig, ClientHandle, ClientState, FrontendEvent, FrontendRequest,
    IpcError, IpcListenerCreationError, Position, Status, TransferDirection,
};
use lan_mouse_proto::{
    CAP_CLIPBOARD, CAP_FILE_TRANSFER, CAP_REMOTE_LOCK, ClipboardAssembler, Crc32, FILE_CHUNK_DATA,
    FILE_MAX_SIZE, FILE_NAME_MAX, ProtoEvent, clipboard_frames, file_chunk_event, file_offer_event,
};
use local_channel::mpsc::Sender;
use log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    process::Command,
    signal,
    sync::{Notify, mpsc as async_mpsc},
    task::spawn_local,
};

/// Resolves when SIGTERM arrives (Unix); never resolves elsewhere, so
/// the service loop's select arm stays unconditional across platforms.
#[cfg(unix)]
async fn sigterm_recv(sigterm: &mut tokio::signal::unix::Signal) -> Option<()> {
    sigterm.recv().await
}

#[cfg(not(unix))]
async fn sigterm_recv(&mut _: &mut ()) -> Option<()> {
    std::future::pending().await
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

pub struct Service {
    /// configuration
    config: Config,
    /// input capture
    capture: Capture,
    /// input emulation
    emulation: Emulation,
    /// dns resolver
    resolver: DnsResolver,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    peer_connector: PeerConnector,
    /// current port
    port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// last (link, control, active) triple broadcast per client —
    /// liveness changes are only visible to frontends when they are
    /// broadcast, so the service re-syncs clients whose live state
    /// drifted
    last_state_sync: HashMap<ClientHandle, (bool, bool, bool)>,
    /// per-client marker: has the clipboard been re-broadcast to this
    /// peer since its link last came up (N2 clipboard auto-resync)
    clipboard_synced_on_link: HashMap<ClientHandle, bool>,
    /// Authenticated inbound transports, including peers that have yet to switch screens.
    incoming_links: HashSet<SocketAddr>,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    /// clipboard text sync state (v1)
    clipboard: ClipboardSync,
    /// file transfer state (v1) + the receiving end of update events
    /// from the outbound transfer tasks
    transfers: TransferSync,
    transfer_updates: async_mpsc::UnboundedReceiver<TransferUpdate>,
    /// kept alive so `transfer_updates` never returns `None`
    transfer_updates_tx: async_mpsc::UnboundedSender<TransferUpdate>,
    /// backpressured channel for file-chunk sends into the capture
    /// task (bounded so a fast disk cannot queue gigabytes behind a
    /// slow link, and so input frames always interleave)
    file_chunk_tx: async_mpsc::Sender<(ProtoEvent, ClientHandle)>,
    /// clonable handle onto the capture task's request channel, so
    /// clipboard transfers can be queued from background tasks
    capture_requests: Sender<CaptureRequest>,
}

/// Peer identity for inbound clipboard reassembly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RxKey {
    /// over the outgoing connection to a configured client
    Client(ClientHandle),
    /// over a peer's connection to our listener
    Incoming(SocketAddr),
}

impl std::fmt::Display for RxKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RxKey::Client(handle) => write!(f, "client {handle}"),
            RxKey::Incoming(addr) => write!(f, "incoming peer {addr}"),
        }
    }
}

/// All clipboard sync state owned by the service.
struct ClipboardSync {
    /// serialized OS clipboard access; `None` on platforms without a
    /// backend (macOS in v1)
    handle: Option<Clipboard>,
    /// locally observed clipboard changes from the watcher thread
    changes: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    /// the last clipboard content this service knows it placed on the
    /// OS clipboard — either applied from a remote peer or observed
    /// locally and broadcast. This is the authoritative echo guard.
    last: Option<String>,
    /// a remote apply is currently being written to the OS clipboard;
    /// watcher events seen in this window may be pre-write values
    /// polled by the watcher before our Set landed, and are dropped
    applying: bool,
    /// in-flight inbound transfers, keyed by peer
    inbound: HashMap<RxKey, ClipboardAssembler>,
    /// insertion order of `inbound` keys, for FIFO eviction when a
    /// peer abandons transfers without disconnecting
    inbound_order: VecDeque<RxKey>,
}

/// Maximum number of concurrent inbound clipboard transfers kept
/// per daemon. Each buffered transfer can hold up to 1 MiB, so the
/// cap bounds memory even when peers abandon transfers without
/// disconnecting.
const INBOUND_CAP: usize = 4;

impl Default for ClipboardSync {
    fn default() -> Self {
        let (handle, changes) = if clipboard::SUPPORTED {
            let (handle, changes) = Clipboard::spawn();
            (Some(handle), Some(changes))
        } else {
            (None, None)
        };
        Self {
            handle,
            changes,
            last: None,
            applying: false,
            inbound: Default::default(),
            inbound_order: Default::default(),
        }
    }
}

impl ClipboardSync {
    /// Start (or restart) an inbound transfer for `key`. Enforces
    /// [`INBOUND_CAP`] with FIFO eviction of the oldest transfer, so a
    /// peer that grabs and never finishes cannot accumulate unbounded
    /// buffered payloads.
    fn grab_inbound(
        &mut self,
        key: RxKey,
        len: u32,
    ) -> Result<(), lan_mouse_proto::ClipboardError> {
        if !self.inbound.contains_key(&key) {
            while self.inbound_order.len() >= INBOUND_CAP {
                let Some(oldest) = self.inbound_order.pop_front() else {
                    break;
                };
                if self.inbound.remove(&oldest).is_some() {
                    log::warn!(
                        "evicting incomplete clipboard transfer from {oldest}: too many concurrent transfers"
                    );
                }
            }
            self.inbound_order.push_back(key);
        }
        self.inbound.entry(key).or_default().grab(len)
    }

    /// Drop an inbound transfer (disconnect, refusal, chunk error or
    /// completion) — removes it from the map and the eviction order.
    fn drop_inbound(&mut self, key: RxKey) {
        if self.inbound.remove(&key).is_some() {
            log::debug!("dropped inbound clipboard transfer from {key}");
        }
        self.inbound_order.retain(|k| *k != key);
    }

    /// Reap inbound transfers from clients whose link went down: a
    /// disconnect mid-transfer abandons the partial payload; without
    /// reaping the entry (up to 1 MiB buffered) would leak forever.
    /// Called from the periodic live-state sync, so the reap latency
    /// is bounded by the sync interval.
    fn reap_dead_clients(&mut self, alive: impl Fn(ClientHandle) -> bool) {
        let dead: Vec<RxKey> = self
            .inbound
            .keys()
            .copied()
            .filter(|key| matches!(key, RxKey::Client(handle) if !alive(*handle)))
            .collect();
        for key in dead {
            log::debug!("reaping inbound clipboard transfer from {key}: link down");
            self.drop_inbound(key);
        }
    }

    #[cfg(test)]
    /// Test constructor without the OS clipboard worker: no watcher
    /// thread, no backend access — only reassembly bookkeeping.
    fn inert() -> Self {
        Self {
            handle: None,
            changes: None,
            last: None,
            applying: false,
            inbound: Default::default(),
            inbound_order: Default::default(),
        }
    }
}

impl ClipboardSync {
    /// Next locally observed clipboard change. Parks forever when the
    /// platform has no clipboard support.
    async fn next_change(&mut self) -> String {
        match self.changes.as_mut() {
            Some(changes) => match changes.recv().await {
                Some(text) => text,
                None => {
                    // the watcher thread is gone (worker exited); park
                    // instead of panicking — clipboard sync is dead but
                    // the daemon must keep running
                    log::error!("clipboard watcher exited, parking");
                    std::future::pending().await
                }
            },
            None => std::future::pending().await,
        }
    }
}

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
}

// ---------------------------------------------------------------------------
// file transfer orchestration
// ---------------------------------------------------------------------------

/// Maximum number of concurrent inbound file transfers per daemon.
/// Chunk bytes stream straight to disk (never buffered in RAM), so the
/// cap bounds concurrent disk writers and protocol abuse, not memory.
const FILE_INBOUND_CAP: usize = 4;

/// Maximum number of concurrent outbound file transfers per daemon.
const FILE_OUTBOUND_CAP: usize = 4;

/// How long a transfer may stay stalled (no chunks, no resume request)
/// before both sides abort it and delete the partial file. Generous on
/// purpose: a link blip pauses the transfer — it never kills it — and
/// only a genuinely dead peer may release the state.
const TRANSFER_STALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Progress events to the UI are throttled to this interval per
/// transfer (the IPC channel is JSON lines; streaming every 16 KiB
/// chunk into it would flood it).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// One inbound file transfer: the pure state machine plus the disk
/// side it drives (temporary file, stall and progress bookkeeping).
/// The final delivery path is resolved fresh at rename time (TOCTOU:
/// two concurrent same-name transfers then both deliver, the second
/// suffixed).
struct InboundTransfer {
    transfer: RxTransfer,
    /// the temporary file chunks are appended to
    file: tokio::fs::File,
    temp_path: PathBuf,
    /// last chunk arrival — the stall sweep aborts transfers silent
    /// for [`TRANSFER_STALL_TIMEOUT`]
    last_activity: Instant,
    /// last progress event emitted (throttled to [`PROGRESS_INTERVAL`])
    last_progress: Instant,
}

/// One outbound file transfer: the resume channel the peer's
/// [`ProtoEvent::FileResume`] requests are funneled into.
struct OutboundTransfer {
    handle: ClientHandle,
    size: u64,
    /// resume requests (the next chunk sequence the receiver expects)
    resume: async_mpsc::UnboundedSender<u32>,
}

/// All file transfer state owned by the service.
struct TransferSync {
    /// inbound transfers keyed by (peer, transfer id)
    inbound: HashMap<(RxKey, u32), InboundTransfer>,
    /// insertion order of `inbound` keys, for FIFO eviction when peers
    /// abandon transfers without disconnecting
    inbound_order: VecDeque<(RxKey, u32)>,
    /// outbound transfers keyed by transfer id
    outbound: HashMap<u32, OutboundTransfer>,
    /// insertion order of `outbound` ids, for FIFO refusal
    outbound_order: VecDeque<u32>,
    /// next transfer id; seeded from the clock so ids do not collide
    /// across daemon restarts (duplicates are guarded regardless)
    next_id: u32,
}

impl Default for TransferSync {
    fn default() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        Self {
            inbound: Default::default(),
            inbound_order: Default::default(),
            outbound: Default::default(),
            outbound_order: Default::default(),
            next_id: seed ^ 0x9e37_79b9,
        }
    }
}

impl TransferSync {
    fn next_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    /// Start (or reject) an inbound transfer for `key`. The duplicate
    /// offer guard (review pin c) ignores a second offer for a transfer
    /// id that is already active; [`FILE_INBOUND_CAP`] is enforced with
    /// FIFO eviction (the evicted transfer's partial file is deleted).
    ///
    /// Returns `Ok(true)` when the offer was newly accepted, `Ok(false)`
    /// when it was a duplicate (ignore the second), and the refusal
    /// error otherwise (refuse, never truncate).
    async fn offer_inbound(
        &mut self,
        key: RxKey,
        id: u32,
        name: String,
        size: u64,
    ) -> Result<bool, TransferError> {
        if self.inbound.contains_key(&(key, id)) {
            return Ok(false);
        }
        let transfer = RxTransfer::offer(id, name, size)?;
        while self.inbound_order.len() >= FILE_INBOUND_CAP {
            let Some(oldest) = self.inbound_order.pop_front() else {
                break;
            };
            if let Some(entry) = self.inbound.remove(&oldest) {
                log::warn!(
                    "evicting incomplete file transfer {} from {oldest:?}: too many concurrent transfers",
                    entry.transfer.id()
                );
                let InboundTransfer {
                    file, temp_path, ..
                } = entry;
                drop(file);
                delete_temp(&temp_path).await;
            }
        }
        let dir = transfer::download_dir();
        let temp_path = transfer::temp_target(&dir, transfer.name(), id);
        // defense in depth behind the name sanitizer: the built path
        // must resolve inside the download directory (fail closed)
        transfer::ensure_within(&dir, &temp_path)?;
        let file = tokio::fs::File::create(&temp_path).await.map_err(|e| {
            log::error!("cannot accept file transfer {id}: {e}");
            TransferError::NotActive
        })?;
        self.inbound_order.push_back((key, id));
        // `last_progress` starts expired so the first progress event is
        // emitted immediately
        self.inbound.insert(
            (key, id),
            InboundTransfer {
                transfer,
                file,
                temp_path,
                last_activity: Instant::now(),
                last_progress: Instant::now() - PROGRESS_INTERVAL,
            },
        );
        Ok(true)
    }

    /// Drop an inbound transfer and delete its partial file. The
    /// entry (and its file handle) is dropped BEFORE the deletion —
    /// Windows cannot delete a file while a handle is open.
    async fn drop_inbound(&mut self, key: RxKey, id: u32) {
        let entry = self.inbound.remove(&(key, id));
        self.inbound_order.retain(|k| *k != (key, id));
        if let Some(entry) = entry {
            let InboundTransfer {
                file, temp_path, ..
            } = entry;
            drop(file);
            delete_temp(&temp_path).await;
        }
    }

    /// (id, next_seq) of every active inbound transfer from `key` —
    /// the resume re-request set when a link comes back.
    fn inbound_resume_set(&self, key: RxKey) -> Vec<(u32, u32)> {
        self.inbound
            .iter()
            .filter(|((k, _), _)| *k == key)
            .map(|((_, id), entry)| (*id, entry.transfer.next_seq()))
            .collect()
    }

    /// Drop every inbound transfer from a client (client removal) and
    /// every outbound transfer to it. Synchronous (no await): returns
    /// the aborted transfer ids and the partial-file paths so the
    /// caller can spawn the deletion and notify the UI.
    fn remove_all_for_client(&mut self, handle: ClientHandle) -> (Vec<u32>, Vec<PathBuf>) {
        let mut aborted = Vec::new();
        let mut temps = Vec::new();
        let keys: Vec<(RxKey, u32)> = self
            .inbound
            .keys()
            .filter(|(k, _)| matches!(k, RxKey::Client(h) if *h == handle))
            .copied()
            .collect();
        for (key, id) in keys {
            if let Some(entry) = self.inbound.remove(&(key, id)) {
                temps.push(entry.temp_path);
            }
            self.inbound_order.retain(|k| *k != (key, id));
            aborted.push(id);
        }
        let ids: Vec<u32> = self
            .outbound
            .iter()
            .filter(|(_, o)| o.handle == handle)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.drop_outbound(id);
            aborted.push(id);
        }
        (aborted, temps)
    }

    /// Register an outbound transfer's resume channel.
    fn register_outbound(
        &mut self,
        id: u32,
        handle: ClientHandle,
        size: u64,
        resume: async_mpsc::UnboundedSender<u32>,
    ) {
        self.outbound_order.push_back(id);
        self.outbound.insert(
            id,
            OutboundTransfer {
                handle,
                size,
                resume,
            },
        );
    }

    /// Drop an outbound transfer's bookkeeping (the streaming task is
    /// done with it).
    fn drop_outbound(&mut self, id: u32) {
        self.outbound.remove(&id);
        self.outbound_order.retain(|i| *i != id);
    }
}

/// Delete a partial file, quietly tolerating "not found".
async fn delete_temp(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await {
        if e.kind() != io::ErrorKind::NotFound {
            log::warn!("failed to delete partial file {}: {e}", path.display());
        }
    }
}

/// Update events from outbound transfer tasks, folded into
/// [`FrontendEvent`]s by the service loop.
enum TransferUpdate {
    /// progress from a streaming task (already throttled)
    Progress { id: u32, done: u64 },
    /// the whole file was streamed and acknowledged
    Finished { id: u32, path: String },
    /// the transfer failed; the link itself is unaffected
    Failed { id: u32, reason: String },
    /// stale transfer dropped WITHOUT a user-facing error (N8): the
    /// source file is gone (os error 2) — the daemon restart
    /// auto-resume re-offered a cleaned-up test file and surfaced a
    /// scary raw OS error to the UI for a transfer the user never
    /// asked about. State is dropped, one server-side log line only.
    Dropped { id: u32, reason: String },
}

/// A queued outbound file transfer: everything the streaming task
/// needs to identify and read the source.
struct OutboundJob {
    id: u32,
    handle: ClientHandle,
    path: PathBuf,
    name: String,
    size: u64,
}

/// Outbound transfer task: stream `job.path` to `job.handle` as chunked
/// [`ProtoEvent::FileChunk`] frames with backpressure, pausing when the
/// link blips (never killing the transfer) and resuming from the
/// receiver's [`ProtoEvent::FileResume`] re-request. The CRC is computed
/// by a second pass over the file after streaming, so a resume rewind
/// needs no CRC state surgery.
async fn run_outbound_transfer(
    job: OutboundJob,
    manager: ClientManager,
    chunk_tx: async_mpsc::Sender<(ProtoEvent, ClientHandle)>,
    mut resume: async_mpsc::UnboundedReceiver<u32>,
    updates: async_mpsc::UnboundedSender<TransferUpdate>,
) {
    let OutboundJob {
        id,
        handle,
        path,
        name,
        size,
    } = job;
    let fail = |reason: String| TransferUpdate::Failed { id, reason };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // N8: stale transfer (the daemon-restart auto-resume
            // re-offered a source file that no longer exists). Drop the
            // state cleanly — one log line, no user-facing error (N8
            // hit a real user through cleaned-up test files).
            log::info!(
                "dropping stale outbound transfer {id}: source file `{}` is gone",
                path.display()
            );
            let _ = updates.send(TransferUpdate::Dropped {
                id,
                reason: format!("source file gone: {}", path.display()),
            });
            return;
        }
        Err(e) => {
            let _ = updates.send(fail(format!("cannot read file `{}`: {e}", path.display())));
            return;
        }
    };
    // apply resume requests that arrived before the task started
    let mut next_seq: u32 = 0;
    while let Ok(seq) = resume.try_recv() {
        next_seq = seq;
    }
    if next_seq > 0 {
        let offset = next_seq as u64 * FILE_CHUNK_DATA as u64;
        if file.seek(io::SeekFrom::Start(offset)).await.is_err() {
            let _ = updates.send(fail("cannot seek in source file".to_owned()));
            return;
        }
    }
    let mut offered = false;
    let mut buf = vec![0u8; FILE_CHUNK_DATA];
    let mut last_progress = Instant::now();
    loop {
        // Pause while the link is down: the transfer never dies with
        // the link; the receiver re-requests the missing chunks on
        // reconnect and the task resumes from there. Waiting longer
        // than the stall timeout aborts (both sides agree).
        if !manager.alive(handle) {
            log::info!("file transfer {id} paused: link to client {handle} is down");
            match tokio::time::timeout(TRANSFER_STALL_TIMEOUT, resume.recv()).await {
                Ok(Some(seq)) => {
                    if apply_resume(&mut file, &mut next_seq, seq).await.is_err() {
                        let _ = updates.send(fail("cannot seek in source file".to_owned()));
                        return;
                    }
                    continue;
                }
                // the service dropped us
                Ok(None) => return,
                Err(_) => {
                    let _ = updates.send(fail(format!(
                        "stalled: the receiver did not resume within {TRANSFER_STALL_TIMEOUT:?}"
                    )));
                    return;
                }
            }
        }
        // Mid-stream resume requests (the receiver missed chunks whose
        // sends were silently dropped by a dying connection): rewind
        // and re-stream from the requested chunk. Duplicates on the
        // receiver side are ignored idempotently.
        let mut rewound = false;
        while let Ok(seq) = resume.try_recv() {
            if seq != next_seq {
                if apply_resume(&mut file, &mut next_seq, seq).await.is_err() {
                    let _ = updates.send(fail("cannot seek in source file".to_owned()));
                    return;
                }
                rewound = true;
            }
        }
        if rewound {
            continue;
        }
        if !offered {
            let offer = file_offer_event(id, &name, size);
            if chunk_tx.send((offer, handle)).await.is_err() {
                let _ = updates.send(fail("transfer pipeline closed".to_owned()));
                return;
            }
            offered = true;
        }
        let offset = next_seq as u64 * FILE_CHUNK_DATA as u64;
        if offset >= size {
            break;
        }
        let n = match file.read(&mut buf).await {
            Ok(n) if n > 0 => n,
            Ok(_) => {
                let _ = updates.send(fail("the source file shrank while being sent".to_owned()));
                return;
            }
            Err(e) => {
                let _ = updates.send(fail(format!("read error: {e}")));
                return;
            }
        };
        let event = file_chunk_event(id, next_seq, &buf[..n]);
        // backpressured send: blocks while the capture task is still
        // draining the previous chunk, so a fast disk can never queue
        // an unbounded number of chunks behind a slow link — and every
        // await here is a yield point where input frames interleave
        if chunk_tx.send((event, handle)).await.is_err() {
            let _ = updates.send(fail("transfer pipeline closed".to_owned()));
            return;
        }
        next_seq += 1;
        if last_progress.elapsed() >= PROGRESS_INTERVAL {
            last_progress = Instant::now();
            let _ = updates.send(TransferUpdate::Progress {
                id,
                done: offset + n as u64,
            });
        }
    }
    // Stream complete: announce the CRC-32 of the complete file
    // (second pass, chunked and yielded so input keeps flowing).
    let crc = match crc_of_file(&path).await {
        Ok(crc) => crc,
        Err(e) => {
            let _ = updates.send(fail(format!("cannot verify file: {e}")));
            return;
        }
    };
    // The receiver must be reachable for the final frame; wait out a
    // blip exactly like the streaming loop does.
    while !manager.alive(handle) {
        match tokio::time::timeout(TRANSFER_STALL_TIMEOUT, resume.recv()).await {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(_) => {
                let _ = updates.send(fail(format!(
                    "stalled: the receiver did not resume within {TRANSFER_STALL_TIMEOUT:?}"
                )));
                return;
            }
        }
    }
    if chunk_tx
        .send((ProtoEvent::FileDone { id, crc32: crc }, handle))
        .await
        .is_err()
    {
        let _ = updates.send(fail("transfer pipeline closed".to_owned()));
        return;
    }
    log::info!("file transfer {id} of {name} ({size} bytes) fully streamed to client {handle}");
    let _ = updates.send(TransferUpdate::Finished {
        id,
        path: path.to_string_lossy().into_owned(),
    });
}

/// Seek the source file to `seq`'s byte offset for a resume.
async fn apply_resume(
    file: &mut tokio::fs::File,
    next_seq: &mut u32,
    seq: u32,
) -> Result<(), io::Error> {
    let offset = seq as u64 * FILE_CHUNK_DATA as u64;
    file.seek(io::SeekFrom::Start(offset)).await?;
    *next_seq = seq;
    Ok(())
}

/// CRC-32 (IEEE) of a whole file, computed in yielded 64 KiB chunks so
/// a 2 GiB verification never monopolizes the single-threaded runtime.
async fn crc_of_file(path: &Path) -> io::Result<u32> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut crc = Crc32::new();
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        crc.update(&buf[..n]);
    }
    Ok(crc.value())
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);

        // create frontend communication adapter, exit if already running
        let frontend_listener = AsyncFrontendListener::new().await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        // install the authorized fingerprints for client-side pinning of
        // dialed peers (the listener verifies incoming connections
        // against the same map)
        crypto::share_authorized_keys(authorized_keys.clone());
        // listener + connection
        let listener =
            LanMouseListener::new(config.port(), cert.clone(), authorized_keys.clone()).await?;
        let conn = LanMouseConnection::new(cert.clone(), client_manager.clone());
        let peer_connector = conn.connector();

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let capture = Capture::new(capture_backend, conn, config.release_bind());
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        let emulation = Emulation::new(emulation_backend, listener);

        // create dns resolver
        let resolver = DnsResolver::new()?;

        // the clonable request handle must be taken before `capture`
        // is moved into the service
        let capture_requests = capture.sender();
        let file_chunk_tx = capture.chunk_sender();
        let (transfer_updates_tx, transfer_updates) = async_mpsc::unbounded_channel();

        let port = config.port();
        let service = Self {
            config,
            capture,
            emulation,
            frontend_listener,
            resolver,
            authorized_keys,
            public_key_fingerprint,
            client_manager,
            peer_connector,
            frontend_event_pending: Default::default(),
            port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            last_state_sync: Default::default(),
            clipboard_synced_on_link: Default::default(),
            incoming_links: Default::default(),
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            clipboard: Default::default(),
            transfers: Default::default(),
            transfer_updates,
            transfer_updates_tx,
            file_chunk_tx,
            capture_requests,
        };
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        let live_state = self.client_manager.clone();
        let mut maintenance = tokio::time::interval(Duration::from_secs(1));
        // SIGTERM arrives via `pkill crossover` and process managers;
        // like Ctrl+C it must run the graceful teardown (key flush,
        // release) instead of the default instant death. The signal
        // stream is created once; on non-Unix the helper never
        // resolves, keeping the select arm unconditional.
        #[cfg(unix)]
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(ServiceError::Io)?;
        #[cfg(not(unix))]
        let mut sigterm = ();

        loop {
            tokio::select! {
                request = self.frontend_listener.next() => self.handle_frontend_request(request).await,
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event).await,
                event = self.capture.event() => self.handle_capture_event(event).await,
                event = self.resolver.event() => self.handle_resolver_event(event),
                text = self.clipboard.next_change() => self.handle_clipboard_change(text).await,
                update = self.transfer_updates.recv() => self.handle_transfer_update(update).await,
                _ = self.config.changed() => self.handle_config_change(),
                _ = live_state.live_changed() => self.sync_live_state().await,
                _ = maintenance.tick() => {
                    for handle in self.client_manager.active_clients() {
                        self.peer_connector.connect_enabled(handle);
                    }
                    self.sync_live_state().await;
                    self.sweep_stalled_transfers().await;
                },
                _ = sigterm_recv(&mut sigterm) => break,
                r = signal::ctrl_c() => match r {
                    Ok(()) => break,
                    Err(e) => {
                        log::error!("failed to wait for CTRL+C: {e}");
                        break;
                    }
                },
            }
        }

        log::info!("terminating service ...");
        log::debug!("terminating capture ...");
        self.capture.terminate().await;
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;

        Ok(())
    }

    async fn handle_frontend_request(
        &mut self,
        request: Option<Result<FrontendRequest, IpcError>>,
    ) {
        let request = match request {
            Some(Ok(r)) => r,
            Some(Err(e)) => return log::error!("error receiving request: {e}"),
            // the frontend listener stream ended (all frontends gone);
            // keep running, there is just nothing to handle
            None => return log::error!("frontend listener closed"),
        };
        match request {
            FrontendRequest::Activate(handle, active) => {
                self.set_client_active(handle, active);
                self.save_config();
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::ConfigureDevice {
                handle,
                config,
                active,
            } => {
                self.configure_device(handle, config, active);
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::ReloadSession => self.reload_session().await,
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                self.update_pos(handle, pos);
                self.save_config();
            }
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook)
            }
            FrontendRequest::UpdateLeaveHook(handle, leave_hook) => {
                self.update_leave_hook(handle, leave_hook)
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::ResyncClipboard => self.resync_clipboard().await,
            FrontendRequest::SendFile(handle, path) => self.send_file(handle, path).await,
            FrontendRequest::LockPeer(handle) => self.lock_peer(handle).await,
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                active: s.active,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
            })
            .collect();
        self.config.set_clients(clients);
        match self.authorized_keys.read() {
            Ok(keys) => self.config.set_authorized_keys(keys.clone()),
            // a poisoned lock must not wipe the authorized keys from
            // the config file — skip the update instead
            Err(e) => log::error!("authorized keys lock poisoned: {e}"),
        }
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
            self.notify_frontend(FrontendEvent::Error(format!(
                "Could not save settings: {e}"
            )));
        }
    }

    fn handle_config_change(&mut self) {
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            if let Some((c, s)) = self.client_manager.get_state(handle) {
                if s.active {
                    self.client_manager.deactivate_client(handle);
                    self.activate_client(handle);
                }
                self.notify_frontend(FrontendEvent::Created(handle, c, s));
            }
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        let authorized_keys = self.config.authorized_fingerprints();
        match self.authorized_keys.write() {
            Ok(mut keys) => keys.clone_from(&authorized_keys),
            Err(e) => log::error!("authorized keys lock poisoned: {e}"),
        }
        self.sync_frontend();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    async fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
            } => {
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone());
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint);
                }
            }
            EmulationEvent::TransportClosed(addr) => {
                if self.incoming_links.remove(&addr) {
                    self.broadcast_incoming_link(addr);
                }
                self.clean_up_incoming(addr);
            }
            EmulationEvent::Disconnected { addr } => self.clean_up_incoming(addr),
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    self.port = port;
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled => {
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::ReleaseNotify => self.capture.release(),
            EmulationEvent::Connected { addr, fingerprint } => {
                if self.incoming_links.insert(addr) {
                    self.broadcast_incoming_link(addr);
                }
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.peer_connector.peer_reachable(handle);
                }
                // A fresh listener connection from `addr`: if it
                // reconnects mid-transfer (never-drop policy), ask it to
                // resume any paused inbound transfers from chunk
                // boundaries the receiver already has.
                self.resume_peer_transfers(self.transfer_key(RxKey::Incoming(addr)))
                    .await;
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello {
                addr,
                commit,
                capabilities,
            } => {
                // Map the peer's source addr back to its client handle
                // and stamp the commit + capabilities. Skip if we don't
                // have an outgoing client configured for this peer
                // (incoming-only setup) — there's nowhere to display
                // the version in that case anyway.
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                    self.client_manager
                        .set_peer_capabilities(handle, capabilities);
                    self.broadcast_client(handle);
                }
                // The Hello doubles as the reconnect signal for peers
                // that stream file transfers over OUR listener: ask for
                // the missing chunks (pause, never drop).
                self.resume_peer_transfers(self.transfer_key(RxKey::Incoming(addr)))
                    .await;
            }
            EmulationEvent::PeerTransfer { addr, event } => {
                self.handle_peer_frames(RxKey::Incoming(addr), event).await;
            }
        }
    }

    async fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    self.emulation.send_leave_event(incoming.addr);
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::ClientEntered(handle) => {
                log::info!("entering client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Enter);
            }
            ICaptureEvent::ClientLeft(handle) => {
                log::info!("leaving client {handle} ...");
                self.spawn_hook_command(handle, HookKind::Leave);
            }
            ICaptureEvent::PeerTransfer(handle, event) => {
                self.handle_peer_frames(RxKey::Client(handle), event).await;
            }
            ICaptureEvent::PeerNotice(_handle, notice) => match notice {
                input_capture::BackendNotice::SecureDesktop => {
                    // LOUD, NAMED (upstream ledger item 9): the
                    // daemon-as-user design deliberately cannot reach
                    // the secure desktop (no service mode — the
                    // CVE-2026-41477 privilege-escalation class), so
                    // the user must be told instead of being left in
                    // silent blindness.
                    log::warn!("{}", SECURE_DESKTOP_MESSAGE);
                    self.notify_frontend(FrontendEvent::Error(SECURE_DESKTOP_MESSAGE.to_owned()));
                }
                input_capture::BackendNotice::DisplayChanged { width, height } => {
                    // Renegotiate the screen shape with every live peer
                    // (upstream ledger item 6, IL #1952 class): the
                    // announcement carries the fresh physical-pixel
                    // topology queried at change time.
                    log::info!(
                        "display topology changed ({width}x{height}); announcing the new screen shape"
                    );
                    let event = ProtoEvent::ScreenSize { width, height };
                    for peer in self.live_peer_targets() {
                        if let Err(e) = self
                            .capture_requests
                            .send(CaptureRequest::Send(event, peer))
                        {
                            log::warn!("capture request channel closed: {e}");
                        }
                    }
                }
            },
        }
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                if let Err(e) = &ips {
                    log::warn!("could not resolve {hostname}: {e}");
                }
                let ips = ips.unwrap_or_default();
                self.client_manager.set_dns_ips(handle, ips);
                self.peer_connector.connect_enabled(handle);
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    fn sync_frontend(&mut self) {
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        let keys = match self.authorized_keys.read() {
            Ok(keys) => keys.clone(),
            Err(e) => {
                log::error!("authorized keys lock poisoned: {e}");
                return;
            }
        };
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    fn add_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let handle = Self::ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture.create(handle, pos, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
            },
        );
    }

    fn update_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let incoming = match self
            .incoming_conn_info
            .iter_mut()
            .find(|(_, i)| i.addr == addr)
            .map(|(_, i)| i)
        {
            Some(incoming) => incoming,
            // the incoming connection went away between events
            None => return log::warn!("no incoming connection for {addr}"),
        };
        let mut changed = false;
        if incoming.fingerprint != fingerprint {
            incoming.fingerprint = fingerprint.clone();
            changed = true;
        }
        if incoming.pos != pos {
            incoming.pos = pos;
            changed = true;
        }
        if changed {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone());
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    fn clean_up_incoming(&mut self, addr: SocketAddr) {
        // File transfers pause and can resume after a brief disconnect.
        self.clipboard.drop_inbound(RxKey::Incoming(addr));
        if let Some(addr) = self.remove_incoming(addr) {
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
        }
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        let keys = match self.authorized_keys.write() {
            Ok(mut keys) => {
                keys.insert(fp, desc);
                Some(keys.clone())
            }
            Err(e) => {
                log::error!("authorized keys lock poisoned: {e}");
                None
            }
        };
        if let Some(keys) = keys {
            self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
        }
    }

    fn remove_authorized_key(&mut self, fp: String) {
        let keys = match self.authorized_keys.write() {
            Ok(mut keys) => {
                keys.remove(&fp);
                Some(keys.clone())
            }
            Err(e) => {
                log::error!("authorized keys lock poisoned: {e}");
                None
            }
        };
        if let Some(keys) = keys {
            self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
        }
    }

    fn enumerate(&mut self) {
        let mut clients = self.client_manager.get_client_states();
        for (_, _, state) in &mut clients {
            self.report_incoming_link(state);
        }
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    fn report_incoming_link(&self, state: &mut ClientState) {
        state.incoming_connected = self
            .incoming_links
            .iter()
            .any(|addr| state.ips.contains(&addr.ip()));
    }

    fn broadcast_incoming_link(&mut self, addr: SocketAddr) {
        for (handle, _, state) in self.client_manager.get_client_states() {
            if state.ips.contains(&addr.ip()) {
                self.broadcast_client(handle);
            }
        }
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        if let Some((c, s)) = self.client_manager.get_state(handle) {
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
    }

    fn configure_device(
        &mut self,
        handle: Option<ClientHandle>,
        config: ClientConfig,
        active: bool,
    ) {
        let creating = handle.is_none();
        let handle = match handle {
            Some(handle) => handle,
            None => {
                // A request can have taken effect just before the UI lost its link.
                // Retrying the same draft should never create a duplicate device.
                if let Some((handle, existing, mut state)) = self
                    .client_manager
                    .get_client_states()
                    .into_iter()
                    .find(|(_, existing, _)| {
                        existing.hostname == config.hostname
                            && existing.port == config.port
                            && existing.pos == config.pos
                            && existing.cmd == config.cmd
                            && existing.leave_cmd == config.leave_cmd
                            && existing.fix_ips.len() == config.fix_ips.len()
                            && existing
                                .fix_ips
                                .iter()
                                .all(|ip| config.fix_ips.contains(ip))
                    })
                {
                    self.report_incoming_link(&mut state);
                    self.save_config();
                    self.notify_frontend(FrontendEvent::Created(handle, existing, state));
                    return;
                }
                self.client_manager.add_client()
            }
        };
        let Some((previous, state)) = self.client_manager.get_state(handle) else {
            self.notify_frontend(FrontendEvent::NoSuchClient(handle));
            return;
        };

        let move_capture = state.active && previous.pos != config.pos;
        if state.active && (!active || move_capture) {
            // Stop listening at the previous edge before changing it.
            self.deactivate_client(handle);
        }

        let hostname_changed = self.client_manager.set_hostname(handle, config.hostname);
        if previous.fix_ips != config.fix_ips {
            self.client_manager.set_fix_ips(handle, config.fix_ips);
        }
        self.client_manager.set_port(handle, config.port);
        self.client_manager.set_pos(handle, config.pos);
        self.client_manager.set_enter_hook(handle, config.cmd);
        self.client_manager.set_leave_hook(handle, config.leave_cmd);

        if active && (!state.active || move_capture) {
            self.activate_client(handle);
        } else if hostname_changed {
            self.resolve(handle);
        }
        self.save_config();
        if let Some((config, mut state)) = self.client_manager.get_state(handle) {
            self.report_incoming_link(&mut state);
            let event = if creating {
                FrontendEvent::Created(handle, config, state)
            } else {
                FrontendEvent::State(handle, config, state)
            };
            self.notify_frontend(event);
        }
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create(handle, pos, CaptureType::Default);
            self.peer_connector.connect_enabled(handle);
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");
        }
    }

    fn change_port(&mut self, port: u16) {
        if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        self.peer_connector.forget(handle);
        self.last_state_sync.remove(&handle);
        self.clipboard_synced_on_link.remove(&handle);
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
        }
        // abort any file transfer involving the deleted peer; the
        // spawned cleanup deletes the partial files and reports the
        // failures to the UI through the transfer update channel
        let (aborted, temp_paths) = self.transfers.remove_all_for_client(handle);
        let updates_tx = self.transfer_updates_tx.clone();
        spawn_local(async move {
            for path in temp_paths {
                delete_temp(&path).await;
            }
            for id in aborted {
                let _ = updates_tx.send(TransferUpdate::Failed {
                    id,
                    reason: "the device was removed".to_owned(),
                });
            }
        });
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.broadcast_client(handle);
    }

    fn update_pos(&mut self, handle: ClientHandle, pos: Position) {
        // update state in event input emulator & input capture
        if self.client_manager.set_pos(handle, pos) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    fn update_leave_hook(&mut self, handle: ClientHandle, leave_hook: Option<String>) {
        self.client_manager.set_leave_hook(handle, leave_hook);
        self.broadcast_client(handle);
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, mut s)| {
                self.report_incoming_link(&mut s);
                FrontendEvent::State(handle, c, s)
            })
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    /// Re-sync clients whose live (link, control, active) state drifted
    /// since the last broadcast. The connection tasks update liveness
    /// flags directly on the client manager without a frontend channel,
    /// so without this the UI would render stale reachability (the
    /// reported "unreachable while sharing works" bug) — and stale
    /// control state (`peer_input_ready` arrives via Pong(bool)).
    async fn sync_live_state(&mut self) {
        for handle in self.client_manager.client_handles() {
            if let Some((_, s)) = self.client_manager.get_state(handle) {
                let last = self.last_state_sync.get(&handle).copied();
                let resurrected = matches!(last, Some((false, _, _))) && s.alive;
                if live_state_drift(last, s.alive, s.peer_input_ready, s.active) {
                    let live = (s.alive, s.peer_input_ready, s.active);
                    self.last_state_sync.insert(handle, live);
                    self.broadcast_client(handle);
                }
                // the link just came back: re-request the missing
                // chunks of any paused inbound transfer (never-drop
                // policy — a blip pauses the transfer, it never kills
                // it)
                if resurrected {
                    self.resume_peer_transfers(RxKey::Client(handle)).await;
                }
                // N2: the clipboard needs the same reconnect recovery
                // file transfers already have (`resume_peer_transfers`
                // fires on Hello): a peer that lost the link mid-clipboard
                // transfer restarts with empty state and would never see
                // the content again. Re-broadcast once per link-up.
                let synced = self.clipboard_synced_on_link.get(&handle).copied();
                if clipboard_auto_resync_needed(synced, s.alive, s.peer_capabilities) {
                    self.auto_resync_clipboard_to(handle).await;
                    self.clipboard_synced_on_link.insert(handle, true);
                } else if !s.alive {
                    self.clipboard_synced_on_link.remove(&handle);
                }
            } else {
                self.last_state_sync.remove(&handle);
                self.clipboard_synced_on_link.remove(&handle);
            }
        }
        // reap inbound clipboard transfers from clients whose link went
        // down mid-transfer (the entry would otherwise leak until the
        // next grab from the same peer)
        self.clipboard
            .reap_dead_clients(|handle| self.client_manager.alive(handle));
    }

    /// Abort inbound transfers that have not received a chunk for
    /// [`TRANSFER_STALL_TIMEOUT`] — the sender is genuinely gone (link
    /// blips shorter than the timeout resume instead).
    async fn sweep_stalled_transfers(&mut self) {
        let stalled: Vec<(RxKey, u32)> = self
            .transfers
            .inbound
            .iter()
            .filter(|(_, entry)| stall_expired(entry.last_activity, Instant::now()))
            .map(|(key, _)| *key)
            .collect();
        for (key, id) in stalled {
            self.abort_inbound(
                key,
                id,
                format!("stalled: the sender stopped sending for {TRANSFER_STALL_TIMEOUT:?}"),
            )
            .await;
        }
    }

    /// A locally observed clipboard change: echo-suppress, then
    /// broadcast to every capable, reachable peer.
    async fn handle_clipboard_change(&mut self, text: String) {
        if !is_new_local_clipboard(
            self.clipboard.last.as_deref(),
            self.clipboard.applying,
            &text,
        ) {
            return;
        }
        log::info!(
            "local clipboard changed ({} bytes), syncing to peers",
            text.len()
        );
        self.clipboard.last = Some(text.clone());
        self.broadcast_clipboard(&text);
    }

    /// Inbound peer frames: symmetric capability enforcement, then
    /// clipboard reassembly + file transfer handling. Every clipboard
    /// failure discards the partial payload while the link stays up;
    /// file transfers PAUSE on gaps and resume via re-requests
    /// (never-drop policy).
    async fn handle_peer_frames(&mut self, raw_key: RxKey, event: ProtoEvent) {
        // Symmetric capability enforcement (Task 10 parked minor): a
        // peer that did not advertise a capability bit in its Hello
        // must not send the corresponding frames inbound either. The
        // enforcement only applies when the peer's capability state is
        // KNOWN (a configured client, or an incoming peer mapped to
        // one); one-way setups without any configured client are not
        // rejected.
        if let Some(bit) = required_capability(&event) {
            let caps = self.peer_caps(raw_key);
            if !inbound_caps_allow(caps.is_some(), caps.unwrap_or(0), bit) {
                log::warn!(
                    "dropping {event} from {raw_key}: peer did not advertise capability bit {bit:#04x}"
                );
                return;
            }
        }
        match event {
            ProtoEvent::ClipboardGrab { len } => {
                if let Err(e) = self.clipboard.grab_inbound(raw_key, len) {
                    // oversized payloads are refused, never truncated
                    log::warn!("refusing clipboard transfer from {raw_key}: {e}");
                    self.clipboard.drop_inbound(raw_key);
                }
            }
            ProtoEvent::ClipboardChunk { seq, len, ref data } => {
                let Some(assembler) = self.clipboard.inbound.get_mut(&raw_key) else {
                    return log::debug!("chunk from {raw_key} without a grab, ignoring");
                };
                if let Err(e) = assembler.chunk(seq, len, data) {
                    // a gap or a corrupt chunk kills only the transfer,
                    // never the connection
                    log::warn!("discarding partial clipboard from {raw_key}: {e}");
                    self.clipboard.drop_inbound(raw_key);
                }
            }
            ProtoEvent::ClipboardDone { crc32: crc } => {
                let Some(assembler) = self.clipboard.inbound.get_mut(&raw_key) else {
                    return log::debug!("done from {raw_key} without a grab, ignoring");
                };
                match assembler.finish(crc) {
                    Ok(payload) => {
                        self.clipboard.drop_inbound(raw_key);
                        self.apply_remote_clipboard(payload).await;
                    }
                    Err(e) => {
                        log::warn!("clipboard transfer from {raw_key} failed: {e}");
                        self.clipboard.drop_inbound(raw_key);
                    }
                }
            }
            ProtoEvent::FileOffer {
                id,
                size,
                name_len,
                ref name,
            } => {
                self.handle_file_offer(raw_key, id, size, name_len, name)
                    .await;
            }
            ProtoEvent::FileChunk {
                id,
                seq,
                len,
                ref data,
            } => {
                self.handle_file_chunk(raw_key, id, seq, len, data).await;
            }
            ProtoEvent::FileDone { id, crc32: crc } => {
                self.handle_file_done(raw_key, id, crc).await;
            }
            ProtoEvent::FileResume { id, next_seq } => {
                if let Some(outbound) = self.transfers.outbound.get(&id) {
                    log::info!(
                        "peer requests resume of file transfer {id}: continuing from chunk {next_seq}"
                    );
                    let _ = outbound.resume.send(next_seq);
                }
            }
            ProtoEvent::LockPeer => {
                log::info!("{raw_key} requests locking this device");
                self.execute_remote_lock().await;
            }
            ProtoEvent::ScreenSize { width, height } => {
                // Screen-shape sync (upstream ledger item 6): v1
                // consumes the announcement as a support diagnostic —
                // relative-delta motion needs no peer geometry; the
                // wire hook exists for future geometry-aware features.
                log::info!("{raw_key} reports a display shape of {width}x{height} physical pixels");
            }
            _ => {}
        }
    }

    /// Map an inbound frame's raw key onto the file-transfer key:
    /// chunks from a configured peer arrive over its connection to our
    /// listener but belong to the configured client (whose address may
    /// change across reconnects — the handle is stable).
    fn transfer_key(&self, key: RxKey) -> RxKey {
        match key {
            RxKey::Incoming(addr) => match self.client_manager.get_client(addr) {
                Some(handle) => RxKey::Client(handle),
                None => key,
            },
            key => key,
        }
    }

    /// The capability bitmask a peer advertised in its Hello, when that
    /// state is known: configured clients carry it directly; an
    /// incoming peer counts as known only when it maps onto a
    /// configured client.
    fn peer_caps(&self, key: RxKey) -> Option<u8> {
        match key {
            RxKey::Client(handle) => Some(self.client_manager.peer_capabilities(handle)),
            RxKey::Incoming(addr) => self
                .client_manager
                .get_client(addr)
                .map(|handle| self.client_manager.peer_capabilities(handle)),
        }
    }

    /// Display label for a peer (transfer UI rows).
    fn peer_label(&self, key: RxKey) -> String {
        match key {
            RxKey::Client(handle) => self
                .client_manager
                .get_hostname(handle)
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| {
                    self.client_manager
                        .active_addr(handle)
                        .map(|a| a.ip().to_string())
                        .unwrap_or_else(|| format!("client {handle}"))
                }),
            RxKey::Incoming(addr) => addr.ip().to_string(),
        }
    }

    /// Inbound file offer: validate, auto-accept into
    /// `~/Downloads/crossover/` (temp file + later rename ⇒ atomic
    /// delivery), announce to the UI. Duplicate offers for an active
    /// transfer id are ignored (review pin c); oversized offers are
    /// refused, never truncated.
    async fn handle_file_offer(
        &mut self,
        raw_key: RxKey,
        id: u32,
        size: u64,
        name_len: u16,
        name: &[u8; FILE_NAME_MAX],
    ) {
        let key = self.transfer_key(raw_key);
        let name_bytes = &name[..(name_len as usize).min(FILE_NAME_MAX)];
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return log::warn!("refusing file transfer {id} from {key}: name is not valid UTF-8");
        };
        let name = name.to_owned();
        match self
            .transfers
            .offer_inbound(key, id, name.clone(), size)
            .await
        {
            Ok(true) => {
                log::info!(
                    "accepting file transfer {id} from {key}: {name} ({size} bytes) into ~/Downloads/crossover"
                );
                let peer = self.peer_label(key);
                self.notify_frontend(FrontendEvent::TransferStarted {
                    id,
                    name,
                    size,
                    direction: TransferDirection::Receive,
                    peer,
                });
            }
            Ok(false) => log::debug!("ignoring duplicate file offer {id} from {key}"),
            Err(e) => log::warn!("refusing file transfer {id} from {key}: {e}"),
        }
    }

    /// Inbound file chunk: validate via the pure state machine, append
    /// to the temporary file, emit throttled progress. A gap pauses
    /// the transfer and re-requests the missing chunks — state is
    /// never discarded for a blip.
    async fn handle_file_chunk(
        &mut self,
        raw_key: RxKey,
        id: u32,
        seq: u32,
        len: u16,
        data: &[u8; FILE_CHUNK_DATA],
    ) {
        let key = self.transfer_key(raw_key);
        let action = {
            let Some(entry) = self.transfers.inbound.get_mut(&(key, id)) else {
                return log::debug!("file chunk from {key} for unknown transfer {id}, ignoring");
            };
            entry.last_activity = Instant::now();
            entry.transfer.chunk(seq, len, data)
        };
        match action {
            Ok(ChunkAction::Write(bytes)) => {
                let written = match self.transfers.inbound.get_mut(&(key, id)) {
                    Some(entry) => entry.file.write_all(bytes).await,
                    None => return,
                };
                match written {
                    Ok(()) => self.emit_inbound_progress(key, id),
                    Err(e) => {
                        self.abort_inbound(key, id, format!("write failed: {e}"))
                            .await
                    }
                }
            }
            // re-sent chunk after a resume, or a further out-of-order
            // chunk while a resume is already being requested
            Ok(ChunkAction::Duplicate) | Ok(ChunkAction::Wait) => {}
            // gap detected: pause and re-request the missing chunks
            Ok(ChunkAction::Resume(next_seq)) => {
                self.send_file_resume(key, id, next_seq).await;
            }
            Err(e) => self.abort_inbound(key, id, e.to_string()).await,
        }
    }

    /// Inbound file done: verify CRC, then deliver atomically
    /// (flush + rename). A CRC mismatch or truncation discards the
    /// partial file cleanly — the link stays up.
    async fn handle_file_done(&mut self, raw_key: RxKey, id: u32, crc: u32) {
        let key = self.transfer_key(raw_key);
        let Some(entry) = self.transfers.inbound.remove(&(key, id)) else {
            return log::debug!("file done from {key} for unknown transfer {id}, ignoring");
        };
        self.transfers.inbound_order.retain(|k| *k != (key, id));
        let mut entry = entry;
        if let Err(e) = entry.transfer.done(crc) {
            // clean discard: the partial file is deleted, the link
            // stays up, the transfer can be repeated. The file handle
            // is closed BEFORE the deletion (Windows cannot rename or
            // delete a file while a handle is open).
            let InboundTransfer {
                file, temp_path, ..
            } = entry;
            drop(file);
            delete_temp(&temp_path).await;
            log::warn!("file transfer {id} from {key} failed: {e}");
            self.notify_frontend(FrontendEvent::TransferFailed {
                id,
                reason: e.to_string(),
            });
            return;
        }
        let InboundTransfer {
            file,
            temp_path,
            transfer,
            ..
        } = entry;
        let name = transfer.name().to_owned();
        let sync = file.sync_all().await;
        // close the handle before the rename (Windows sharing
        // violation otherwise)
        drop(file);
        // Re-resolve the target immediately before the rename (TOCTOU
        // fix): two concurrent same-name transfers both deliver — the
        // second one is suffixed instead of replacing the first
        // transfer's delivered file. The rename stays atomic
        // (same-directory temp + rename).
        let Some(dir) = temp_path.parent().map(Path::to_path_buf) else {
            self.fail_inbound_delivery(
                id,
                &temp_path,
                "temporary file has no directory".to_owned(),
            )
            .await;
            return;
        };
        let target_path = transfer::unique_target(&dir, &name);
        if let Err(e) = transfer::ensure_within(&dir, &target_path) {
            self.fail_inbound_delivery(id, &temp_path, e.to_string())
                .await;
            return;
        }
        let result = match sync {
            Ok(()) => tokio::fs::rename(&temp_path, &target_path).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => {
                log::info!(
                    "delivered file transfer {id} from {key} to {}",
                    target_path.display()
                );
                self.notify_frontend(FrontendEvent::TransferFinished {
                    id,
                    path: target_path.to_string_lossy().into_owned(),
                });
            }
            Err(e) => {
                delete_temp(&temp_path).await;
                self.notify_frontend(FrontendEvent::TransferFailed {
                    id,
                    reason: format!("failed to finalize delivery: {e}"),
                });
            }
        }
    }

    /// Fail an inbound transfer at delivery time: delete the partial
    /// file, tell the UI.
    async fn fail_inbound_delivery(&mut self, id: u32, temp_path: &Path, reason: String) {
        log::warn!("file transfer {id} failed to deliver: {reason}");
        delete_temp(temp_path).await;
        self.notify_frontend(FrontendEvent::TransferFailed { id, reason });
    }

    /// Abort an inbound transfer: drop its state, delete the partial
    /// file, tell the UI. The link itself is unaffected.
    async fn abort_inbound(&mut self, key: RxKey, id: u32, reason: String) {
        log::warn!("aborting file transfer {id} from {key}: {reason}");
        self.transfers.drop_inbound(key, id).await;
        self.notify_frontend(FrontendEvent::TransferFailed { id, reason });
    }

    /// Throttled progress for an inbound transfer.
    fn emit_inbound_progress(&mut self, key: RxKey, id: u32) {
        let Some(entry) = self.transfers.inbound.get_mut(&(key, id)) else {
            return;
        };
        if entry.last_progress.elapsed() >= PROGRESS_INTERVAL {
            entry.last_progress = Instant::now();
            let (done, total) = (entry.transfer.received(), entry.transfer.size());
            self.notify_frontend(FrontendEvent::TransferProgress { id, done, total });
        }
    }

    /// Ask the sender of an inbound transfer to continue from
    /// `next_seq`. Configured peers are reached over the outgoing
    /// connection (a dropped resume request is retried on the next
    /// link-up transition); incoming-only peers over their listener
    /// connection.
    async fn send_file_resume(&mut self, key: RxKey, id: u32, next_seq: u32) {
        let event = ProtoEvent::FileResume { id, next_seq };
        match key {
            RxKey::Client(handle) => {
                if let Err(e) = self
                    .capture_requests
                    .send(CaptureRequest::Send(event, handle))
                {
                    log::warn!("capture request channel closed: {e}");
                }
            }
            RxKey::Incoming(addr) => self.emulation.reply(addr, event).await,
        }
    }

    /// Re-request the missing chunks of every paused inbound transfer
    /// from `key` — the resume trigger when a link comes back.
    async fn resume_peer_transfers(&mut self, key: RxKey) {
        for (id, next_seq) in self.transfers.inbound_resume_set(key) {
            log::info!(
                "link to {key} is back: requesting resume of file transfer {id} from chunk {next_seq}"
            );
            self.send_file_resume(key, id, next_seq).await;
        }
    }

    /// "Lock device" from the frontend: route a remote-lock request to
    /// `handle` over the live link. The peer must be reachable AND
    /// advertise the remote-lock capability bit; anything else is
    /// refused with a clean UI message (review pin c).
    async fn lock_peer(&mut self, handle: ClientHandle) {
        let alive = self.client_manager.alive(handle);
        let capabilities = self.client_manager.peer_capabilities(handle);
        if let Err(reason) = lock_peer_check(alive, capabilities) {
            log::warn!("lock request to client {handle} refused: {reason}");
            self.notify_frontend(FrontendEvent::Error(reason.to_owned()));
            return;
        }
        log::info!("locking client {handle} by frontend request");
        // queued on the capture task's request channel like the
        // clipboard sends: works whether capture is up or down, and
        // never blocks the service loop
        if let Err(e) = self
            .capture_requests
            .send(CaptureRequest::Send(ProtoEvent::LockPeer, handle))
        {
            log::warn!("capture request channel closed: {e}");
            self.notify_frontend(FrontendEvent::Error(
                "cannot lock device: the connection is down".to_owned(),
            ));
        }
    }

    /// A peer asked US to lock the local device (the `LockPeer` event
    /// arrived from either the capture or the emulation receive path).
    /// Two things, in order:
    ///
    /// 1. Release local capture state cleanly (ungrab + key flush +
    ///    Leave to any active client) — same flow the screensaver path
    ///    runs, because the user is walking away and the lock screen
    ///    must not trap held keys or the grab.
    /// 2. Run the configured lock command asynchronously: spawned onto
    ///    the local task set and awaited inside that spawned task, so
    ///    the single-threaded service loop is NEVER blocked while the
    ///    command runs (review pin b). The child is reaped by the
    ///    spawned task.
    async fn execute_remote_lock(&mut self) {
        self.capture.release();
        let cmd = self.config.lock_command();
        if cmd.trim().is_empty() {
            log::warn!("remote lock requested but no lock command is configured");
            return;
        }
        log::info!("executing lock command: {cmd}");
        spawn_local(async move {
            let mut child = match lock_command_process(&cmd).spawn() {
                Ok(child) => child,
                Err(e) => return log::warn!("failed to spawn lock command `{cmd}`: {e}"),
            };
            match child.wait().await {
                Ok(status) if status.success() => {
                    log::info!("lock command exited successfully")
                }
                Ok(status) => log::warn!("lock command exited with {status}"),
                Err(e) => log::warn!("lock command failed: {e}"),
            }
        });
    }

    /// "Reload session" from the frontend: the user's escape hatch for
    /// anything that looks stuck (the N9 "input stops crossing" class).
    /// Composes the existing safe-release paths: capture releases
    /// through the full teardown flow (ungrab, key flush, Leave, leave
    /// hook) and both backends are rebuilt fresh with re-registered
    /// hooks/barriers — no daemon restart required. The reload and
    /// reenable requests are queued on each task's ORDERED request
    /// channel, so the rebuild always follows the release.
    async fn reload_session(&mut self) {
        log::info!("reload session requested by the frontend");
        self.capture.reload();
        self.emulation.reload();
        // the reenables are queued after the reloads; each task
        // processes them in order (release → rebuild)
        self.emulation.reenable();
        self.capture.reenable();
    }

    /// Beam a local file to `handle` (frontend request). Validates
    /// size/name/link/capability, then spawns the streaming task.
    ///
    /// Error discipline (N8): every user-facing refusal names the
    /// EXACT source path and is logged server-side with the peer
    /// handle; a missing source file (os error 2 — the stale-reoffer
    /// case that hit a real user) is dropped with ONE log line and NO
    /// user-facing error.
    async fn send_file(&mut self, handle: ClientHandle, path: String) {
        let display_path = path.clone();
        let refuse = |reason: String| beam_error_message(&display_path, &reason);
        let path = PathBuf::from(&path);
        let meta = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // stale reference (e.g. a re-run beaming a since-deleted
                // test file): one log line, no user-facing error (N8)
                log::info!(
                    "not beaming to client {handle}: source file `{}` is gone",
                    path.display()
                );
                return;
            }
            Err(e) => {
                log::warn!(
                    "cannot beam file to client {handle}: `{}`: {e}",
                    path.display()
                );
                self.notify_frontend(refuse(e.to_string()));
                return;
            }
        };
        if !meta.is_file() {
            log::warn!(
                "cannot beam file to client {handle}: `{}` is not a regular file",
                path.display()
            );
            self.notify_frontend(refuse("not a regular file".to_owned()));
            return;
        }
        let size = meta.len();
        if size > FILE_MAX_SIZE {
            log::warn!(
                "cannot beam file to client {handle}: `{}` ({size} bytes) exceeds the cap",
                path.display()
            );
            self.notify_frontend(refuse(format!(
                "{size} bytes exceeds the cap of {FILE_MAX_SIZE} bytes"
            )));
            return;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            log::warn!(
                "cannot beam file to client {handle}: `{}` has no valid unicode name",
                path.display()
            );
            self.notify_frontend(refuse("file name is not valid unicode".to_owned()));
            return;
        };
        let name = name.to_owned();
        if name.len() > FILE_NAME_MAX {
            log::warn!(
                "cannot beam file to client {handle}: name of `{}` is too long",
                path.display()
            );
            self.notify_frontend(refuse(format!(
                "file name of {} bytes exceeds the cap of {FILE_NAME_MAX} bytes",
                name.len()
            )));
            return;
        }
        // the receiver applies the same sanitizer; refusing here
        // avoids streaming a file the peer would reject (reserved
        // device names, illegal characters — separators cannot occur
        // in a real file_name, the check is symmetric defense)
        if let Err(e) = transfer::sanitize_name(&name) {
            log::warn!(
                "cannot beam file to client {handle}: `{}`: {e}",
                path.display()
            );
            self.notify_frontend(refuse(e.to_string()));
            return;
        }
        if !self.client_manager.alive(handle) {
            log::warn!(
                "cannot beam file to client {handle}: `{}` — device unreachable",
                path.display()
            );
            self.notify_frontend(refuse("the device is unreachable".to_owned()));
            return;
        }
        if self.client_manager.peer_capabilities(handle) & CAP_FILE_TRANSFER == 0 {
            log::warn!(
                "cannot beam file to client {handle}: `{}` — no file-transfer capability",
                path.display()
            );
            self.notify_frontend(refuse(
                "the device does not support file transfer (older Crossover build?)".to_owned(),
            ));
            return;
        }
        if self.transfers.outbound.len() >= FILE_OUTBOUND_CAP {
            log::warn!(
                "cannot beam file to client {handle}: `{}` — too many concurrent transfers",
                path.display()
            );
            self.notify_frontend(refuse(
                "too many concurrent transfers, try again later".to_owned(),
            ));
            return;
        }
        let id = self.transfers.next_id();
        let peer = self.peer_label(RxKey::Client(handle));
        let (resume_tx, resume_rx) = async_mpsc::unbounded_channel();
        self.transfers
            .register_outbound(id, handle, size, resume_tx);
        log::info!("beaming {name} ({size} bytes) to client {handle} as transfer {id}");
        self.notify_frontend(FrontendEvent::TransferStarted {
            id,
            name: name.clone(),
            size,
            direction: TransferDirection::Send,
            peer,
        });
        spawn_local(run_outbound_transfer(
            OutboundJob {
                id,
                handle,
                path,
                name,
                size,
            },
            self.client_manager.clone(),
            self.file_chunk_tx.clone(),
            resume_rx,
            self.transfer_updates_tx.clone(),
        ));
    }

    /// Fold an outbound task's update into a frontend event. Finished
    /// and Failed transfers release their bookkeeping.
    async fn handle_transfer_update(&mut self, update: Option<TransferUpdate>) {
        let Some(update) = update else {
            // the updates channel is held open by the service itself;
            // park instead of spinning on an empty receiver
            std::future::pending::<()>().await;
            return;
        };
        match update {
            TransferUpdate::Progress { id, done } => {
                if let Some(total) = self.transfers.outbound.get(&id).map(|o| o.size) {
                    self.notify_frontend(FrontendEvent::TransferProgress { id, done, total });
                }
            }
            TransferUpdate::Finished { id, path } => {
                self.transfers.drop_outbound(id);
                self.notify_frontend(FrontendEvent::TransferFinished { id, path });
            }
            TransferUpdate::Failed { id, reason } => {
                log::warn!("outbound file transfer {id} failed: {reason}");
                self.transfers.drop_outbound(id);
                self.notify_frontend(FrontendEvent::TransferFailed { id, reason });
            }
            TransferUpdate::Dropped { id, reason } => {
                // N8: stale state dropped silently — the reason is
                // already logged server-side, no user-facing error
                log::debug!("outbound file transfer {id} dropped: {reason}");
                self.transfers.drop_outbound(id);
            }
        }
    }

    /// Apply a verified remote clipboard locally.
    async fn apply_remote_clipboard(&mut self, payload: Vec<u8>) {
        // whole-boundary conversion: the complete payload is validated
        // and converted once, never per chunk
        let Ok(text) = String::from_utf8(payload) else {
            return log::warn!("remote clipboard is not valid UTF-8, ignoring");
        };
        // dedupe identical consecutive claims: the peer may be
        // re-broadcasting what we just sent it (or what it already
        // has) — re-applying would churn the clipboard owner
        if !should_apply_remote(self.clipboard.last.as_deref(), &text) {
            log::debug!("ignoring identical remote clipboard");
            return;
        }
        log::info!("applying remote clipboard ({} bytes)", text.len());
        self.clipboard.last = Some(text.clone());
        self.clipboard.applying = true;
        self.write_local_clipboard(text).await;
        self.clipboard.applying = false;
    }

    /// Write to the OS clipboard via the serialized worker thread.
    async fn write_local_clipboard(&mut self, text: String) {
        match &self.clipboard.handle {
            Some(handle) => {
                if let Err(e) = handle.set(text).await {
                    log::warn!("failed to write local clipboard: {e}");
                }
            }
            None => log::warn!(
                "failed to write local clipboard: {}",
                clipboard::ClipboardError::Unsupported
            ),
        }
    }

    /// Send a clipboard payload to every configured client whose link
    /// is up and whose Hello advertised the clipboard capability. The
    /// frames are queued on the capture task's request channel from a
    /// background task so the service loop stays responsive.
    fn broadcast_clipboard(&mut self, text: &str) {
        // v1 size cap: refuse to sync oversized payloads, never
        // truncate them (a truncated clipboard that pastes garbage is
        // worse than none)
        if text.len() > lan_mouse_proto::CLIPBOARD_MAX_SIZE {
            return log::warn!(
                "clipboard of {} bytes exceeds the cap of {} bytes, refusing to sync",
                text.len(),
                lan_mouse_proto::CLIPBOARD_MAX_SIZE
            );
        }
        let targets = self.clipboard_targets();
        if targets.is_empty() {
            return log::debug!("no capable peer online, clipboard not synced");
        }
        log::info!("syncing clipboard ({} bytes) to {targets:?}", text.len());
        for handle in targets {
            self.queue_clipboard_to(text, handle);
        }
    }

    /// Configured clients that may receive clipboard events: the
    /// capability negotiation (advertised clipboard bit) plus a live
    /// link.
    fn clipboard_targets(&self) -> Vec<ClientHandle> {
        let clients: Vec<(ClientHandle, u8, bool)> = self
            .client_manager
            .client_handles()
            .into_iter()
            .map(|handle| {
                (
                    handle,
                    self.client_manager.peer_capabilities(handle),
                    self.client_manager.alive(handle),
                )
            })
            .collect();
        clipboard_targets(&clients)
    }

    /// Configured clients with a live link (no capability gate): the
    /// broadcast targets for screen-shape sync, which is decodable by
    /// every peer (legacy peers skip the unknown discriminant).
    fn live_peer_targets(&self) -> Vec<ClientHandle> {
        let clients: Vec<(ClientHandle, bool)> = self
            .client_manager
            .client_handles()
            .into_iter()
            .map(|handle| (handle, self.client_manager.alive(handle)))
            .collect();
        live_targets(&clients)
    }

    /// "Resync clipboard" from the frontend: push the current local
    /// clipboard text to all capable peers again, regardless of any
    /// dedupe state. This is the recovery path for clipboard desync.
    async fn resync_clipboard(&mut self) {
        let Some(handle) = &self.clipboard.handle else {
            return log::info!("resync requested but clipboard sync is not supported");
        };
        let Some(text) = handle.get().await else {
            return log::info!("resync requested but the clipboard holds no text");
        };
        log::info!(
            "resyncing clipboard ({} bytes) by frontend request",
            text.len()
        );
        self.clipboard.last = Some(text.clone());
        self.broadcast_clipboard(&text);
    }

    /// N2 — clipboard auto-resync on link (re)establishment toward ONE
    /// peer (the reconnect twin of `resume_peer_transfers`): a peer
    /// that died mid-clipboard transfer restarts with empty clipboard
    /// state; the file-transfer path auto-resumes on Hello but the
    /// clipboard had no equivalent (chaos-sweep scenario 6: a 275 KiB
    /// paste through a daemon restart was lost until a manual resync).
    /// Runs once per link-up (`clipboard_synced_on_link` marker). The
    /// receiver dedupes identical content, so a peer that never lost
    /// the content treats this as a no-op.
    async fn auto_resync_clipboard_to(&mut self, handle: ClientHandle) {
        let Some(os_clipboard) = self.clipboard.handle.clone() else {
            return log::debug!("auto-resync: clipboard sync is not supported");
        };
        let Some(text) = os_clipboard.get().await else {
            return log::debug!("auto-resync: local clipboard holds no text");
        };
        if text.is_empty() {
            return log::debug!("auto-resync: local clipboard is empty");
        }
        self.clipboard.last = Some(text.clone());
        log::info!(
            "auto-resyncing clipboard ({} bytes) to client {handle} after link (re)establishment",
            text.len()
        );
        self.queue_clipboard_to(&text, handle);
    }

    /// Queue the chunked clipboard frames for `text` toward a single
    /// capable client on the capture request channel (shared by the
    /// local-change broadcast and the N2 auto-resync).
    fn queue_clipboard_to(&self, text: &str, handle: ClientHandle) {
        if text.len() > lan_mouse_proto::CLIPBOARD_MAX_SIZE {
            return log::warn!(
                "clipboard of {} bytes exceeds the cap of {} bytes, refusing to sync",
                text.len(),
                lan_mouse_proto::CLIPBOARD_MAX_SIZE
            );
        }
        let frames = clipboard_frames(text.as_bytes());
        let requests = self.capture_requests.clone();
        spawn_local(async move {
            for event in frames {
                if requests.send(CaptureRequest::Send(event, handle)).is_err() {
                    log::warn!("capture request channel closed, clipboard transfer aborted");
                    return;
                }
            }
        });
    }

    fn spawn_hook_command(&self, handle: ClientHandle, kind: HookKind) {
        let cmd = match kind {
            HookKind::Enter => self.client_manager.get_enter_cmd(handle),
            HookKind::Leave => self.client_manager.get_leave_cmd(handle),
        };
        let Some(cmd) = cmd else { return };
        tokio::task::spawn_local(async move {
            log::info!("spawning {kind} hook for client {handle}");
            let mut child = match Command::new("sh").arg("-c").arg(cmd.as_str()).spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute {kind} hook for client {handle}: {e}");
                    return;
                }
            };
            match child.wait().await {
                Ok(s) => {
                    if s.success() {
                        log::info!("{kind} hook for client {handle} ({cmd}) exited successfully");
                    } else {
                        log::warn!("{kind} hook for client {handle} ({cmd}) exited with {s}");
                    }
                }
                Err(e) => log::warn!("{kind} hook for client {handle} ({cmd}): {e}"),
            }
        });
    }
}

#[derive(Clone, Copy, Debug)]
enum HookKind {
    Enter,
    Leave,
}

impl std::fmt::Display for HookKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookKind::Enter => f.write_str("enter"),
            HookKind::Leave => f.write_str("leave"),
        }
    }
}

/// Pure drift predicate for the frontend state re-sync: a client must
/// be re-broadcast when its link, control (`peer_input_ready` — the
/// peer's emulation state, updated by Pong(bool) inside the connection
/// task) or active state changed since the last broadcast.
fn live_state_drift(
    last: Option<(bool, bool, bool)>,
    link: bool,
    control: bool,
    active: bool,
) -> bool {
    last != Some((link, control, active))
}

/// Pure N8 message builder: every user-facing beam refusal names the
/// EXACT source path (the confirmed live complaint was a bare
/// `cannot beam file: No such file or directory (os error 2)` with no
/// clue which file was meant).
fn beam_error_message(path: &str, reason: &str) -> FrontendEvent {
    FrontendEvent::Error(format!("cannot beam file `{path}`: {reason}"))
}

/// Pure echo-suppression predicate for the local clipboard watcher:
/// `text` is a *new* local clipboard only when no remote apply is in
/// flight and the content differs from the last content this service
/// knows it placed on the OS clipboard. Without this guard a machine
/// would re-broadcast its own incoming clipboard forever (adoption f).
fn is_new_local_clipboard(last: Option<&str>, applying: bool, text: &str) -> bool {
    !applying && last != Some(text)
}

/// Pure N2 auto-resync decision: the clipboard must be re-broadcast to
/// a peer when its link is up, it advertises the clipboard capability,
/// and this link-up has not been served yet (`synced` marker). The
/// marker is cleared when the link drops, so every link-up gets
/// exactly one re-broadcast.
fn clipboard_auto_resync_needed(synced: Option<bool>, alive: bool, capabilities: u8) -> bool {
    alive && capabilities & CAP_CLIPBOARD != 0 && synced != Some(true)
}

/// Pure receiver-side dedupe: an incoming clipboard identical to the
/// content already applied must not be re-applied (adoption e —
/// identical consecutive claims are dropped, avoiding selection-claim
/// churn on the OS clipboard owner).
fn should_apply_remote(last: Option<&str>, text: &str) -> bool {
    last != Some(text)
}

/// Pure target selection for a clipboard broadcast: a client receives
/// clipboard events only when its Hello advertised the clipboard
/// capability bit (bit 0) AND its link is up. A peer without the bit
/// never receives clipboard events (capability negotiation), a stale
/// link never gets them either (the transfer would be silently
/// dropped anyway).
fn clipboard_targets(clients: &[(ClientHandle, u8, bool)]) -> Vec<ClientHandle> {
    capable_targets(clients, CAP_CLIPBOARD)
}

/// Pure target selection for a capability-scoped broadcast (clipboard
/// bit 0, file transfer bit 1): a client receives the corresponding
/// events only when its Hello advertised the bit AND its link is up.
fn capable_targets(clients: &[(ClientHandle, u8, bool)], bit: u8) -> Vec<ClientHandle> {
    clients
        .iter()
        .filter(|&&(_, capabilities, alive)| capabilities & bit != 0 && alive)
        .map(|&(handle, _, _)| handle)
        .collect()
}

/// Pure target selection for a capability-ungated broadcast: every
/// configured client whose link is up receives it.
fn live_targets(clients: &[(ClientHandle, bool)]) -> Vec<ClientHandle> {
    clients
        .iter()
        .filter(|&&(_, alive)| alive)
        .map(|&(handle, _)| handle)
        .collect()
}

/// The LOUD, NAMED secure-desktop notice (upstream ledger item 9).
/// The exact wording is pinned by a test so the named-message contract
/// cannot silently regress.
pub const SECURE_DESKTOP_MESSAGE: &str =
    "UAC prompt active — Crossover input cannot reach the secure desktop. Use local keyboard.";

/// Pure stall predicate for file transfers: a transfer silent for
/// longer than [`TRANSFER_STALL_TIMEOUT`] is aborted (paused, then
/// abandoned only when the peer is genuinely gone).
fn stall_expired(last_activity: Instant, now: Instant) -> bool {
    now.duration_since(last_activity) > TRANSFER_STALL_TIMEOUT
}

/// Pure classification: which capability bit an inbound frame REQUIRES
/// from the sender under symmetric capability enforcement (Task 10
/// parked minor). The sender's Hello advertises a bitmask; a peer that
/// never advertised the corresponding bit must not send the
/// corresponding frames (a receiving side that ignores this accepts
/// frames its own sender side would refuse — asymmetric).
///
/// `None` for events that carry no capability requirement (liveness,
/// session control, screen-shape sync — decodable by every peer).
fn required_capability(event: &ProtoEvent) -> Option<u8> {
    match event {
        ProtoEvent::ClipboardGrab { .. }
        | ProtoEvent::ClipboardChunk { .. }
        | ProtoEvent::ClipboardDone { .. } => Some(CAP_CLIPBOARD),
        ProtoEvent::FileOffer { .. }
        | ProtoEvent::FileChunk { .. }
        | ProtoEvent::FileDone { .. }
        | ProtoEvent::FileResume { .. } => Some(CAP_FILE_TRANSFER),
        ProtoEvent::LockPeer => Some(CAP_REMOTE_LOCK),
        _ => None,
    }
}

/// Pure enforcement decision: an inbound frame requiring `bit` is
/// accepted only when the peer's capabilities are KNOWN and advertise
/// it. Unknown capability state (an unregistered incoming peer whose
/// Hello was never mapped) must not reject: enforcement must never
/// break the one-way setups where no configured client exists.
fn inbound_caps_allow(known: bool, capabilities: u8, bit: u8) -> bool {
    !known || capabilities & bit != 0
}

/// Pure pre-flight check for a frontend remote-lock request: the peer
/// must have a live link AND advertise the remote-lock capability bit
/// ([`CAP_REMOTE_LOCK`]). The returned message is shown to the user
/// verbatim (review pin c: "peer too old" comes from capability-bit
/// knowledge, not from a silent skip).
fn lock_peer_check(alive: bool, capabilities: u8) -> Result<(), &'static str> {
    if !alive {
        return Err("cannot lock device: the device is unreachable");
    }
    if capabilities & CAP_REMOTE_LOCK == 0 {
        return Err("cannot lock device: peer too old for remote lock (older Crossover build?)");
    }
    Ok(())
}

/// Build the async command that runs the configured lock command
/// string. Unix runs it through the shell (arbitrary commands like
/// `xflock4` wrappers work); Windows spawns the program with
/// whitespace-split arguments directly — no shell (the default
/// `rundll32.exe user32.dll,LockWorkStation` needs none, and a shell
/// child would flash a console window; CREATE_NO_WINDOW suppresses
/// one for the spawned program too).
fn lock_command_process(cmd: &str) -> tokio::process::Command {
    #[cfg(unix)]
    {
        let mut command = tokio::process::Command::new("sh");
        command.arg("-c").arg(cmd);
        command
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut parts = cmd.split_whitespace();
        let program = parts.next().unwrap_or_default().to_owned();
        let mut command = tokio::process::Command::new(program);
        for arg in parts {
            command.arg(arg);
        }
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beam_error_names_the_exact_path() {
        // N8 (a): the confirmed live complaint had NO path in the
        // message — the user had no idea which file was meant
        match beam_error_message(
            "C:\\tmp\\tx50.bin",
            "No such file or directory (os error 2)",
        ) {
            FrontendEvent::Error(msg) => {
                assert!(msg.contains("tx50.bin"), "path must be named: {msg}");
                assert!(msg.contains("os error 2"), "reason must be kept: {msg}");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn stale_source_is_the_silent_drop_kind() {
        // N8 (b): os error 2 is the stale-reoffer signature — dropped
        // with one log line, never surfaced to the UI. A real os error
        // 2 decodes to NotFound, which is what the code matches on.
        let e = std::io::Error::from_raw_os_error(2);
        assert_eq!(e.raw_os_error(), Some(2));
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        // permission errors are NOT stale drops and must stay loud
        let denied = std::io::Error::from_raw_os_error(5);
        assert_ne!(denied.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn clipboard_auto_resync_fires_once_per_link_up() {
        // fresh link-up with a capable peer: sync
        assert!(clipboard_auto_resync_needed(None, true, CAP_CLIPBOARD));
        // already served on this link-up: never again
        assert!(!clipboard_auto_resync_needed(
            Some(true),
            true,
            CAP_CLIPBOARD
        ));
        // link down: nothing to do (the marker is cleared by the caller)
        assert!(!clipboard_auto_resync_needed(None, false, CAP_CLIPBOARD));
        assert!(!clipboard_auto_resync_needed(
            Some(true),
            false,
            CAP_CLIPBOARD
        ));
        // peer without the clipboard capability: never
        assert!(!clipboard_auto_resync_needed(None, true, CAP_FILE_TRANSFER));
        assert!(!clipboard_auto_resync_needed(None, true, 0));
        // a marker left over from a PREVIOUS link-up must not suppress a
        // fresh one (the caller clears it on link-down; this pins that
        // a stale Some(true) without a clear is still treated as served)
        assert!(!clipboard_auto_resync_needed(
            Some(true),
            true,
            CAP_CLIPBOARD
        ));
    }

    #[test]
    fn drift_on_control_change_alone() {
        // link and active constant, control flips: must re-broadcast
        // (the reviewed gap: green "input ready" rendered while the peer
        // cannot receive input)
        assert!(live_state_drift(
            Some((true, true, true)),
            true,
            false,
            true
        ));
        assert!(live_state_drift(
            Some((true, false, true)),
            true,
            true,
            true
        ));
    }

    #[test]
    fn drift_on_link_and_active_change() {
        assert!(live_state_drift(
            Some((true, true, true)),
            false,
            true,
            true
        ));
        assert!(live_state_drift(
            Some((true, true, false)),
            true,
            true,
            true
        ));
        assert!(live_state_drift(None, true, true, true));
    }

    #[test]
    fn no_drift_when_state_constant() {
        assert!(!live_state_drift(
            Some((true, true, true)),
            true,
            true,
            true
        ));
        assert!(!live_state_drift(
            Some((false, false, false)),
            false,
            false,
            false
        ));
    }

    /// Capability negotiation (bit unset → clipboard events are never
    /// emitted; bit set → flow).
    #[test]
    fn clipboard_targets_require_capability_bit() {
        let clients = [
            (1, 0b0000_0000, true),    // legacy peer: no bit → excluded
            (2, CAP_CLIPBOARD, true),  // capable + alive → included
            (3, CAP_CLIPBOARD, false), // capable but link down → excluded
            (4, 0b0000_0010, true),    // unknown future bit only → excluded
            (5, 0b0000_0011, true),    // clipboard bit + future bits → included
        ];
        assert_eq!(clipboard_targets(&clients), vec![2, 5]);
    }

    /// Screen-shape sync targets: every live peer, no capability gate.
    #[test]
    fn screen_shape_targets_are_all_live_peers() {
        let clients = [(1, true), (2, false), (3, true)];
        assert_eq!(live_targets(&clients), vec![1, 3]);
    }

    // -- symmetric capability enforcement (Task 10 parked minor) --------

    /// Clipboard frames require the clipboard bit, file frames the
    /// file-transfer bit, LockPeer the remote-lock bit; liveness,
    /// session control and screen-shape sync require nothing.
    #[test]
    fn required_capability_classification() {
        assert_eq!(
            required_capability(&ProtoEvent::ClipboardGrab { len: 1 }),
            Some(CAP_CLIPBOARD)
        );
        assert_eq!(
            required_capability(&ProtoEvent::ClipboardDone { crc32: 0 }),
            Some(CAP_CLIPBOARD)
        );
        assert_eq!(
            required_capability(&ProtoEvent::FileOffer {
                id: 1,
                size: 1,
                name_len: 0,
                name: [0; FILE_NAME_MAX],
            }),
            Some(CAP_FILE_TRANSFER)
        );
        assert_eq!(
            required_capability(&ProtoEvent::FileResume { id: 1, next_seq: 0 }),
            Some(CAP_FILE_TRANSFER)
        );
        assert_eq!(
            required_capability(&ProtoEvent::LockPeer),
            Some(CAP_REMOTE_LOCK)
        );
        // no capability requirement: session control + liveness + shape
        assert_eq!(required_capability(&ProtoEvent::Ping), None);
        assert_eq!(required_capability(&ProtoEvent::Pong(true)), None);
        assert_eq!(
            required_capability(&ProtoEvent::Enter(lan_mouse_proto::Position::Left)),
            None
        );
        assert_eq!(required_capability(&ProtoEvent::Leave(0)), None);
        assert_eq!(
            required_capability(&ProtoEvent::ScreenSize {
                width: 1,
                height: 1
            }),
            None
        );
        assert_eq!(
            required_capability(&ProtoEvent::Hello {
                commit: [0; 8],
                capabilities: 0,
            }),
            None
        );
    }

    /// The enforcement decision: known caps without the bit → dropped;
    /// known caps with the bit → accepted; UNKNOWN caps → never
    /// rejected (one-way setups must keep working).
    #[test]
    fn inbound_caps_decision() {
        // known + advertised: accepted
        assert!(inbound_caps_allow(true, CAP_CLIPBOARD, CAP_CLIPBOARD));
        // known + unrelated bits only: dropped (symmetric enforcement)
        assert!(!inbound_caps_allow(true, CAP_FILE_TRANSFER, CAP_CLIPBOARD));
        assert!(!inbound_caps_allow(true, 0, CAP_REMOTE_LOCK));
        // unknown caps: never rejected (one-way setups, Hello not yet mapped)
        assert!(inbound_caps_allow(false, 0, CAP_CLIPBOARD));
    }

    /// The secure-desktop notice is LOUD and NAMED (ledger item 9):
    /// it must name the cause (UAC / secure desktop) and the action
    /// (use the local keyboard), never a silent blindness.
    #[test]
    fn secure_desktop_message_names_cause_and_action() {
        let msg = SECURE_DESKTOP_MESSAGE;
        assert!(msg.contains("UAC"), "must name UAC: {msg}");
        assert!(
            msg.contains("secure desktop"),
            "must name the secure desktop: {msg}"
        );
        assert!(
            msg.contains("local keyboard"),
            "must give the action: {msg}"
        );
    }

    /// Echo suppression: a clipboard identical to what this service
    /// last placed on the OS clipboard is never treated as a new local
    /// change (infinite ping-pong guard).
    #[test]
    fn echo_of_applied_clipboard_is_suppressed() {
        assert!(!is_new_local_clipboard(Some("hello"), false, "hello"));
        assert!(is_new_local_clipboard(Some("hello"), false, "world"));
        assert!(is_new_local_clipboard(None, false, "hello"));
    }

    /// While a remote apply is in flight the watcher may report a
    /// pre-write value polled before our Set landed — it must be
    /// dropped, otherwise the stale clipboard would be re-broadcast.
    #[test]
    fn watcher_events_during_remote_apply_are_dropped() {
        assert!(!is_new_local_clipboard(Some("stale"), true, "stale"));
        assert!(!is_new_local_clipboard(Some("new"), true, "stale"));
    }

    /// Receiver-side dedupe: identical consecutive claims are not
    /// re-applied.
    #[test]
    fn identical_remote_claim_is_deduped() {
        assert!(!should_apply_remote(Some("same"), "same"));
        assert!(should_apply_remote(Some("old"), "new"));
        assert!(should_apply_remote(None, "anything"));
    }

    /// Inbound transfers from clients whose link went down are reaped:
    /// a disconnect mid-transfer must not leak up to 1 MiB of buffered
    /// payload per blip.
    #[test]
    fn inbound_transfer_reaped_when_client_link_drops() {
        let mut sync = ClipboardSync::inert();
        sync.grab_inbound(RxKey::Client(1), 100).unwrap();
        sync.grab_inbound(RxKey::Client(2), 100).unwrap();
        sync.grab_inbound(RxKey::Incoming("10.0.0.1:1".parse().unwrap()), 100)
            .unwrap();

        // client 1's link is down, client 2's is up; incoming keys are
        // reaped on the Disconnected event, not here
        sync.reap_dead_clients(|handle| handle == 2);
        assert!(!sync.inbound.contains_key(&RxKey::Client(1)));
        assert!(sync.inbound.contains_key(&RxKey::Client(2)));
        assert!(
            sync.inbound
                .contains_key(&RxKey::Incoming("10.0.0.1:1".parse().unwrap()))
        );
    }

    /// Transfers from peers that grab but never finish are evicted
    /// FIFO once more than `INBOUND_CAP` concurrent transfers exist,
    /// bounding buffered memory on a long-lived daemon.
    #[test]
    fn inbound_transfers_capped_with_fifo_eviction() {
        let mut sync = ClipboardSync::inert();
        for handle in 0..(INBOUND_CAP as u64 + 1) {
            sync.grab_inbound(RxKey::Client(handle), 100).unwrap();
        }
        // the oldest transfer (client 0) was evicted
        assert!(!sync.inbound.contains_key(&RxKey::Client(0)));
        assert_eq!(sync.inbound.len(), INBOUND_CAP);
        assert_eq!(sync.inbound_order.len(), INBOUND_CAP);
        // the newest transfer survived
        assert!(
            sync.inbound
                .contains_key(&RxKey::Client(INBOUND_CAP as u64))
        );

        // completing a transfer removes it from both the map and the
        // eviction order
        sync.drop_inbound(RxKey::Client(1));
        assert!(!sync.inbound.contains_key(&RxKey::Client(1)));
        assert!(!sync.inbound_order.contains(&RxKey::Client(1)));
    }

    // -- file transfers -----------------------------------------------------

    /// The duplicate-offer guard (review pin c): a second offer for a
    /// transfer id that is already active is ignored, not accepted.
    #[tokio::test]
    async fn duplicate_file_offer_is_ignored() {
        let mut transfers = TransferSync::default();
        let key = RxKey::Client(1);
        assert!(
            transfers
                .offer_inbound(key, 7, "a.txt".to_owned(), 100)
                .await
                .unwrap(),
            "first offer must be accepted"
        );
        assert!(
            !transfers
                .offer_inbound(key, 7, "a.txt".to_owned(), 100)
                .await
                .unwrap(),
            "second offer for the same id must be ignored"
        );
        assert_eq!(transfers.inbound.len(), 1);
    }

    /// Inbound file transfers are capped FIFO like the clipboard
    /// ones; the evicted transfer's partial file is deleted so no
    /// `.part` litter accumulates.
    #[tokio::test]
    async fn file_inbound_capped_with_fifo_eviction() {
        let mut transfers = TransferSync::default();
        let mut temp_paths = Vec::new();
        for id in 0..(FILE_INBOUND_CAP as u32 + 1) {
            let key = RxKey::Client(id as u64);
            transfers
                .offer_inbound(key, id, format!("f{id}.txt"), 100)
                .await
                .unwrap();
            temp_paths.push(transfers.inbound[&(key, id)].temp_path.clone());
        }
        // the oldest transfer (id 0) was evicted, its partial file deleted
        assert!(!transfers.inbound.contains_key(&(RxKey::Client(0), 0)));
        assert_eq!(transfers.inbound.len(), FILE_INBOUND_CAP);
        assert!(
            !temp_paths[0].exists(),
            "evicted transfer's partial file must be deleted"
        );
        // the newest transfer survived
        assert!(transfers.inbound.contains_key(&(
            RxKey::Client(FILE_INBOUND_CAP as u64),
            FILE_INBOUND_CAP as u32
        )));
    }

    /// Oversized file offers are refused, never truncated.
    #[tokio::test]
    async fn file_inbound_refuses_oversized() {
        let mut transfers = TransferSync::default();
        assert!(
            transfers
                .offer_inbound(RxKey::Client(1), 1, "big.bin".to_owned(), FILE_MAX_SIZE + 1)
                .await
                .is_err()
        );
        assert!(transfers.inbound.is_empty());
    }

    /// CRITICAL fix: a peer-supplied name attempting path traversal
    /// (or a reserved device name) is refused before any file is
    /// created — nothing escapes the download directory and no state
    /// is kept.
    #[tokio::test]
    async fn file_inbound_refuses_unsafe_names() {
        let mut transfers = TransferSync::default();
        for name in [
            "..\\..\\evil.exe",
            "../../evil.exe",
            "C:\\evil.exe",
            "/tmp/x",
            "foo/../../bar",
            "CON.txt",
            "",
        ] {
            assert!(
                transfers
                    .offer_inbound(RxKey::Client(1), 1, name.to_owned(), 100)
                    .await
                    .is_err(),
                "{name:?} must be refused"
            );
            assert!(
                transfers.inbound.is_empty(),
                "no state may survive a refused unsafe name"
            );
        }
    }

    /// Target selection for a file beam: the peer must advertise the
    /// file-transfer capability bit (bit 1) AND have a live link.
    #[test]
    fn file_targets_require_capability_bit() {
        let clients = [
            (1, 0b0000_0000, true),        // legacy peer: no bits → excluded
            (2, CAP_FILE_TRANSFER, true),  // capable + alive → included
            (3, CAP_FILE_TRANSFER, false), // capable but link down → excluded
            (4, CAP_CLIPBOARD, true),      // clipboard only → excluded
            (5, 0b0000_0011, true),        // clipboard + file → included
        ];
        assert_eq!(capable_targets(&clients, CAP_FILE_TRANSFER), vec![2, 5]);
        assert_eq!(capable_targets(&clients, CAP_CLIPBOARD), vec![4, 5]);
    }

    /// Stall boundary: a transfer silent for less than the stall
    /// timeout is paused, not aborted; past the timeout it is aborted.
    #[test]
    fn transfer_stall_boundary() {
        let now = Instant::now();
        let last = now - (TRANSFER_STALL_TIMEOUT - Duration::from_secs(1));
        assert!(!stall_expired(last, now));
        let last = now - (TRANSFER_STALL_TIMEOUT + Duration::from_secs(1));
        assert!(stall_expired(last, now));
    }

    // -- remote lock ---------------------------------------------------------

    /// Frontend lock-request pre-flight: an unreachable peer and a peer
    /// without the remote-lock capability bit are both refused with a
    /// clean message for the UI.
    #[test]
    fn lock_peer_check_gates_unreachable_and_legacy_peers() {
        // healthy peer: allowed
        assert_eq!(
            lock_peer_check(true, CAP_REMOTE_LOCK),
            Ok(()),
            "capable, reachable peer may be locked"
        );
        // unreachable: refused (clean UI message, review pin c)
        assert_eq!(
            lock_peer_check(false, CAP_REMOTE_LOCK),
            Err("cannot lock device: the device is unreachable")
        );
        // legacy peer (no Hello capability byte, or bit unset): refused
        assert_eq!(
            lock_peer_check(true, 0),
            Err("cannot lock device: peer too old for remote lock (older Crossover build?)")
        );
        // unrelated capability bits do not unlock remote lock
        assert_eq!(
            lock_peer_check(true, CAP_CLIPBOARD | CAP_FILE_TRANSFER),
            Err("cannot lock device: peer too old for remote lock (older Crossover build?)")
        );
    }

    /// The default Windows lock command parses into the rundll32
    /// program and its LockWorkStation argument (shell-free spawn).
    #[cfg(windows)]
    #[test]
    fn default_lock_command_splits_into_program_and_args() {
        let command = lock_command_process(crate::config::DEFAULT_LOCK_COMMAND);
        let std_command = command.as_std();
        assert!(
            std_command
                .get_program()
                .to_string_lossy()
                .eq_ignore_ascii_case("rundll32.exe"),
            "program must be rundll32.exe, got {:?}",
            std_command.get_program()
        );
        assert_eq!(
            std_command.get_args().len(),
            1,
            "LockWorkStation is a single argument"
        );
    }
}
