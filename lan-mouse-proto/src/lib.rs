use input_event::{Event as InputEvent, KeyboardEvent, PointerEvent};
use num_enum::{IntoPrimitive, TryFromPrimitive, TryFromPrimitiveError};
use paste::paste;
use std::{
    fmt::{Debug, Display, Formatter},
    mem::size_of,
};
use thiserror::Error;

/// size of a single clipboard chunk's data payload in bytes. Together
/// with the chunk header (1 byte event type + 2 bytes seq + 2 bytes
/// declared data length = 5 bytes) this stays well within the 4096
/// byte transport frame size.
pub const CLIPBOARD_CHUNK_DATA: usize = 2048;

/// maximum size of a clipboard payload in bytes (v1 scope). Larger
/// payloads are refused with a log line instead of being truncated: a
/// truncated clipboard that pastes garbage is worse than none.
pub const CLIPBOARD_MAX_SIZE: usize = 1024 * 1024;

/// size of a single file-transfer chunk's data payload in bytes, in
/// the same family as [`CLIPBOARD_CHUNK_DATA`] (same fixed-capacity,
/// zero-padded chunk scheme, larger capacity): 16 KiB per chunk keeps
/// a 20 MB/s transfer at ~1220 frames/s — few enough frames that
/// input events always interleave between them on the wire.
pub const FILE_CHUNK_DATA: usize = 16 * 1024;

/// maximum length of a file name announced in a [`ProtoEvent::FileOffer`]
/// in bytes (UTF-8).
pub const FILE_NAME_MAX: usize = 255;

/// maximum size of a single beamed file in bytes (v1 scope): 2 GiB.
/// Offers above the cap are refused, never truncated.
pub const FILE_MAX_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// capability bitmask carried in the [`ProtoEvent::Hello`] event.
/// Bit 0 = clipboard text sync, bit 1 = file transfer, bit 2 = remote
/// lock. A peer that does not advertise a bit never receives the
/// corresponding events; legacy peers that send a Hello without a
/// capability byte advertise nothing (bitmask 0).
pub const CAP_CLIPBOARD: u8 = 1 << 0;
/// capability bitmask bit for file transfer ([`ProtoEvent::FileOffer`]
/// and friends). A peer without this bit never receives file events.
pub const CAP_FILE_TRANSFER: u8 = 1 << 1;
/// capability bitmask bit for remote lock ([`ProtoEvent::LockPeer`]).
/// A peer without this bit must never be sent a lock request: it
/// would silently skip the unknown event (forward-compat) and never
/// lock, which the UI surfaces as "peer too old for remote lock".
pub const CAP_REMOTE_LOCK: u8 = 1 << 2;

/// wire frame size of a clipboard chunk:
/// type: u8, seq: u16, len: u16, data: [u8; CLIPBOARD_CHUNK_DATA].
const CLIPBOARD_CHUNK_FRAME: usize = size_of::<u8>() + 2 * size_of::<u16>() + CLIPBOARD_CHUNK_DATA;

/// wire frame size of a file chunk:
/// type: u8, id: u32, seq: u32, len: u16, data: [u8; FILE_CHUNK_DATA].
const FILE_CHUNK_FRAME: usize =
    size_of::<u8>() + 2 * size_of::<u32>() + size_of::<u16>() + FILE_CHUNK_DATA;

/// defines the maximum size an encoded event can take up.
/// The current maximum is a file chunk (see [`FILE_CHUNK_FRAME`]).
/// (Before clipboard sync the maximum was the pointer motion event:
/// type: u8, time: u32, dx: f64, dy: f64 = 21 bytes.)
pub const MAX_EVENT_SIZE: usize = if FILE_CHUNK_FRAME > CLIPBOARD_CHUNK_FRAME {
    FILE_CHUNK_FRAME
} else {
    CLIPBOARD_CHUNK_FRAME
};

/// error type for protocol violations
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// event type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidEventId(#[from] TryFromPrimitiveError<EventType>),
    /// position type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidPosition(#[from] TryFromPrimitiveError<Position>),
    /// the event payload is shorter than its declared structure
    #[error("truncated event payload")]
    TruncatedEvent,
}

/// Position of a client
#[derive(Clone, Copy, Debug, TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Display for Position {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

/// main lan-mouse protocol event type
//
// `large_enum_variant` is expected: the clipboard chunk variant carries
// its fixed inline payload so the event stays `Copy` and encodes to a
// single self-contained frame; boxing it would change move semantics
// across every event channel for no wire benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug)]
pub enum ProtoEvent {
    /// notify a client that the cursor entered its region at the given position
    /// [`ProtoEvent::Ack`] with the same serial is used for synchronization between devices
    Enter(Position),
    /// notify a client that the cursor left its region
    /// [`ProtoEvent::Ack`] with the same serial is used for synchronization between devices
    Leave(u32),
    /// acknowledge of an [`ProtoEvent::Enter`] or [`ProtoEvent::Leave`] event
    Ack(u32),
    /// Input event
    Input(InputEvent),
    /// Ping event for tracking unresponsive clients.
    /// A client has to respond with [`ProtoEvent::Pong`].
    Ping,
    /// Response to [`ProtoEvent::Ping`], true if emulation is enabled / available
    Pong(bool),
    /// Clipboard text sync v1. The sender first grabs by announcing
    /// the total payload length in bytes, then streams fixed-capacity
    /// chunks (`seq` starts at 0; each chunk declares how many of its
    /// [`CLIPBOARD_CHUNK_DATA`] data bytes are real, the remainder is
    /// zero padding — chunk boundaries fall on UTF-8 code point
    /// boundaries), and finally announces the CRC-32 (IEEE) of the
    /// complete payload. A receiver that sees a gap mid-stream
    /// discards the partial payload cleanly and keeps the link up.
    /// These event types are appended after all pre-existing ones so
    /// old peers skip them per the forward-compat handling in the
    /// receive loops.
    ClipboardGrab {
        /// total payload length in bytes
        len: u32,
    },
    ClipboardChunk {
        /// sequence number of the chunk, starting at 0
        seq: u16,
        /// number of valid bytes in `data` (≤ [`CLIPBOARD_CHUNK_DATA`])
        len: u16,
        /// chunk payload, zero-padded past `len`
        data: [u8; CLIPBOARD_CHUNK_DATA],
    },
    ClipboardDone {
        /// CRC-32 (IEEE) of the complete payload
        crc32: u32,
    },
    /// Build identification for the sending peer. Sent by the
    /// connect side once after the connection authenticates, and
    /// echoed back by the listen side in reply, so each end can
    /// display the peer's build hash and warn (soft) on mismatch.
    /// `commit` is the 8-byte ASCII short commit hash from
    /// `shadow_rs`'s `SHORT_COMMIT`. `capabilities` is a bitmask of
    /// features this peer supports ([`CAP_CLIPBOARD`] = bit 0).
    /// Compatibility: a newer peer appends the capability byte AFTER
    /// the commit, which legacy peers decode fine (they stop reading
    /// after 8 bytes); a legacy 9-byte Hello decodes on a newer peer
    /// with `capabilities == 0`.
    /// Old peers that don't recognize the event type silently skip it
    /// per the forward-compat handling in the receive loop.
    Hello { commit: [u8; 8], capabilities: u8 },
    /// File transfer v1 ("beam a file"). The sender announces the
    /// file (name, byte size, transfer id), streams fixed-capacity
    /// chunks (`seq` starts at 0; each chunk declares how many of its
    /// [`FILE_CHUNK_DATA`] data bytes are real, the remainder is zero
    /// padding), and finally announces the CRC-32 (IEEE) of the
    /// complete file. The receiver auto-accepts into
    /// `~/Downloads/crossover/`, writes to a temporary file and renames
    /// atomically on success — a partially written final file can
    /// never exist. A receiver that sees a gap mid-stream PAUSES the
    /// transfer (never discards it) and re-requests the missing chunks
    /// with [`ProtoEvent::FileResume`]. These event types are appended
    /// after all pre-existing ones so old peers skip them per the
    /// forward-compat handling in the receive loops.
    FileOffer {
        /// unique id of this transfer (globally unique per sending daemon)
        id: u32,
        /// file size in bytes (≤ [`FILE_MAX_SIZE`])
        size: u64,
        /// number of valid bytes in `name` (≤ [`FILE_NAME_MAX`])
        name_len: u16,
        /// file name, zero-padded past `name_len`
        name: [u8; FILE_NAME_MAX],
    },
    FileChunk {
        /// id of the transfer this chunk belongs to
        id: u32,
        /// sequence number of the chunk, starting at 0
        seq: u32,
        /// number of valid bytes in `data` (≤ [`FILE_CHUNK_DATA`])
        len: u16,
        /// chunk payload, zero-padded past `len`
        data: [u8; FILE_CHUNK_DATA],
    },
    FileDone {
        /// id of the transfer
        id: u32,
        /// CRC-32 (IEEE) of the complete file
        crc32: u32,
    },
    /// Resume request from the receiver: "continue this transfer from
    /// chunk `next_seq`". Sent after a link blip (the receiver PAUSES,
    /// never discards) or on a detected gap. The sender seeks back to
    /// `next_seq * FILE_CHUNK_DATA` and re-streams from there; chunks
    /// the receiver already has are ignored idempotently.
    FileResume {
        /// id of the transfer
        id: u32,
        /// the next sequence number the receiver expects
        next_seq: u32,
    },
    /// Remote lock request: "lock your local session". Sent either by
    /// the UI button (routed by the daemon over the live link) or by
    /// the controller's Ctrl+Shift+L chord while capture is active.
    /// The receiver runs its per-OS lock command asynchronously and
    /// releases its local capture state cleanly (the user is walking
    /// away). Appended after all pre-existing event types so old
    /// peers skip the unknown frame per the forward-compat handling
    /// in the receive loops; peers advertise support via
    /// [`CAP_REMOTE_LOCK`].
    LockPeer,
    /// Screen shape sync (upstream ledger item 6, the IL #1952/#94/#206
    /// DPI/coordinate-mismatch class): the physical-pixel shape of the
    /// sender's display topology, re-announced when the topology
    /// changes (WM_DISPLAYCHANGE / WM_DPICHANGED on Windows) while a
    /// session is active. v1 consumes it as a support diagnostic
    /// (relative-delta motion needs no geometry); the wire hook exists
    /// so geometry-aware features can build on it without another
    /// format change. Appended after the remote-lock event per the
    /// forward-compat mechanism; legacy peers skip the unknown frame.
    ScreenSize {
        /// virtual-screen width in physical pixels
        width: u32,
        /// virtual-screen height in physical pixels
        height: u32,
    },
}

impl Display for ProtoEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoEvent::Enter(s) => write!(f, "Enter({s})"),
            ProtoEvent::Leave(s) => write!(f, "Leave({s})"),
            ProtoEvent::Ack(s) => write!(f, "Ack({s})"),
            ProtoEvent::Input(e) => write!(f, "{e}"),
            ProtoEvent::Ping => write!(f, "ping"),
            ProtoEvent::Pong(alive) => {
                write!(
                    f,
                    "pong: {}",
                    if *alive { "alive" } else { "not available" }
                )
            }
            ProtoEvent::Hello {
                commit,
                capabilities,
            } => {
                let s = std::str::from_utf8(commit).unwrap_or("????????");
                write!(f, "Hello({s}, caps={capabilities:#04x})")
            }
            ProtoEvent::ClipboardGrab { len } => write!(f, "ClipboardGrab({len})"),
            ProtoEvent::ClipboardChunk { seq, len, .. } => {
                write!(f, "ClipboardChunk(seq={seq}, len={len})")
            }
            ProtoEvent::ClipboardDone { crc32 } => {
                write!(f, "ClipboardDone(crc={crc32:#010x})")
            }
            ProtoEvent::FileOffer { id, size, .. } => {
                write!(f, "FileOffer(id={id}, size={size})")
            }
            ProtoEvent::FileChunk { id, seq, len, .. } => {
                write!(f, "FileChunk(id={id}, seq={seq}, len={len})")
            }
            ProtoEvent::FileDone { id, crc32 } => {
                write!(f, "FileDone(id={id}, crc={crc32:#010x})")
            }
            ProtoEvent::FileResume { id, next_seq } => {
                write!(f, "FileResume(id={id}, next_seq={next_seq})")
            }
            ProtoEvent::LockPeer => write!(f, "LockPeer"),
            ProtoEvent::ScreenSize { width, height } => {
                write!(f, "ScreenSize({width}x{height})")
            }
        }
    }
}

#[derive(TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum EventType {
    PointerMotion,
    PointerButton,
    PointerAxis,
    PointerAxisValue120,
    KeyboardKey,
    KeyboardModifiers,
    Ping,
    Pong,
    Enter,
    Leave,
    Ack,
    Hello,
    // NOTE: clipboard event types are APPENDED after all pre-existing
    // ones. Old peers fail to decode the unknown discriminant and skip
    // the frame, which is the forward-compat mechanism.
    ClipboardGrab,
    ClipboardChunk,
    ClipboardDone,
    // NOTE: file transfer event types are likewise APPENDED after the
    // clipboard ones, per the same forward-compat mechanism.
    FileOffer,
    FileChunk,
    FileDone,
    FileResume,
    // NOTE: the remote-lock event type is likewise APPENDED (after the
    // file ones) per the same forward-compat mechanism.
    LockPeer,
    // NOTE: the screen-shape sync event type is likewise APPENDED
    // (after the remote-lock one) per the same forward-compat mechanism.
    ScreenSize,
}

impl ProtoEvent {
    fn event_type(&self) -> EventType {
        match self {
            ProtoEvent::Input(e) => match e {
                InputEvent::Pointer(p) => match p {
                    PointerEvent::Motion { .. } => EventType::PointerMotion,
                    PointerEvent::Button { .. } => EventType::PointerButton,
                    PointerEvent::Axis { .. } => EventType::PointerAxis,
                    PointerEvent::AxisDiscrete120 { .. } => EventType::PointerAxisValue120,
                },
                InputEvent::Keyboard(k) => match k {
                    KeyboardEvent::Key { .. } => EventType::KeyboardKey,
                    KeyboardEvent::Modifiers { .. } => EventType::KeyboardModifiers,
                },
            },
            ProtoEvent::Ping => EventType::Ping,
            ProtoEvent::Pong(_) => EventType::Pong,
            ProtoEvent::Enter(_) => EventType::Enter,
            ProtoEvent::Leave(_) => EventType::Leave,
            ProtoEvent::Ack(_) => EventType::Ack,
            ProtoEvent::Hello { .. } => EventType::Hello,
            ProtoEvent::ClipboardGrab { .. } => EventType::ClipboardGrab,
            ProtoEvent::ClipboardChunk { .. } => EventType::ClipboardChunk,
            ProtoEvent::ClipboardDone { .. } => EventType::ClipboardDone,
            ProtoEvent::FileOffer { .. } => EventType::FileOffer,
            ProtoEvent::FileChunk { .. } => EventType::FileChunk,
            ProtoEvent::FileDone { .. } => EventType::FileDone,
            ProtoEvent::FileResume { .. } => EventType::FileResume,
            ProtoEvent::LockPeer => EventType::LockPeer,
            ProtoEvent::ScreenSize { .. } => EventType::ScreenSize,
        }
    }
}

impl TryFrom<&[u8]> for ProtoEvent {
    type Error = ProtocolError;

    /// Decode from the **actual frame payload**. Callers must slice
    /// the receive buffer to the received payload length first: bytes
    /// beyond it are stale leftovers from previous frames and must
    /// never influence decoding (e.g. a legacy Hello's absent
    /// capability byte).
    fn try_from(buf: &[u8]) -> Result<Self, Self::Error> {
        let mut buf = buf;
        let event_type = decode_u8(&mut buf)?;
        match EventType::try_from(event_type)? {
            EventType::PointerMotion => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Motion {
                    time: decode_u32(&mut buf)?,
                    dx: decode_f64(&mut buf)?,
                    dy: decode_f64(&mut buf)?,
                })))
            }
            EventType::PointerButton => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Button {
                    time: decode_u32(&mut buf)?,
                    button: decode_u32(&mut buf)?,
                    state: decode_u32(&mut buf)?,
                })))
            }
            EventType::PointerAxis => Ok(Self::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: decode_u32(&mut buf)?,
                axis: decode_u8(&mut buf)?,
                value: decode_f64(&mut buf)?,
            }))),
            EventType::PointerAxisValue120 => Ok(Self::Input(InputEvent::Pointer(
                PointerEvent::AxisDiscrete120 {
                    axis: decode_u8(&mut buf)?,
                    value: decode_i32(&mut buf)?,
                },
            ))),
            EventType::KeyboardKey => Ok(Self::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: decode_u32(&mut buf)?,
                key: decode_u32(&mut buf)?,
                state: decode_u8(&mut buf)?,
            }))),
            EventType::KeyboardModifiers => Ok(Self::Input(InputEvent::Keyboard(
                KeyboardEvent::Modifiers {
                    depressed: decode_u32(&mut buf)?,
                    latched: decode_u32(&mut buf)?,
                    locked: decode_u32(&mut buf)?,
                    group: decode_u32(&mut buf)?,
                },
            ))),
            EventType::Ping => Ok(Self::Ping),
            EventType::Pong => Ok(Self::Pong(decode_u8(&mut buf)? != 0)),
            EventType::Enter => Ok(Self::Enter(decode_u8(&mut buf)?.try_into()?)),
            EventType::Leave => Ok(Self::Leave(decode_u32(&mut buf)?)),
            EventType::Ack => Ok(Self::Ack(decode_u32(&mut buf)?)),
            EventType::Hello => {
                let mut commit = [0u8; 8];
                for b in commit.iter_mut() {
                    *b = decode_u8(&mut buf)?;
                }
                // The capability byte only exists on newer peers. A
                // legacy 9-byte Hello has nothing left here; decode it
                // without error as a peer without capabilities. Note
                // `decode_u8` must NOT be used (it panics on an empty
                // remainder).
                let capabilities = buf.first().copied().unwrap_or(0);
                Ok(Self::Hello {
                    commit,
                    capabilities,
                })
            }
            EventType::ClipboardGrab => Ok(Self::ClipboardGrab {
                len: decode_u32(&mut buf)?,
            }),
            EventType::ClipboardChunk => {
                let seq = decode_u16(&mut buf)?;
                let len = decode_u16(&mut buf)?;
                // Validate the declared length against the buffer
                // BEFORE reading the payload. The frame payload for a
                // chunk is always the fixed header + full data array,
                // so `MAX_EVENT_SIZE - CLIPBOARD_CHUNK_DATA - 5` bytes
                // are always available; the check defends the decoder
                // against short/corrupt input instead of reading past
                // the actual frame payload.
                if buf.len() < CLIPBOARD_CHUNK_DATA {
                    return Err(ProtocolError::TruncatedEvent);
                }
                let mut data = [0u8; CLIPBOARD_CHUNK_DATA];
                data.copy_from_slice(&buf[..CLIPBOARD_CHUNK_DATA]);
                Ok(Self::ClipboardChunk { seq, len, data })
            }
            EventType::ClipboardDone => Ok(Self::ClipboardDone {
                crc32: decode_u32(&mut buf)?,
            }),
            EventType::FileOffer => {
                let id = decode_u32(&mut buf)?;
                let size = decode_u64(&mut buf)?;
                let name_len = decode_u16(&mut buf)?;
                // validate-before-read: the declared name length must
                // fit the fixed array, and the frame payload always
                // carries the full array
                if name_len as usize > FILE_NAME_MAX || buf.len() < FILE_NAME_MAX {
                    return Err(ProtocolError::TruncatedEvent);
                }
                let mut name = [0u8; FILE_NAME_MAX];
                name.copy_from_slice(&buf[..FILE_NAME_MAX]);
                Ok(Self::FileOffer {
                    id,
                    size,
                    name_len,
                    name,
                })
            }
            EventType::FileChunk => {
                let id = decode_u32(&mut buf)?;
                let seq = decode_u32(&mut buf)?;
                let len = decode_u16(&mut buf)?;
                // validate-before-read, mirroring the clipboard chunk:
                // the frame payload for a chunk always carries the
                // fixed header + full data array; the check defends
                // the decoder against short/corrupt input instead of
                // reading past the actual frame payload
                if buf.len() < FILE_CHUNK_DATA {
                    return Err(ProtocolError::TruncatedEvent);
                }
                let mut data = [0u8; FILE_CHUNK_DATA];
                data.copy_from_slice(&buf[..FILE_CHUNK_DATA]);
                Ok(Self::FileChunk { id, seq, len, data })
            }
            EventType::FileDone => Ok(Self::FileDone {
                id: decode_u32(&mut buf)?,
                crc32: decode_u32(&mut buf)?,
            }),
            EventType::FileResume => Ok(Self::FileResume {
                id: decode_u32(&mut buf)?,
                next_seq: decode_u32(&mut buf)?,
            }),
            EventType::LockPeer => Ok(Self::LockPeer),
            EventType::ScreenSize => Ok(Self::ScreenSize {
                width: decode_u32(&mut buf)?,
                height: decode_u32(&mut buf)?,
            }),
        }
    }
}

impl TryFrom<[u8; MAX_EVENT_SIZE]> for ProtoEvent {
    type Error = ProtocolError;

    fn try_from(buf: [u8; MAX_EVENT_SIZE]) -> Result<Self, Self::Error> {
        Self::try_from(&buf[..])
    }
}

impl From<ProtoEvent> for ([u8; MAX_EVENT_SIZE], usize) {
    fn from(event: ProtoEvent) -> Self {
        let mut buf = [0u8; MAX_EVENT_SIZE];
        let mut len = 0usize;
        {
            let mut buf = &mut buf[..];
            let buf = &mut buf;
            let len = &mut len;
            encode_u8(buf, len, event.event_type() as u8);
            match event {
                ProtoEvent::Input(event) => match event {
                    InputEvent::Pointer(p) => match p {
                        PointerEvent::Motion { time, dx, dy } => {
                            encode_u32(buf, len, time);
                            encode_f64(buf, len, dx);
                            encode_f64(buf, len, dy);
                        }
                        PointerEvent::Button {
                            time,
                            button,
                            state,
                        } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, button);
                            encode_u32(buf, len, state);
                        }
                        PointerEvent::Axis { time, axis, value } => {
                            encode_u32(buf, len, time);
                            encode_u8(buf, len, axis);
                            encode_f64(buf, len, value);
                        }
                        PointerEvent::AxisDiscrete120 { axis, value } => {
                            encode_u8(buf, len, axis);
                            encode_i32(buf, len, value);
                        }
                    },
                    InputEvent::Keyboard(k) => match k {
                        KeyboardEvent::Key { time, key, state } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, key);
                            encode_u8(buf, len, state);
                        }
                        KeyboardEvent::Modifiers {
                            depressed,
                            latched,
                            locked,
                            group,
                        } => {
                            encode_u32(buf, len, depressed);
                            encode_u32(buf, len, latched);
                            encode_u32(buf, len, locked);
                            encode_u32(buf, len, group);
                        }
                    },
                },
                ProtoEvent::Ping => {}
                ProtoEvent::Pong(alive) => encode_u8(buf, len, alive as u8),
                ProtoEvent::Enter(pos) => encode_u8(buf, len, pos as u8),
                ProtoEvent::Leave(serial) => encode_u32(buf, len, serial),
                ProtoEvent::Ack(serial) => encode_u32(buf, len, serial),
                ProtoEvent::Hello {
                    commit,
                    capabilities,
                } => {
                    for b in commit.iter() {
                        encode_u8(buf, len, *b);
                    }
                    encode_u8(buf, len, capabilities);
                }
                ProtoEvent::ClipboardGrab { len: total } => encode_u32(buf, len, total),
                ProtoEvent::ClipboardChunk {
                    seq,
                    len: chunk_len,
                    data,
                } => {
                    encode_u16(buf, len, seq);
                    encode_u16(buf, len, chunk_len);
                    for b in data.iter() {
                        encode_u8(buf, len, *b);
                    }
                }
                ProtoEvent::ClipboardDone { crc32 } => encode_u32(buf, len, crc32),
                ProtoEvent::FileOffer {
                    id,
                    size,
                    name_len,
                    name,
                } => {
                    encode_u32(buf, len, id);
                    encode_u64(buf, len, size);
                    encode_u16(buf, len, name_len);
                    for b in name.iter() {
                        encode_u8(buf, len, *b);
                    }
                }
                ProtoEvent::FileChunk {
                    id,
                    seq,
                    len: chunk_len,
                    data,
                } => {
                    encode_u32(buf, len, id);
                    encode_u32(buf, len, seq);
                    encode_u16(buf, len, chunk_len);
                    for b in data.iter() {
                        encode_u8(buf, len, *b);
                    }
                }
                ProtoEvent::FileDone { id, crc32 } => {
                    encode_u32(buf, len, id);
                    encode_u32(buf, len, crc32);
                }
                ProtoEvent::FileResume { id, next_seq } => {
                    encode_u32(buf, len, id);
                    encode_u32(buf, len, next_seq);
                }
                ProtoEvent::LockPeer => {}
                ProtoEvent::ScreenSize { width, height } => {
                    encode_u32(buf, len, width);
                    encode_u32(buf, len, height);
                }
            }
        }
        (buf, len)
    }
}

macro_rules! decode_impl {
    ($t:ty) => {
        paste! {
            fn [<decode_ $t>](data: &mut &[u8]) -> Result<$t, ProtocolError> {
                // the frame length on the wire is attacker-controlled:
                // a short payload must error, never panic
                if data.len() < size_of::<$t>() {
                    return Err(ProtocolError::TruncatedEvent);
                }
                let (int_bytes, rest) = data.split_at(size_of::<$t>());
                *data = rest;
                Ok($t::from_be_bytes(int_bytes.try_into().unwrap()))
            }
        }
    };
}

decode_impl!(u8);
decode_impl!(u16);
decode_impl!(u32);
decode_impl!(u64);
decode_impl!(i32);
decode_impl!(f64);

macro_rules! encode_impl {
    ($t:ty) => {
        paste! {
            fn [<encode_ $t>](buf: &mut &mut [u8], amt: &mut usize, n: $t) {
                let src = n.to_be_bytes();
                let data = std::mem::take(buf);
                let (int_bytes, rest) = data.split_at_mut(size_of::<$t>());
                int_bytes.copy_from_slice(&src);
                *amt += size_of::<$t>();
                *buf = rest
            }
        }
    };
}

encode_impl!(u8);
encode_impl!(u16);
encode_impl!(u32);
encode_impl!(u64);
encode_impl!(i32);
encode_impl!(f64);

// ---------------------------------------------------------------------------
// clipboard + file transfer codec
// ---------------------------------------------------------------------------

/// CRC-32 (IEEE 802.3, reflected, polynomial `0xEDB88320`) lookup table.
/// Table-driven so a 2 GiB file transfer can verify incrementally
/// without burning a whole core (the Task 10 bit-by-bit loop ran at
/// ~8 iterations per byte; the table needs one lookup per byte).
static CRC32_TABLE: [u32; 256] = make_crc32_table();

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            // same polynomial as the original bit-by-bit loop below
            let lsb = crc & 1;
            crc = (crc >> 1) ^ (0xedb8_8320 * lsb);
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Incremental CRC-32 (IEEE) state. `new()` seeds the register exactly
/// like the original one-shot [`crc32`]; feed chunks with [`Crc32::update`]
/// in any number of calls — the chained result equals the one-shot CRC
/// over the concatenation (pinned by a test against the bit-by-bit
/// reference).
#[derive(Debug, Clone)]
pub struct Crc32 {
    /// un-finalized register (`!state` is the CRC value)
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    pub fn new() -> Self {
        Self { state: 0xffff_ffff }
    }

    /// Fold the next byte slice into the running CRC.
    pub fn update(&mut self, data: &[u8]) {
        let mut state = self.state;
        for &byte in data {
            state = (state >> 8) ^ CRC32_TABLE[((state ^ u32::from(byte)) & 0xff) as usize];
        }
        self.state = state;
    }

    /// The CRC-32 (IEEE) of all bytes folded so far.
    pub fn value(&self) -> u32 {
        !self.state
    }
}

/// CRC-32 (IEEE 802.3, reflected, polynomial `0xEDB88320`) over `data`.
/// Used to verify a reassembled clipboard payload end-to-end.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(data);
    crc.value()
}

/// UTF-8 code point boundary test for raw bytes: `index` is a boundary
/// when it lies at the end of the slice or the byte at `index` is not a
/// UTF-8 continuation byte.
fn is_code_point_boundary(bytes: &[u8], index: usize) -> bool {
    index >= bytes.len() || (bytes[index] & 0xC0) != 0x80
}

/// Errors surfaced while reassembling a clipboard transfer.
#[derive(Debug, Error)]
pub enum ClipboardError {
    /// the announced payload exceeds [`CLIPBOARD_MAX_SIZE`]; the
    /// transfer is refused, never truncated
    #[error("clipboard payload of {0} bytes exceeds the cap of {CLIPBOARD_MAX_SIZE} bytes")]
    TooLarge(u32),
    /// a chunk arrived with no transfer in progress
    #[error("clipboard chunk without a transfer in progress")]
    NotActive,
    /// the chunk declares more valid bytes than the chunk can carry
    #[error(
        "clipboard chunk declares {0} valid bytes, exceeding the chunk capacity of {CLIPBOARD_CHUNK_DATA} bytes"
    )]
    ChunkTooLarge(u16),
    /// a chunk arrived out of order; the transfer cannot be completed
    #[error("clipboard chunk gap: expected seq {expected}, got {got}")]
    Gap { expected: u16, got: u16 },
    /// the chunk would push the received byte count past the
    /// announced payload length
    #[error("clipboard chunk would exceed the announced payload length")]
    Overflow,
    /// the transfer finished before the announced payload was complete
    #[error("clipboard transfer incomplete: {received} of {expected} bytes")]
    Incomplete { received: usize, expected: u32 },
    /// the reassembled payload does not match the announced CRC
    #[error("clipboard CRC mismatch (expected {expected:#010x}, got {got:#010x})")]
    CrcMismatch { expected: u32, got: u32 },
}

/// Stateful reassembler for the chunked clipboard transfer protocol
/// ([`ProtoEvent::ClipboardGrab`] → [`ProtoEvent::ClipboardChunk`]… →
/// [`ProtoEvent::ClipboardDone`]).
///
/// Every error clears the state, so a gap or CRC failure mid-stream
/// discards the partial payload cleanly while the link itself stays
/// up; the next [`ClipboardAssembler::grab`] starts a fresh transfer.
#[derive(Debug, Default)]
pub struct ClipboardAssembler {
    /// announced total payload length
    expected_len: u32,
    /// sequence number the next chunk must carry
    next_seq: u16,
    /// bytes accumulated so far
    buf: Vec<u8>,
    /// a transfer is in progress
    active: bool,
}

impl ClipboardAssembler {
    /// Start a new transfer for a payload of `len` bytes. Oversized
    /// payloads are refused ([`ClipboardError::TooLarge`]) and never
    /// truncated.
    pub fn grab(&mut self, len: u32) -> Result<(), ClipboardError> {
        if len as usize > CLIPBOARD_MAX_SIZE {
            self.clear();
            return Err(ClipboardError::TooLarge(len));
        }
        self.expected_len = len;
        self.next_seq = 0;
        self.buf.clear();
        self.active = true;
        Ok(())
    }

    /// Feed one chunk. The declared length is validated against the
    /// chunk capacity and the remaining byte count BEFORE any payload
    /// byte is consumed, so a corrupt or hostile chunk can never cause
    /// an out-of-bounds read or a silent overflow.
    pub fn chunk(
        &mut self,
        seq: u16,
        len: u16,
        data: &[u8; CLIPBOARD_CHUNK_DATA],
    ) -> Result<(), ClipboardError> {
        if !self.active {
            return Err(ClipboardError::NotActive);
        }
        if len as usize > CLIPBOARD_CHUNK_DATA {
            self.clear();
            return Err(ClipboardError::ChunkTooLarge(len));
        }
        if seq != self.next_seq {
            let expected = self.next_seq;
            self.clear();
            return Err(ClipboardError::Gap { expected, got: seq });
        }
        let remaining = self.expected_len as usize - self.buf.len();
        if len as usize > remaining {
            self.clear();
            return Err(ClipboardError::Overflow);
        }
        self.buf.extend_from_slice(&data[..len as usize]);
        self.next_seq = seq.wrapping_add(1);
        Ok(())
    }

    /// Complete the transfer: verify the received byte count and the
    /// CRC, then hand back the reassembled payload.
    pub fn finish(&mut self, crc: u32) -> Result<Vec<u8>, ClipboardError> {
        if !self.active {
            return Err(ClipboardError::NotActive);
        }
        if self.buf.len() != self.expected_len as usize {
            let (received, expected) = (self.buf.len(), self.expected_len);
            self.clear();
            return Err(ClipboardError::Incomplete { received, expected });
        }
        let got = crc32(&self.buf);
        if got != crc {
            let expected = crc;
            self.clear();
            return Err(ClipboardError::CrcMismatch { expected, got });
        }
        self.active = false;
        Ok(std::mem::take(&mut self.buf))
    }

    fn clear(&mut self) {
        self.active = false;
        self.expected_len = 0;
        self.next_seq = 0;
        self.buf.clear();
    }
}

/// Build the full frame sequence for a clipboard payload: a grab, the
/// chunked data (sequence numbers start at 0; every chunk boundary is
/// placed on a UTF-8 code point boundary — a boundary that would split
/// a multi-byte character is moved back, which is why a chunk declares
/// its own valid length), and the final CRC announcement.
///
/// The caller is responsible for enforcing [`CLIPBOARD_MAX_SIZE`]
/// before calling; this function panics in debug builds on oversized
/// payloads and truncates silently in release builds (both must never
/// happen in production paths).
pub fn clipboard_frames(payload: &[u8]) -> Vec<ProtoEvent> {
    debug_assert!(
        payload.len() <= CLIPBOARD_MAX_SIZE,
        "clipboard payload exceeds the v1 size cap"
    );
    let mut events = Vec::new();
    events.push(ProtoEvent::ClipboardGrab {
        len: payload.len() as u32,
    });
    let mut offset = 0usize;
    let mut seq = 0u16;
    while offset < payload.len() {
        let mut take = (payload.len() - offset).min(CLIPBOARD_CHUNK_DATA);
        // never split a UTF-8 code point across a chunk boundary: move
        // the boundary back to the previous code point and declare the
        // shortened length. For valid UTF-8 input a boundary always
        // exists within 4 bytes; the `take == 0` guard only exists so
        // non-UTF-8 input cannot spin here forever.
        while !is_code_point_boundary(payload, offset + take) {
            if take == 0 {
                break;
            }
            take -= 1;
        }
        if take == 0 {
            // unreachable for valid UTF-8 payloads
            break;
        }
        let mut data = [0u8; CLIPBOARD_CHUNK_DATA];
        data[..take].copy_from_slice(&payload[offset..offset + take]);
        events.push(ProtoEvent::ClipboardChunk {
            seq,
            len: take as u16,
            data,
        });
        offset += take;
        seq += 1;
    }
    events.push(ProtoEvent::ClipboardDone {
        crc32: crc32(payload),
    });
    events
}

// ---------------------------------------------------------------------------
// file transfer codec
// ---------------------------------------------------------------------------

/// Build the [`ProtoEvent::FileOffer`] frame for a file of `name` and
/// `size`. The caller must validate `name` (≤ [`FILE_NAME_MAX`] bytes)
/// and `size` (≤ [`FILE_MAX_SIZE`]) before calling; this function
/// panics in debug builds on oversized values (production paths check
/// first and refuse instead).
pub fn file_offer_event(id: u32, name: &str, size: u64) -> ProtoEvent {
    debug_assert!(
        name.len() <= FILE_NAME_MAX,
        "file name exceeds the {FILE_NAME_MAX}-byte cap"
    );
    debug_assert!(size <= FILE_MAX_SIZE, "file exceeds the 2 GiB v1 cap");
    let mut name_buf = [0u8; FILE_NAME_MAX];
    name_buf[..name.len()].copy_from_slice(name.as_bytes());
    ProtoEvent::FileOffer {
        id,
        size,
        name_len: name.len() as u16,
        name: name_buf,
    }
}

/// Build the [`ProtoEvent::FileChunk`] frame for one chunk of `data`
/// (≤ [`FILE_CHUNK_DATA`] bytes), zero-padded to the fixed chunk
/// capacity. The caller must validate the length; this function panics
/// in debug builds on oversized chunks (production paths never
/// produce them).
pub fn file_chunk_event(id: u32, seq: u32, data: &[u8]) -> ProtoEvent {
    debug_assert!(
        data.len() <= FILE_CHUNK_DATA,
        "file chunk exceeds the chunk capacity"
    );
    let mut chunk = [0u8; FILE_CHUNK_DATA];
    chunk[..data.len()].copy_from_slice(data);
    ProtoEvent::FileChunk {
        id,
        seq,
        len: data.len() as u16,
        data: chunk,
    }
}

/// Build the full frame sequence for a file transfer: an offer, the
/// chunked data (sequence numbers start at 0; unlike the clipboard
/// codec there is no UTF-8 boundary constraint — file bytes are
/// opaque), and the final CRC announcement. Test helper and building
/// block for small files; the production sender streams chunk frames
/// straight from disk.
pub fn file_frames(id: u32, name: &str, payload: &[u8]) -> Vec<ProtoEvent> {
    debug_assert!(
        payload.len() as u64 <= FILE_MAX_SIZE,
        "file exceeds the cap"
    );
    let mut events = Vec::new();
    events.push(file_offer_event(id, name, payload.len() as u64));
    let mut offset = 0usize;
    let mut seq = 0u32;
    while offset < payload.len() {
        let take = (payload.len() - offset).min(FILE_CHUNK_DATA);
        events.push(file_chunk_event(id, seq, &payload[offset..offset + take]));
        offset += take;
        seq += 1;
    }
    events.push(ProtoEvent::FileDone {
        id,
        crc32: crc32(payload),
    });
    events
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference implementation of the original bit-by-bit CRC-32 from
    /// Task 10, kept to pin the table-driven [`crc32`] / [`Crc32`]
    /// behavior: both must produce identical values.
    fn crc32_reference(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let lsb = crc & 1;
                crc = (crc >> 1) ^ (0xedb8_8320 * lsb);
            }
        }
        !crc
    }

    /// Deterministic pseudo-random byte pattern covering all byte values.
    fn pattern(len: usize) -> Vec<u8> {
        let mut state = 0x1234_5678u32;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn table_crc_matches_bit_by_bit_reference() {
        for len in [0usize, 1, 7, 63, 64, 2048, 5000] {
            let data = pattern(len);
            assert_eq!(crc32(&data), crc32_reference(&data), "len {len}");
        }
        // the empty payload CRC must be 0 (register never advanced)
        assert_eq!(crc32(&[]), 0);
        assert_eq!(crc32(&[]), crc32_reference(&[]));
    }

    #[test]
    fn incremental_crc_equals_one_shot_crc() {
        let data = pattern(10_000);
        // one-shot
        let whole = crc32(&data);
        // chained in odd-sized chunks, mirroring how a file transfer
        // folds chunks of varying size
        let mut incremental = Crc32::new();
        let mut offset = 0;
        for take in [1, 3, 16, 1024, 7, 4096, 4809] {
            let end = (offset + take).min(data.len());
            if offset >= end {
                break;
            }
            incremental.update(&data[offset..end]);
            offset = end;
        }
        if offset < data.len() {
            incremental.update(&data[offset..]);
        }
        assert_eq!(incremental.value(), whole);
    }

    /// The new file events must encode and decode losslessly, in one
    /// piece and (the real transport case) sliced to the payload length.
    #[test]
    fn file_events_roundtrip() {
        let payload = pattern(3 * FILE_CHUNK_DATA + 123);
        for event in file_frames(0xdead_beef, "report-final v2.pdf", &payload) {
            let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
            assert!(len <= MAX_FRAME_LIMIT_SANITY, "frame {len} over cap");
            let decoded = ProtoEvent::try_from(&buf[..len]).expect("decode");
            match (event, decoded) {
                (
                    ProtoEvent::FileOffer { id, size, .. },
                    ProtoEvent::FileOffer {
                        id: id2,
                        size: size2,
                        name_len,
                        ..
                    },
                ) => {
                    assert_eq!(id, id2);
                    assert_eq!(size, size2);
                    assert_eq!(name_len, "report-final v2.pdf".len() as u16);
                }
                (
                    ProtoEvent::FileChunk {
                        id,
                        seq,
                        len,
                        ref data,
                    },
                    ProtoEvent::FileChunk {
                        id: id2,
                        seq: seq2,
                        len: len2,
                        data: data2,
                    },
                ) => {
                    assert_eq!(id, id2);
                    assert_eq!(seq, seq2);
                    assert_eq!(len, len2);
                    assert_eq!(&data[..len as usize], &data2[..len2 as usize]);
                }
                (
                    ProtoEvent::FileDone { id, crc32 },
                    ProtoEvent::FileDone {
                        id: id2,
                        crc32: crc2,
                    },
                ) => {
                    assert_eq!(id, id2);
                    assert_eq!(crc32, crc2);
                }
                (a, b) => panic!("roundtrip mismatch: {a:?} vs {b:?}"),
            }
        }
    }

    /// Sanity cap used by the roundtrip test: MAX_EVENT_SIZE itself.
    /// (Kept as a named binding so the assert reads clearly.)
    const MAX_FRAME_LIMIT_SANITY: usize = MAX_EVENT_SIZE;

    /// Decoding a truncated payload must error, never panic or read
    /// past the frame (validate-before-read).
    #[test]
    fn truncated_file_frames_error_cleanly() {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) =
            file_chunk_event(1, 0, &[0xaa; FILE_CHUNK_DATA]).into();
        for cut in [1usize, 5, 9, 11, 100, FILE_CHUNK_DATA - 1] {
            let end = len.min(cut);
            assert!(
                ProtoEvent::try_from(&buf[..end]).is_err(),
                "truncation at {cut} must be rejected"
            );
        }
        // a full-length payload decodes fine
        assert!(ProtoEvent::try_from(&buf[..len]).is_ok());
    }

    /// A declared name_len above the name cap is a protocol violation
    /// (refuse, never truncate the name).
    #[test]
    fn oversized_name_len_is_rejected() {
        // hand-craft the frame: type + id + size + name_len = FILE_NAME_MAX + 1
        let mut buf = vec![EventType::FileOffer as u8];
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(&10u64.to_be_bytes());
        buf.extend_from_slice(&((FILE_NAME_MAX + 1) as u16).to_be_bytes());
        buf.extend_from_slice(&[0u8; FILE_NAME_MAX]);
        assert!(ProtoEvent::try_from(&buf[..]).is_err());
    }

    /// Event type discriminants of the file events: appended after the
    /// clipboard ones so old peers skip them per forward-compat.
    #[test]
    fn file_event_discriminants_are_appended() {
        assert_eq!(EventType::ClipboardGrab as u8, 12);
        assert_eq!(EventType::ClipboardChunk as u8, 13);
        assert_eq!(EventType::ClipboardDone as u8, 14);
        assert_eq!(EventType::FileOffer as u8, 15);
        assert_eq!(EventType::FileChunk as u8, 16);
        assert_eq!(EventType::FileDone as u8, 17);
        assert_eq!(EventType::FileResume as u8, 18);
    }

    /// The remote-lock event type is appended after the file ones
    /// (discriminant 19) so old peers skip it per forward-compat.
    #[test]
    fn lock_peer_event_discriminant_is_appended() {
        assert_eq!(EventType::LockPeer as u8, 19);
    }

    /// The screen-shape event type is appended after the remote-lock
    /// one (discriminant 20) so old peers skip it per forward-compat.
    #[test]
    fn screen_size_event_discriminant_is_appended() {
        assert_eq!(EventType::ScreenSize as u8, 20);
    }

    /// ScreenSize round-trips losslessly, sliced to the payload length
    /// (the real transport case), and stale trailing bytes never
    /// influence the decode.
    #[test]
    fn screen_size_roundtrip() {
        let event = ProtoEvent::ScreenSize {
            width: 3840,
            height: 2160,
        };
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        assert_eq!(len, 9, "type byte + two u32 fields");
        let decoded = ProtoEvent::try_from(&buf[..len]).expect("decode");
        assert!(matches!(
            decoded,
            ProtoEvent::ScreenSize {
                width: 3840,
                height: 2160
            }
        ));
        // stale trailing bytes from a previous frame must not influence
        // decoding (the receive loops slice to the payload length)
        let decoded = ProtoEvent::try_from(&buf[..]).expect("decode with stale tail");
        assert!(matches!(
            decoded,
            ProtoEvent::ScreenSize {
                width: 3840,
                height: 2160
            }
        ));
        // truncated payload errors, never panics
        assert!(ProtoEvent::try_from(&buf[..5]).is_err());
    }

    /// LockPeer is a payload-less event: it encodes to exactly the
    /// type byte and decodes back losslessly, sliced to the payload
    /// length (the real transport case).
    #[test]
    fn lock_peer_roundtrip() {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::LockPeer.into();
        assert_eq!(len, 1, "LockPeer is a single type byte on the wire");
        let decoded = ProtoEvent::try_from(&buf[..len]).expect("decode");
        assert!(matches!(decoded, ProtoEvent::LockPeer));
        // stale trailing bytes from a previous frame must not influence
        // decoding (the receive loop slices to the payload length)
        let decoded = ProtoEvent::try_from(&buf[..]).expect("decode with stale tail");
        assert!(matches!(decoded, ProtoEvent::LockPeer));
    }

    /// MAX_EVENT_SIZE must cover the largest file chunk frame.
    #[test]
    fn max_event_size_covers_file_chunk() {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) =
            file_chunk_event(1, 0, &[0u8; FILE_CHUNK_DATA]).into();
        assert_eq!(len, MAX_EVENT_SIZE);
        assert_eq!(buf.len(), MAX_EVENT_SIZE);
    }
}
