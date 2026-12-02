//! Chunked file transfer state machine ("beam a file").
//!
//! Mirrors the Task 10 clipboard layer's discipline ([`lan_mouse_proto`]
//! chunk scheme, validate-before-read, refuse-not-truncate) but diverges
//! where the file format requires it: a chunk carries the transfer `id`,
//! chunks stream straight to disk (never buffered in RAM), a mid-stream
//! gap PAUSES the transfer instead of discarding it (resume via
//! [`lan_mouse_proto::ProtoEvent::FileResume`]), and delivery is atomic
//! (temporary file + rename — a partially written final file can never
//! exist).
//!
//! The state machines here are pure: they validate and classify, the
//! service performs the disk I/O and frame routing.

use std::path::{Path, PathBuf};

use lan_mouse_proto::{Crc32, FILE_CHUNK_DATA, FILE_MAX_SIZE, FILE_NAME_MAX};
use thiserror::Error;

/// errors surfaced by the file transfer state machines
#[derive(Debug, Error, PartialEq, Eq)]
pub enum TransferError {
    /// the offered file exceeds [`FILE_MAX_SIZE`]; refused, never
    /// truncated
    #[error("file of {0} bytes exceeds the cap of {FILE_MAX_SIZE} bytes")]
    TooLarge(u64),
    /// the offered file name exceeds [`FILE_NAME_MAX`] bytes
    #[error("file name of {0} bytes exceeds the cap of {FILE_NAME_MAX} bytes")]
    NameTooLong(usize),
    /// the offered file name is unsafe (path traversal, absolute path,
    /// reserved device name, illegal characters) — refused, never
    /// sanitized into something else silently
    #[error("refusing unsafe file name {0:?}")]
    BadName(String),
    /// a built delivery path failed the containment check (defense in
    /// depth: it must resolve inside the download directory)
    #[error("delivery path escapes the download directory: {0}")]
    EscapesDownloadDir(String),
    /// a chunk or done event arrived with no transfer in progress
    #[error("file chunk without a transfer in progress")]
    NotActive,
    /// the chunk declares more valid bytes than the chunk can carry
    #[error(
        "file chunk declares {0} valid bytes, exceeding the chunk capacity of {FILE_CHUNK_DATA} bytes"
    )]
    ChunkTooLarge(u16),
    /// the chunk would push the received byte count past the announced
    /// file size
    #[error("file chunk would exceed the announced file size")]
    Overflow,
    /// the transfer finished before the announced file size was complete
    #[error("file transfer incomplete: {received} of {expected} bytes")]
    Incomplete { received: u64, expected: u64 },
    /// the received file does not match the announced CRC
    #[error("file CRC mismatch (expected {expected:#010x}, got {got:#010x})")]
    CrcMismatch { expected: u32, got: u32 },
}

/// Windows reserved device names (case-insensitive, with or without
/// any extension): creating a file with such a name targets a device,
/// not a file. `CON.txt` is just as reserved as `CON`.
const WINDOWS_RESERVED_DEVICES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate a peer-supplied file name (CRITICAL fix: the name must
/// never influence WHERE the file is written, only what it is called
/// inside the download directory).
///
/// Rejected: empty names, path separators (`/`, `\`), `..` (and `.`)
/// components, absolute or prefixed paths (a `C:` prefix without a
/// separator still replaces the join base on Windows — the colon is
/// rejected outright, which also kills alternate data streams),
/// Windows reserved device names (with or without extension),
/// control characters and the remaining Windows-illegal characters
/// (`< > | ? * "`), trailing dots/spaces (Windows strips them, which
/// could turn a rejected reserved name into a valid device name).
///
/// Clean names pass through **unchanged** — the transfer is refused,
/// never silently renamed.
pub fn sanitize_name(name: &str) -> Result<String, TransferError> {
    let reject = |why: &str| Err(TransferError::BadName(format!("{name:?}: {why}")));
    if name.is_empty() || name.trim().is_empty() {
        return reject("empty");
    }
    // any separator makes the name a multi-component or absolute path
    if name.contains('/') || name.contains('\\') {
        return reject("contains a path separator");
    }
    if name == "." || name == ".." {
        return reject("relative directory component");
    }
    // defense in depth for absolute/prefixed paths; unreachable after
    // the separator and colon checks above, kept explicit
    if Path::new(name).is_absolute() {
        return reject("absolute path");
    }
    // Windows-illegal characters; the colon additionally prevents
    // drive-prefix (`C:evil.exe`) and NTFS alternate-data-stream names
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, ':' | '<' | '>' | '|' | '?' | '*' | '"'))
    {
        return reject("illegal character");
    }
    // Windows strips trailing dots and spaces; a trailing dot could
    // turn "CON." into the reserved "CON"
    if name.ends_with('.') || name.ends_with(' ') {
        return reject("trailing dot or space");
    }
    // reserved device name, compared on the part before the first dot
    // so `CON.txt` is refused exactly like `CON`
    let stem = name.split('.').next().unwrap_or("");
    if WINDOWS_RESERVED_DEVICES
        .iter()
        .any(|device| device.eq_ignore_ascii_case(stem))
    {
        return reject("reserved device name");
    }
    Ok(name.to_owned())
}

/// Defense in depth behind [`sanitize_name`]: verify a built delivery
/// path cannot resolve outside `dir` (fail closed). The name is a
/// single normal component by construction; this re-checks after
/// joining — lexically (no `..`/root/prefix components beyond the
/// directory) and by canonicalizing the containing directory.
pub fn ensure_within(dir: &Path, path: &Path) -> Result<(), TransferError> {
    let escape =
        |why: String| TransferError::EscapesDownloadDir(format!("{}: {why}", path.display()));
    let dir_canonical = dir
        .canonicalize()
        .map_err(|e| escape(format!("download directory missing: {e}")))?;
    let suffix = path
        .strip_prefix(dir)
        .map_err(|_| escape("not inside the download directory".to_owned()))?;
    for component in suffix.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err(escape("contains a non-normal path component".to_owned()));
        }
    }
    // the file itself may not exist yet; its directory must resolve
    // inside the canonicalized download directory
    let parent = path.parent().unwrap_or(dir);
    let parent_canonical = parent
        .canonicalize()
        .map_err(|e| escape(format!("cannot resolve containing directory: {e}")))?;
    if !parent_canonical.starts_with(&dir_canonical) {
        return Err(escape("resolves outside the download directory".to_owned()));
    }
    Ok(())
}

/// What the receiver must do with a validated [`ProtoEvent::FileChunk`].
#[derive(Debug, PartialEq, Eq)]
pub enum ChunkAction<'a> {
    /// append the validated payload bytes to the temporary file
    Write(&'a [u8]),
    /// a chunk the receiver already has (re-sent after a resume) —
    /// idempotently ignored, the transfer state is untouched
    Duplicate,
    /// a gap was detected: pause and re-request the missing chunks
    /// starting at `u32` (the next sequence number the receiver expects)
    Resume(u32),
    /// a gap is already being re-requested; further out-of-order chunks
    /// are ignored until the stream catches up
    Wait,
}

/// Stateful receiver for one file transfer: [`RxTransfer::offer`] →
/// [`RxTransfer::chunk`]… → [`RxTransfer::done`].
///
/// Unlike the clipboard assembler, a gap does NOT clear the state: the
/// transfer pauses (chunks already written to the temporary file are
/// kept) and the service re-requests the missing chunks. Only CRC
/// mismatch / truncation at `done()` discard the transfer cleanly while
/// the link stays up.
#[derive(Debug)]
pub struct RxTransfer {
    id: u32,
    name: String,
    /// announced file size in bytes
    size: u64,
    /// sequence number the next chunk must carry
    next_seq: u32,
    /// bytes written so far
    received: u64,
    /// running CRC over the accepted payload bytes
    crc: Crc32,
    /// a gap was detected and a resume is being awaited
    awaiting_resume: bool,
    /// a transfer is in progress (cleared on abort/finish/completion)
    active: bool,
}

impl RxTransfer {
    /// Start an inbound transfer for a file of `name` and `size`.
    /// Oversized files ([`TransferError::TooLarge`]), oversized names
    /// ([`TransferError::NameTooLong`]) and unsafe names
    /// ([`TransferError::BadName`] — path traversal, absolute paths,
    /// reserved device names, illegal characters) are refused, never
    /// truncated or silently rewritten.
    pub fn offer(id: u32, name: String, size: u64) -> Result<Self, TransferError> {
        if size > FILE_MAX_SIZE {
            return Err(TransferError::TooLarge(size));
        }
        if name.len() > FILE_NAME_MAX {
            return Err(TransferError::NameTooLong(name.len()));
        }
        let name = sanitize_name(&name)?;
        Ok(Self {
            id,
            name,
            size,
            next_seq: 0,
            received: 0,
            crc: Crc32::new(),
            awaiting_resume: false,
            active: true,
        })
    }

    /// Feed one chunk. The declared length is validated against the
    /// chunk capacity and the remaining byte count BEFORE any payload
    /// byte is consumed. Duplicates (re-sent after a resume) are
    /// idempotently ignored; a gap pauses the transfer and yields
    /// [`ChunkAction::Resume`] with the missing sequence number.
    pub fn chunk<'a>(
        &mut self,
        seq: u32,
        len: u16,
        data: &'a [u8; FILE_CHUNK_DATA],
    ) -> Result<ChunkAction<'a>, TransferError> {
        // a discarded (aborted/failed/finished) transfer accepts
        // nothing: later frames are rejected, never mis-applied
        if !self.active {
            return Err(TransferError::NotActive);
        }
        // duplicates (re-sent after a resume) are idempotently ignored:
        // the bytes are already on disk, the transfer state is untouched
        if seq < self.next_seq {
            return Ok(ChunkAction::Duplicate);
        }
        // a gap: pause the transfer (never discard — the already-written
        // bytes stay on disk) and re-request the missing chunks
        if seq > self.next_seq {
            let action = if self.awaiting_resume {
                ChunkAction::Wait
            } else {
                self.awaiting_resume = true;
                ChunkAction::Resume(self.next_seq)
            };
            return Ok(action);
        }
        if len as usize > FILE_CHUNK_DATA {
            return Err(TransferError::ChunkTooLarge(len));
        }
        // validate-before-read: a chunk that would push the received
        // byte count past the announced size is refused, never silently
        // truncated
        let remaining = self.size - self.received;
        if len as u64 > remaining {
            return Err(TransferError::Overflow);
        }
        let bytes = &data[..len as usize];
        self.crc.update(bytes);
        self.received += len as u64;
        self.next_seq = seq.wrapping_add(1);
        self.awaiting_resume = false;
        Ok(ChunkAction::Write(bytes))
    }

    /// Complete the transfer: verify the received byte count and the
    /// CRC. On success the service flushes, closes and renames the
    /// temporary file (atomic delivery). Every error clears the state —
    /// the partial file is discarded cleanly and the link stays up.
    pub fn done(&mut self, crc: u32) -> Result<(), TransferError> {
        if !self.active {
            return Err(TransferError::NotActive);
        }
        if self.received != self.size {
            let (received, expected) = (self.received, self.size);
            self.clear();
            return Err(TransferError::Incomplete { received, expected });
        }
        let got = self.crc.value();
        self.clear();
        if got != crc {
            return Err(TransferError::CrcMismatch { expected: crc, got });
        }
        Ok(())
    }

    /// Drop the transfer state (abort). The service deletes the
    /// temporary file; nothing partial is ever delivered.
    pub fn clear(&mut self) {
        self.active = false;
        self.next_seq = 0;
        self.received = 0;
        self.crc = Crc32::new();
        self.awaiting_resume = false;
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn received(&self) -> u64 {
        self.received
    }

    /// the next sequence number the receiver expects — the value to put
    /// into a [`ProtoEvent::FileResume`] re-request
    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// true while a gap is detected and the missing chunks are being
    /// re-requested
    pub fn awaiting_resume(&self) -> bool {
        self.awaiting_resume
    }
}

// ---------------------------------------------------------------------------
// delivery helpers (pure path computation; the service performs the I/O)
// ---------------------------------------------------------------------------

/// The directory inbound files are beamed into:
/// `~/Downloads/crossover/` (created on demand; falls back to the
/// system temp directory when the home directory cannot be determined).
pub fn download_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|_| !cfg!(windows))
        .or_else(|| std::env::var_os("USERPROFILE"));
    let base = match home {
        Some(home) => PathBuf::from(home).join("Downloads"),
        None => std::env::temp_dir().join("crossover-downloads"),
    };
    let dir = base.join("crossover");
    // created on demand; a failure (read-only dir) is surfaced by the
    // file create that follows, not here
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// The final delivery path for `name` inside `dir`, never colliding
/// with an existing file: `notes.txt` → `notes.txt`, then
/// `notes (2).txt`, `notes (3).txt`, …
///
/// The receiver resolves this **immediately before the final rename**
/// (not at offer time): two concurrent transfers of the same name both
/// complete and deliver — the second is suffixed instead of
/// replacing the first transfer's delivered file. The rename itself
/// stays atomic (temp + rename, same directory).
pub fn unique_target(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    for i in 2u32.. {
        let candidate = match ext {
            Some(ext) => dir.join(format!("{stem} ({i}).{ext}")),
            None => dir.join(format!("{stem} ({i})")),
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("the extensionless loop cannot exhaust u32 retries")
}

/// The temporary file path for a transfer: same directory as the
/// target (same volume — the atomic rename requirement), marked `.part`
/// and tagged with the transfer id so concurrent transfers never touch
/// the same temp file.
pub fn temp_target(dir: &Path, name: &str, id: u32) -> PathBuf {
    dir.join(format!("{name}.crossover-{id:x}.part"))
}

// ---------------------------------------------------------------------------
// tests — the Task 11 brief's state machine suite
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_proto::{ProtoEvent, crc32, file_frames};

    /// deterministic pseudo-random payload covering all byte values
    fn pattern(len: usize) -> Vec<u8> {
        let mut state = 0xfeed_beefu32;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    /// Feed `events` (chunk frames from [`file_frames`]) into an active
    /// transfer, collecting validated payload bytes.
    fn stream(assembler: &mut RxTransfer, events: &[ProtoEvent]) -> Vec<u8> {
        let mut sink = Vec::new();
        for event in events {
            if let ProtoEvent::FileChunk { seq, len, data, .. } = event {
                match assembler.chunk(*seq, *len, data).expect("chunk accepted") {
                    ChunkAction::Write(bytes) => sink.extend_from_slice(bytes),
                    other => panic!("unexpected action {other:?}"),
                }
            }
        }
        sink
    }

    /// 5 MiB fake file → chunks → reconstruct byte-identical.
    #[test]
    fn five_mib_file_roundtrips_byte_identical() {
        let payload = pattern(5 * 1024 * 1024);
        let events = file_frames(42, "backup-2026.bin", &payload);
        let chunks: Vec<ProtoEvent> = events
            .iter()
            .filter(|e| matches!(e, ProtoEvent::FileChunk { .. }))
            .cloned()
            .collect();
        // 5 MiB / 16 KiB = 320 chunks
        assert_eq!(chunks.len(), 320);
        let mut assembler =
            RxTransfer::offer(42, "backup-2026.bin".to_owned(), payload.len() as u64)
                .expect("offer accepted");
        let sink = stream(&mut assembler, &chunks);
        assert_eq!(sink.len(), payload.len());
        assert_eq!(sink, payload, "reconstruction must be byte-identical");
        let crc = events
            .iter()
            .find_map(|e| match e {
                ProtoEvent::FileDone { crc32, .. } => Some(*crc32),
                _ => None,
            })
            .expect("done event present");
        assert_eq!(assembler.done(crc), Ok(()), "verified delivery");
    }

    /// an odd tail (file size not a chunk multiple) round-trips too
    #[test]
    fn odd_sized_file_roundtrips_byte_identical() {
        let payload = pattern(5 * 1024 * 1024 + 123);
        let events = file_frames(7, "odd.bin", &payload);
        let chunks: Vec<ProtoEvent> = events
            .iter()
            .filter(|e| matches!(e, ProtoEvent::FileChunk { .. }))
            .cloned()
            .collect();
        assert_eq!(chunks.len(), 321); // 320 full + 1 tail
        let mut assembler =
            RxTransfer::offer(7, "odd.bin".to_owned(), payload.len() as u64).expect("offer");
        let sink = stream(&mut assembler, &chunks);
        assert_eq!(sink, payload);
        let crc = events
            .iter()
            .find_map(|e| match e {
                ProtoEvent::FileDone { crc32, .. } => Some(*crc32),
                _ => None,
            })
            .unwrap();
        assert_eq!(assembler.done(crc), Ok(()));
    }

    /// pause/resume: chunks dropped mid-stream leave the transfer
    /// PAUSED (state intact), the missing chunks are re-requested with
    /// the exact next expected sequence number, and after resume the
    /// file reconstructs byte-identically.
    #[test]
    fn gap_pauses_transfer_and_resume_re_requests_missing_chunks() {
        let payload = pattern(8 * FILE_CHUNK_DATA + 10);
        let events = file_frames(9, "resumable.bin", &payload);
        let chunks: Vec<ProtoEvent> = events
            .iter()
            .filter(|e| matches!(e, ProtoEvent::FileChunk { .. }))
            .cloned()
            .collect();
        let mut assembler =
            RxTransfer::offer(9, "resumable.bin".to_owned(), payload.len() as u64).expect("offer");

        // chunks 0..3 delivered, then the link blips: 4..8 lost
        let mut sink = Vec::new();
        for chunk in chunks.iter().take(3) {
            if let ProtoEvent::FileChunk { seq, len, data, .. } = chunk {
                match assembler.chunk(*seq, *len, data).expect("chunk") {
                    ChunkAction::Write(bytes) => sink.extend_from_slice(bytes),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        assert_eq!(assembler.received() as usize, 3 * FILE_CHUNK_DATA);

        // the stream jumps to chunk 6: a gap — the transfer must pause,
        // request the missing chunks, and LOSE NOTHING
        if let ProtoEvent::FileChunk { seq, len, data, .. } = &chunks[6] {
            match assembler.chunk(*seq, *len, data).expect("chunk") {
                ChunkAction::Resume(missing) => assert_eq!(missing, 3, "re-request from chunk 3"),
                other => panic!("expected Resume, got {other:?}"),
            }
        }
        assert!(assembler.awaiting_resume(), "transfer paused");
        // further out-of-order chunks while paused are ignored
        if let ProtoEvent::FileChunk { seq, len, data, .. } = &chunks[7] {
            assert_eq!(
                assembler.chunk(*seq, *len, data).expect("chunk"),
                ChunkAction::Wait,
                "already paused — no duplicate re-request"
            );
        }

        // the sender resumes from chunk 3 and re-streams everything
        for chunk in chunks.iter().skip(3) {
            if let ProtoEvent::FileChunk { seq, len, data, .. } = chunk {
                match assembler.chunk(*seq, *len, data).expect("chunk") {
                    ChunkAction::Write(bytes) => sink.extend_from_slice(bytes),
                    ChunkAction::Wait => panic!("must have caught up at chunk {seq}"),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        assert!(!assembler.awaiting_resume(), "caught up");
        assert_eq!(sink, payload, "byte-identical after resume");
        let crc = events
            .iter()
            .find_map(|e| match e {
                ProtoEvent::FileDone { crc32, .. } => Some(*crc32),
                _ => None,
            })
            .unwrap();
        assert_eq!(assembler.done(crc), Ok(()));
    }

    /// duplicate chunks (re-sent after a resume) are idempotently
    /// ignored without corrupting the transfer
    #[test]
    fn duplicate_chunks_are_ignored_idempotently() {
        let payload = pattern(FILE_CHUNK_DATA + 5);
        let events = file_frames(3, "dup.bin", &payload);
        let mut assembler =
            RxTransfer::offer(3, "dup.bin".to_owned(), payload.len() as u64).expect("offer");
        if let ProtoEvent::FileChunk { seq, len, data, .. } = &events[1] {
            assert!(matches!(
                assembler.chunk(*seq, *len, data).expect("chunk"),
                ChunkAction::Write(_)
            ));
            // the same chunk arrives again: ignored, byte count unchanged
            assert_eq!(
                assembler.chunk(*seq, *len, data).expect("chunk"),
                ChunkAction::Duplicate
            );
            assert_eq!(assembler.received() as usize, FILE_CHUNK_DATA);
        }
        // the rest of the stream still completes correctly
        let mut sink = Vec::new();
        for event in events.iter().skip(2) {
            if let ProtoEvent::FileChunk { seq, len, data, .. } = event {
                match assembler.chunk(*seq, *len, data).expect("chunk") {
                    ChunkAction::Write(bytes) => sink.extend_from_slice(bytes),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        assert_eq!(sink, &payload[FILE_CHUNK_DATA..]);
        let crc = events
            .iter()
            .find_map(|e| match e {
                ProtoEvent::FileDone { crc32, .. } => Some(*crc32),
                _ => None,
            })
            .unwrap();
        assert_eq!(assembler.done(crc), Ok(()));
    }

    /// CRC mismatch → clean discard (state cleared, subsequent frames
    /// rejected as NotActive); the link itself is orchestration's
    /// concern and is never touched here.
    #[test]
    fn crc_mismatch_discards_cleanly() {
        let payload = pattern(FILE_CHUNK_DATA);
        let events = file_frames(5, "corrupt.bin", &payload);
        let mut assembler =
            RxTransfer::offer(5, "corrupt.bin".to_owned(), payload.len() as u64).expect("offer");
        for event in events.iter().skip(1).take(1) {
            if let ProtoEvent::FileChunk { seq, len, data, .. } = event {
                assembler.chunk(*seq, *len, data).expect("chunk");
            }
        }
        let wrong_crc = crc32(&payload) ^ 1;
        match assembler.done(wrong_crc) {
            Err(TransferError::CrcMismatch { expected, got }) => {
                assert_eq!(expected, wrong_crc);
                assert_eq!(got, crc32(&payload));
            }
            other => panic!("expected CrcMismatch, got {other:?}"),
        }
        // state cleared: later frames are rejected, not mis-applied
        if let ProtoEvent::FileChunk { seq, len, data, .. } = &events[1] {
            assert!(matches!(
                assembler.chunk(*seq, *len, data),
                Err(TransferError::NotActive)
            ));
        }
        assert!(matches!(
            assembler.done(wrong_crc),
            Err(TransferError::NotActive)
        ));
    }

    /// an oversized offer is refused, never truncated
    #[test]
    fn oversized_offer_is_refused() {
        assert!(matches!(
            RxTransfer::offer(1, "big.bin".to_owned(), FILE_MAX_SIZE + 1),
            Err(TransferError::TooLarge(_))
        ));
        // exactly at the cap is allowed
        assert!(RxTransfer::offer(1, "big.bin".to_owned(), FILE_MAX_SIZE).is_ok());
    }

    /// an oversized file name is refused, never truncated
    #[test]
    fn oversized_name_is_refused() {
        let long_name = "a".repeat(FILE_NAME_MAX + 1);
        assert!(matches!(
            RxTransfer::offer(1, long_name, 100),
            Err(TransferError::NameTooLong(_))
        ));
        assert!(RxTransfer::offer(1, "a".repeat(FILE_NAME_MAX), 100).is_ok());
    }

    /// done before the announced size is complete is a hard error
    #[test]
    fn done_before_complete_is_incomplete() {
        let payload = pattern(2 * FILE_CHUNK_DATA);
        let events = file_frames(8, "short.bin", &payload);
        let mut assembler =
            RxTransfer::offer(8, "short.bin".to_owned(), payload.len() as u64).expect("offer");
        // only the first chunk arrives
        if let ProtoEvent::FileChunk { seq, len, data, .. } = &events[1] {
            assembler.chunk(*seq, *len, data).expect("chunk");
        }
        match assembler.done(crc32(&payload)) {
            Err(TransferError::Incomplete { received, expected }) => {
                assert_eq!(received, FILE_CHUNK_DATA as u64);
                assert_eq!(expected, payload.len() as u64);
            }
            other => panic!("expected Incomplete, got {other:?}"),
        }
    }

    /// a zero-byte file transfers with no chunks at all
    #[test]
    fn empty_file_transfers() {
        let mut assembler = RxTransfer::offer(2, "empty.txt".to_owned(), 0).expect("offer");
        assert_eq!(assembler.done(crc32(&[])), Ok(()));
    }

    /// a chunk pushing the received byte count past the announced size
    /// is refused (validate-before-read)
    #[test]
    fn chunk_overflow_is_rejected() {
        // offer 2 bytes, then a chunk declaring 4 valid bytes: refused
        let mut assembler = RxTransfer::offer(6, "tiny.bin".to_owned(), 2).expect("offer");
        let data = [0u8; FILE_CHUNK_DATA];
        assert!(matches!(
            assembler.chunk(0, 4, &data),
            Err(TransferError::Overflow)
        ));
    }

    // -- delivery helpers --------------------------------------------------

    /// the download target for a beamed file lives in
    /// `~/Downloads/crossover/`
    #[test]
    fn download_dir_is_downloads_crossover() {
        let dir = download_dir();
        assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("crossover"));
        assert!(dir.parent().and_then(|p| p.file_name()).is_some());
    }

    /// the final target never collides with an existing file: the
    /// rename that delivers the file must not overwrite anything
    #[test]
    fn unique_target_avoids_collisions() {
        let base = std::env::temp_dir().join(format!("crossover-test-{}", std::process::id()));
        std::fs::create_dir_all(&base).expect("temp dir");
        let first = unique_target(&base, "notes.txt");
        std::fs::write(&first, b"x").expect("create collision");
        let second = unique_target(&base, "notes.txt");
        assert_ne!(first, second, "second delivery must not overwrite");
        assert!(second.to_string_lossy().contains("(2)"));
        std::fs::remove_dir_all(&base).ok();
    }

    /// the temporary file lives in the same directory as the target
    /// (same volume — the atomic rename requirement)
    #[test]
    fn temp_file_shares_target_directory() {
        let dir = PathBuf::from("/tmp/crossover-test");
        let temp = temp_target(&dir, "notes.txt", 0x1234);
        assert_eq!(temp.parent(), Some(dir.as_path()));
        assert!(temp.to_string_lossy().contains(".part"));
        assert!(temp.to_string_lossy().contains("1234"));
    }

    // -- name sanitization (CRITICAL fix: path traversal) ------------------

    /// Peer-supplied names that try to escape the download directory —
    /// or target devices instead of files — are all refused.
    #[test]
    fn traversal_and_device_names_are_rejected() {
        let rejected = [
            // empty
            "",
            "   ",
            // parent traversal, both separators
            "..",
            ".",
            "..\\..\\evil.exe",
            "../../evil.exe",
            "foo/../../bar",
            "foo\\bar.exe",
            // absolute paths, both flavors
            "C:\\evil.exe",
            "/tmp/x",
            // drive-prefix without separator (replaces the join base on
            // Windows) and NTFS alternate data stream
            "C:evil.exe",
            "ads:hidden.txt",
            // Windows reserved device names, bare and with extension,
            // any case
            "CON",
            "CON.txt",
            "com1.log",
            "Nul",
            "aux",
            "lpt9.prn",
            // remaining Windows-illegal characters and control chars
            "a<b",
            "a|b",
            "a?b",
            "a*b",
            "a\"b",
            "bad:name",
            "\u{0001}x",
            // Windows strips trailing dots/spaces (could resurrect a
            // reserved name)
            "notes.txt.",
            "notes.txt ",
        ];
        for name in rejected {
            assert!(
                matches!(
                    RxTransfer::offer(1, name.to_owned(), 100),
                    Err(TransferError::BadName(_))
                ),
                "{name:?} must be rejected"
            );
        }
        // nothing was accepted anywhere
        assert!(
            sanitize_name("../evil.exe").is_err()
                && sanitize_name("CON").is_err()
                && sanitize_name("").is_err()
        );
    }

    /// clean names pass through the sanitizer UNCHANGED (the transfer
    /// is refused on unsafe names, never silently renamed)
    #[test]
    fn clean_names_pass_unchanged() {
        for name in [
            "notes.txt",
            "résumé final v2.pdf",
            "data_2026.tar.gz",
            "archive..dots..inside", // interior dots are fine
            "com10.txt",             // not a reserved device name
        ] {
            assert_eq!(
                sanitize_name(name).expect("clean name accepted"),
                name,
                "{name} must pass unchanged"
            );
            assert!(RxTransfer::offer(1, name.to_owned(), 100).is_ok());
        }
    }

    /// Defense in depth: the containment check fails closed on any
    /// non-normal component beyond the download directory, and passes
    /// for a plain in-directory path.
    #[test]
    fn ensure_within_fails_closed_on_escape() {
        let dir = std::env::temp_dir().join(format!("crossover-ctest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // in-directory path: accepted
        assert!(ensure_within(&dir, &dir.join("a.txt")).is_ok());
        // traversal beyond the directory: refused lexically
        let escape = dir.join("..").join("evil.exe");
        assert!(matches!(
            ensure_within(&dir, &escape),
            Err(TransferError::EscapesDownloadDir(_))
        ));
        // outside the directory entirely: refused by the strip-prefix
        // component check
        let outside = std::env::temp_dir().join("evil.exe");
        assert!(ensure_within(&dir, &outside).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// TOCTOU fix: the final target is re-resolved immediately before
    /// the rename, so two concurrent same-name transfers BOTH deliver
    /// — the second is suffixed and the first delivery's bytes are
    /// intact (modeled sequentially).
    #[test]
    fn second_same_name_delivery_is_suffixed_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("crossover-ttoct-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // transfer 1 resolves its target and delivers
        let first = unique_target(&dir, "notes.txt");
        std::fs::write(&first, b"first bytes").expect("deliver transfer 1");
        // transfer 2 (same name, accepted while 1 was in flight)
        // re-resolves at ITS rename time
        let second = unique_target(&dir, "notes.txt");
        assert_ne!(first, second, "must not target the delivered file");
        assert!(second.to_string_lossy().contains("(2)"));
        std::fs::write(&second, b"second bytes").expect("deliver transfer 2");
        // the first delivery is intact
        assert_eq!(
            std::fs::read(&first).expect("read first"),
            b"first bytes",
            "first delivery must not be overwritten"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
