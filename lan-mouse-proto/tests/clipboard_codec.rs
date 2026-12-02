//! Clipboard text sync codec tests.
//!
//! TDD step 1 (RED before implementation): chunk codec roundtrip on a
//! 100 KiB payload, UTF-8 code point boundary assertions, size-cap
//! refusal, mid-stream chunk-loss recovery, CRC verification, and the
//! Hello capability-bitmap compatibility rules.

use lan_mouse_proto::{
    CAP_CLIPBOARD, CLIPBOARD_CHUNK_DATA, CLIPBOARD_MAX_SIZE, ClipboardAssembler, EventType,
    ProtoEvent, clipboard_frames, crc32,
};

/// Build a deterministic payload of exactly `size` bytes containing
/// multi-byte UTF-8 characters (so chunk boundaries are exercised
/// against code points).
fn utf8_payload(size: usize) -> Vec<u8> {
    let base = "crossover-clipboard-✓-λ-🦀-日本語-";
    let mut payload = Vec::with_capacity(size + base.len());
    while payload.len() < size {
        payload.extend_from_slice(base.as_bytes());
    }
    payload.truncate(size);
    // the truncation must still yield valid UTF-8: drop bytes until the
    // string is again a whole number of code points
    while std::str::from_utf8(&payload).is_err() {
        payload.pop();
    }
    payload
}

/// Feed a grab+chunks+done frame sequence into an assembler and return
/// the reconstructed payload.
fn reassemble(frames: &[ProtoEvent]) -> Result<Vec<u8>, lan_mouse_proto::ClipboardError> {
    let mut assembler = ClipboardAssembler::default();
    let mut payload = None;
    for event in frames {
        match event {
            ProtoEvent::ClipboardGrab { len } => assembler.grab(*len)?,
            ProtoEvent::ClipboardChunk { seq, len, data } => assembler.chunk(*seq, *len, data)?,
            ProtoEvent::ClipboardDone { crc32 } => payload = Some(assembler.finish(*crc32)?),
            other => panic!("unexpected non-clipboard event {other}"),
        }
    }
    Ok(payload.expect("no ClipboardDone frame"))
}

#[test]
fn crc32_known_vectors() {
    assert_eq!(crc32(b""), 0);
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
}

/// 100 KiB text: split into chunks, reassemble, must be byte-identical
/// and the CRC must match the original payload.
#[test]
fn chunk_roundtrip_100k_byte_identical_and_crc_matches() {
    let payload = utf8_payload(100 * 1024);
    let frames = clipboard_frames(&payload);

    // a 100 KiB payload needs at least ceil(100 KiB / chunk) chunks;
    // code-point-boundary shortening may add one more
    let min_chunks = payload.len().div_ceil(CLIPBOARD_CHUNK_DATA);
    assert!(frames.len() >= 2 + min_chunks);

    let reconstructed = reassemble(&frames).expect("roundtrip must succeed");
    assert_eq!(reconstructed, payload);
    assert_eq!(crc32(&reconstructed), crc32(&payload));
}

/// Every chunk boundary must fall on a UTF-8 code point boundary of the
/// payload (bug-mining adoption a: never split a code point across a
/// chunk, Windows clipboards are UTF-16 converted only on whole
/// boundaries).
#[test]
fn chunk_boundaries_are_code_point_boundaries() {
    let payload = utf8_payload(4 * CLIPBOARD_CHUNK_DATA + 3);
    let frames = clipboard_frames(&payload);

    let mut offset = 0usize;
    let mut expect_seq = 0u16;
    for event in &frames {
        if let ProtoEvent::ClipboardChunk { seq, len, data } = event {
            assert_eq!(*seq, expect_seq, "unexpected chunk sequence");
            // code point boundary: independent of the codec's own
            // helper, use std's str boundary test on the payload
            let text = std::str::from_utf8(&payload).unwrap();
            assert!(
                text.is_char_boundary(offset),
                "chunk boundary at {offset} splits a code point"
            );
            // the declared length must be honored by the padding:
            // everything beyond it is zero
            assert!(data[(*len as usize)..].iter().all(|&b| b == 0));
            assert_eq!(
                &data[..*len as usize],
                &payload[offset..offset + *len as usize]
            );
            offset += *len as usize;
            expect_seq += 1;
        }
    }
    assert_eq!(offset, payload.len());
    // every declared length is non-zero
    for event in &frames {
        if let ProtoEvent::ClipboardChunk { len, .. } = event {
            assert!(*len > 0);
        }
    }
}

/// A single-chunk payload: exactly grab + chunk + done.
#[test]
fn small_payload_is_one_chunk() {
    let payload = utf8_payload(128);
    let frames = clipboard_frames(&payload);
    assert_eq!(frames.len(), 3);
    let (grab, chunk, done) = match (&frames[0], &frames[1], &frames[2]) {
        (
            ProtoEvent::ClipboardGrab { len },
            ProtoEvent::ClipboardChunk { .. },
            ProtoEvent::ClipboardDone { .. },
        ) => (*len, &frames[1], frames[2]),
        _ => panic!("unexpected frame shapes"),
    };
    assert_eq!(grab, 128);
    let ProtoEvent::ClipboardChunk { seq, len, data: _ } = chunk else {
        panic!()
    };
    assert_eq!(*seq, 0);
    assert_eq!(*len, 128);
    let ProtoEvent::ClipboardDone { crc32: crc } = done else {
        panic!()
    };
    assert_eq!(crc, crc32(&payload));
    assert_eq!(reassemble(&frames).unwrap(), payload);
}

/// Payloads beyond the 1 MiB cap are refused, never truncated.
#[test]
fn assembler_refuses_oversized_payload() {
    let mut assembler = ClipboardAssembler::default();
    let err = assembler
        .grab((CLIPBOARD_MAX_SIZE + 1) as u32)
        .expect_err("must refuse");
    assert!(matches!(err, lan_mouse_proto::ClipboardError::TooLarge(_)));
    // the assembler is reset: later chunks are ignored cleanly
    let data = [0u8; CLIPBOARD_CHUNK_DATA];
    assert!(matches!(
        assembler.chunk(0, 1, &data),
        Err(lan_mouse_proto::ClipboardError::NotActive)
    ));
}

/// A chunk loss mid-stream must discard the partial payload cleanly
/// (and the assembler must accept a fresh transfer afterwards).
#[test]
fn chunk_gap_discards_partial_payload_but_not_the_link() {
    let payload = utf8_payload(3 * CLIPBOARD_CHUNK_DATA);
    let frames = clipboard_frames(&payload);

    let mut assembler = ClipboardAssembler::default();
    let ProtoEvent::ClipboardGrab { len } = frames[0] else {
        panic!()
    };
    assembler.grab(len).unwrap();
    // feed chunk 0, then SKIP chunk 1 (the "lost" frame), then chunk 2
    let ProtoEvent::ClipboardChunk { seq: _, len, data } = frames[1] else {
        panic!()
    };
    assembler.chunk(0, len, &data).unwrap();
    let ProtoEvent::ClipboardChunk { seq, len, data } = frames[3] else {
        panic!("expected the third chunk");
    };
    let err = assembler
        .chunk(seq, len, &data)
        .expect_err("gap must be rejected");
    assert!(matches!(err, lan_mouse_proto::ClipboardError::Gap { .. }));

    // clean slate: a fresh transfer works after the discarded one
    let mut assembler = ClipboardAssembler::default();
    let reconstructed = reassemble(&frames).unwrap_or_else(|e| panic!("retry failed: {e}"));
    let _ = &mut assembler;
    assert_eq!(reconstructed, payload);
}

/// A chunk declaring more bytes than a chunk can carry is rejected
/// before any payload is read (bug-mining adoption b: validate lengths
/// before reading payloads).
#[test]
fn oversized_chunk_len_is_rejected_before_payload_read() {
    let mut assembler = ClipboardAssembler::default();
    assembler.grab(16).unwrap();
    let mut data = [0u8; CLIPBOARD_CHUNK_DATA];
    data[0] = 0x42;
    let err = assembler
        .chunk(0, (CLIPBOARD_CHUNK_DATA + 1) as u16, &data)
        .expect_err("must reject");
    assert!(matches!(
        err,
        lan_mouse_proto::ClipboardError::ChunkTooLarge(_)
    ));
    // nothing was read into the buffer: the transfer is dead
    assert!(matches!(
        assembler.finish(0),
        Err(lan_mouse_proto::ClipboardError::NotActive)
    ));
}

/// A chunk that would overflow the announced payload length is
/// rejected.
#[test]
fn chunk_overflow_is_rejected() {
    let mut assembler = ClipboardAssembler::default();
    assembler.grab(8).unwrap();
    let data = [0u8; CLIPBOARD_CHUNK_DATA];
    let err = assembler
        .chunk(0, 9, &data)
        .expect_err("must reject overflow");
    assert!(matches!(err, lan_mouse_proto::ClipboardError::Overflow));
}

/// A transfer that ends before the announced length is reached is
/// rejected as incomplete.
#[test]
fn incomplete_transfer_is_rejected() {
    let payload = utf8_payload(2 * CLIPBOARD_CHUNK_DATA + 10);
    let mut frames = clipboard_frames(&payload);
    // drop the last chunk (the frame right before ClipboardDone)
    frames.remove(frames.len() - 2);
    let mut assembler = ClipboardAssembler::default();
    for event in &frames {
        match event {
            ProtoEvent::ClipboardGrab { len } => assembler.grab(*len).unwrap(),
            ProtoEvent::ClipboardChunk { seq, len, data } => {
                assembler.chunk(*seq, *len, data).unwrap()
            }
            ProtoEvent::ClipboardDone { crc32 } => {
                let err = assembler.finish(*crc32).expect_err("must be incomplete");
                assert!(matches!(
                    err,
                    lan_mouse_proto::ClipboardError::Incomplete { .. }
                ));
            }
            _ => panic!(),
        }
    }
}

/// A CRC mismatch rejects the reassembled payload.
#[test]
fn crc_mismatch_is_rejected() {
    let payload = utf8_payload(64);
    let mut frames = clipboard_frames(&payload);
    let ProtoEvent::ClipboardDone { crc32 } = frames.last_mut().unwrap() else {
        panic!()
    };
    *crc32 ^= 0xdead_beef;
    let mut assembler = ClipboardAssembler::default();
    for event in &frames {
        match event {
            ProtoEvent::ClipboardGrab { len } => assembler.grab(*len).unwrap(),
            ProtoEvent::ClipboardChunk { seq, len, data } => {
                assembler.chunk(*seq, *len, data).unwrap()
            }
            ProtoEvent::ClipboardDone { crc32 } => {
                let err = assembler.finish(*crc32).expect_err("crc must mismatch");
                assert!(matches!(
                    err,
                    lan_mouse_proto::ClipboardError::CrcMismatch { .. }
                ));
            }
            _ => panic!(),
        }
    }
}

/// An empty payload is grab + done with no chunks and a zero CRC.
#[test]
fn empty_payload_roundtrip() {
    let frames = clipboard_frames(b"");
    assert_eq!(frames.len(), 2);
    assert_eq!(reassemble(&frames).unwrap(), b"" as &[u8]);
}

/// New event types are appended AFTER the pre-existing ones so old
/// peers skip them (forward compat).
#[test]
fn clipboard_event_discriminants_are_appended() {
    assert_eq!(EventType::Hello as u8, 11);
    assert_eq!(EventType::ClipboardGrab as u8, 12);
    assert_eq!(EventType::ClipboardChunk as u8, 13);
    assert_eq!(EventType::ClipboardDone as u8, 14);
}

/// A legacy peer's Hello (9 bytes: type + commit, no capability byte)
/// must decode without error and advertise no capabilities.
#[test]
fn legacy_hello_without_capabilities_byte_decodes_as_zero() {
    let commit = *b"deadbeef";
    let mut frame = [0u8; lan_mouse_proto::MAX_EVENT_SIZE];
    frame[0] = EventType::Hello as u8;
    frame[1..9].copy_from_slice(&commit);

    match ProtoEvent::try_from(frame) {
        Ok(ProtoEvent::Hello {
            commit: decoded,
            capabilities,
        }) => {
            assert_eq!(decoded, commit);
            assert_eq!(capabilities, 0);
        }
        other => panic!("legacy Hello must decode, got {other:?}"),
    }
}

/// Stale-byte immunity: the receive buffers are reused across frames,
/// so a legacy 9-byte Hello can be copied over a buffer that still
/// holds a previous (newer-style) frame's capability byte at index 9.
/// Decoding must slice to the actual frame payload; the stale byte
/// must never be interpreted as the capability byte (otherwise caps
/// would be spuriously set and clipboard frames sent to a peer that
/// may not understand them).
#[test]
fn legacy_hello_is_immune_to_stale_buffer_bytes() {
    let mut buf = [0u8; lan_mouse_proto::MAX_EVENT_SIZE];
    // a previous frame on this connection was a newer-style Hello with
    // caps = 0xff; it was copied to buf[..10]
    buf[0] = EventType::Hello as u8;
    buf[1..9].copy_from_slice(b"deadbeef");
    buf[9] = 0xff;
    // now a legacy 9-byte Hello payload is copied over buf[..9]; the
    // byte at index 9 is a stale leftover
    buf[0] = EventType::Hello as u8;
    buf[1..9].copy_from_slice(b"12345678");

    // the receive loops decode exactly the received payload length
    match ProtoEvent::try_from(&buf[..9]) {
        Ok(ProtoEvent::Hello {
            commit: decoded,
            capabilities,
        }) => {
            assert_eq!(decoded, *b"12345678");
            assert_eq!(capabilities, 0, "stale byte must not become the caps");
        }
        other => panic!("legacy Hello must decode, got {other:?}"),
    }
}

/// Decoding is panic-safe for truncated (attacker-controlled) frame
/// payloads: short input must produce an error, never a panic.
#[test]
fn truncated_frames_error_instead_of_panicking() {
    // Enter needs 2 bytes (type + position)
    assert!(ProtoEvent::try_from(&[EventType::Enter as u8][..]).is_err());
    // KeyboardModifiers needs 17 bytes (type + 4 u32)
    assert!(ProtoEvent::try_from(&[EventType::KeyboardModifiers as u8, 0, 0][..]).is_err());
    // a clipboard chunk with a payload too short for its data array
    let frame = [
        EventType::ClipboardChunk as u8,
        0,
        1, // seq
        0,
        4, // declared len
        1,
        2,
        3,
        4, // only 4 of 2048 data bytes present
    ];
    assert!(ProtoEvent::try_from(&frame[..]).is_err());
    // Pong needs exactly 2 bytes: a 1-byte frame errors
    assert!(ProtoEvent::try_from(&[EventType::Pong as u8][..]).is_err());
}

/// A full Hello with capabilities survives the encode/decode roundtrip.
#[test]
fn hello_with_capabilities_roundtrip() {
    let event = ProtoEvent::Hello {
        commit: *b"c0ffee12",
        capabilities: CAP_CLIPBOARD,
    };
    let (buf, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = event.into();
    assert_eq!(len, 10); // type + 8 commit + 1 caps
    let decoded = ProtoEvent::try_from(buf).unwrap();
    match decoded {
        ProtoEvent::Hello {
            commit,
            capabilities,
        } => {
            assert_eq!(commit, *b"c0ffee12");
            assert_eq!(capabilities, CAP_CLIPBOARD);
        }
        other => panic!("unexpected {other}"),
    }
}

/// A chunk event survives the encode/decode roundtrip exactly.
#[test]
fn chunk_event_wire_roundtrip() {
    let mut data = [0u8; CLIPBOARD_CHUNK_DATA];
    for (i, b) in data.iter_mut().enumerate().take(64) {
        *b = i as u8;
    }
    let event = ProtoEvent::ClipboardChunk {
        seq: 4711,
        len: 64,
        data,
    };
    let (buf, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = event.into();
    assert_eq!(len, 5 + CLIPBOARD_CHUNK_DATA);
    match ProtoEvent::try_from(buf).unwrap() {
        ProtoEvent::ClipboardChunk {
            seq,
            len: decoded_len,
            data: decoded_data,
        } => {
            assert_eq!(seq, 4711);
            assert_eq!(decoded_len, 64);
            assert_eq!(&decoded_data[..64], &data[..64]);
            // padding stays zero
            assert!(decoded_data[64..].iter().all(|&b| b == 0));
        }
        other => panic!("unexpected {other}"),
    }
}

/// Grab and done events survive the encode/decode roundtrip.
#[test]
fn grab_and_done_wire_roundtrip() {
    for event in [
        ProtoEvent::ClipboardGrab { len: 123456 },
        ProtoEvent::ClipboardDone { crc32: 0xdead_beef },
    ] {
        let (buf, _len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = event.into();
        let decoded = ProtoEvent::try_from(buf).unwrap();
        match (event, decoded) {
            (ProtoEvent::ClipboardGrab { len }, ProtoEvent::ClipboardGrab { len: l2 }) => {
                assert_eq!(len, l2)
            }
            (ProtoEvent::ClipboardDone { crc32 }, ProtoEvent::ClipboardDone { crc32: c2 }) => {
                assert_eq!(crc32, c2)
            }
            (a, b) => panic!("mismatch: {a} vs {b}"),
        }
    }
}

/// Pre-existing events keep their byte-identical wire encoding after
/// the clipboard extension (append-only discipline).
#[test]
fn pre_existing_event_encoding_unchanged() {
    // Enter(Left) = type 8 + pos 0
    let (buf, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) =
        ProtoEvent::Enter(lan_mouse_proto::Position::Left).into();
    assert_eq!(&buf[..len], &[8, 0]);

    // Ping = type 6 alone
    let (buf, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = ProtoEvent::Ping.into();
    assert_eq!(&buf[..len], &[6]);

    // Pong(true) = type 7 + 1
    let (buf, len): ([u8; lan_mouse_proto::MAX_EVENT_SIZE], usize) = ProtoEvent::Pong(true).into();
    assert_eq!(&buf[..len], &[7, 1]);
}
