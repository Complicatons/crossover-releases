//! Framed TLS-over-TCP transport.
//!
//! This module provides the wire framing used for all event traffic:
//! every event payload is sent as a single frame consisting of a 4-byte
//! big-endian payload length followed by the raw event payload. The TLS
//! streams returned by [`dial`] and [`accept`] wrap a TCP stream with
//! `TCP_NODELAY` enabled, and expose a uniform [`Peer`] interface that
//! yields exactly one frame per [`Peer::recv`] call.
//!
//! Event payloads produced by [`lan_mouse_proto`] are always smaller than
//! [`MAX_FRAME_SIZE`]; larger payloads are rejected with an
//! [`io::ErrorKind::InvalidData`] error instead of being truncated.
//!
//! Frames may be up to [`MAX_FRAME_SIZE`] bytes (sized from
//! [`lan_mouse_proto::MAX_EVENT_SIZE`], currently the 16 KiB file chunk);
//! legacy peers only ever send smaller frames.

use std::{io, mem::size_of, sync::Arc};

use async_trait::async_trait;
use lan_mouse_proto::MAX_EVENT_SIZE;
use rustls::pki_types::CertificateDer;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf, split},
    net::TcpStream,
    sync::Mutex,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector, client::TlsStream as ClientTlsStream,
    server::TlsStream as ServerTlsStream,
};

/// maximum size of a single frame payload in bytes.
///
/// The largest event is a file-transfer chunk (16 KiB payload + header,
/// see [`lan_mouse_proto::MAX_EVENT_SIZE`]). Sizing the frame cap to
/// the event cap keeps the compile-time invariant below automatic;
/// legacy peers only ever send smaller frames, so the larger cap
/// changes nothing for them.
pub const MAX_FRAME_SIZE: usize = lan_mouse_proto::MAX_EVENT_SIZE;

/// size in bytes of the big-endian frame length prefix
const HEADER_SIZE: usize = size_of::<u32>();

/// Compile-time guarantee that [`MAX_FRAME_SIZE`] can hold any encoded
/// event produced by [`lan_mouse_proto`] (const arithmetic overflows and
/// fails compilation otherwise).
const _: usize = MAX_FRAME_SIZE - MAX_EVENT_SIZE;

/// A bidirectional connection to a remote peer.
///
/// Implementations wrap the byte streams produced by [`dial`] and
/// [`accept`]; [`Peer::recv`] returns exactly one length-prefixed frame
/// payload per call, or `Ok(0)` once the peer has closed the connection.
#[async_trait]
pub trait Peer: Send + Sync {
    async fn send(&self, buf: &[u8]) -> io::Result<()>;
    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize>;
    async fn close(&self);
}

/// Shared reference to a peer connection.
pub type PeerRef = std::sync::Arc<dyn Peer + Send + Sync>;

/// Client side TLS connection created by [`dial`].
///
/// The TLS stream is split into independent read/write halves: `recv`
/// parks holding the *read* lock while waiting for the next frame, so
/// `send` must never contend on the same lock (a single shared mutex held
/// across the `recv` await deadlocked the heartbeat: its second ping
/// blocked forever behind a receive loop parked in `recv`, killing every
/// reply and ping after the first — found on-device in Task 9).
pub struct TlsClientConn {
    writer: Mutex<FramedWrite<WriteHalf<ClientTlsStream<TcpStream>>>>,
    reader: Mutex<FramedRead<ReadHalf<ClientTlsStream<TcpStream>>>>,
}

/// Server side TLS connection created by [`accept`].
pub struct TlsServerConn {
    writer: Mutex<FramedWrite<WriteHalf<ServerTlsStream<TcpStream>>>>,
    reader: Mutex<FramedRead<ReadHalf<ServerTlsStream<TcpStream>>>>,
    /// peer (client) certificate captured at handshake time
    peer_cert: Option<CertificateDer<'static>>,
}

impl TlsServerConn {
    /// DER bytes of the peer (client) certificate presented during the
    /// handshake, if any. Captured at accept time (before the stream is
    /// split — the split halves no longer expose the TLS session).
    pub async fn peer_certificate(&self) -> Option<CertificateDer<'static>> {
        self.peer_cert.clone()
    }
}

/// Connect to a TLS server over `stream` and return a framed client
/// connection.
///
/// The TLS server name used for the handshake is derived from the remote
/// IP address of `stream`, so the peer certificate must carry the address
/// as a subject alternative name.
pub async fn dial(stream: TcpStream, tls: rustls::ClientConfig) -> io::Result<TlsClientConn> {
    stream.set_nodelay(true)?;
    let peer = stream.peer_addr()?;
    let server_name = rustls::pki_types::ServerName::IpAddress(peer.ip().into());
    let connector = TlsConnector::from(Arc::new(tls));
    log::debug!("dialing TLS connection to {peer} ...");
    let tls_stream = connector.connect(server_name, stream).await?;
    log::debug!("TLS connection to {peer} established");
    let (reader, writer) = split(tls_stream);
    Ok(TlsClientConn {
        writer: Mutex::new(FramedWrite::new(writer)),
        reader: Mutex::new(FramedRead::new(reader)),
    })
}

/// Accept a TLS client connection on `stream` and return a framed server
/// connection.
pub async fn accept(stream: TcpStream, tls: rustls::ServerConfig) -> io::Result<TlsServerConn> {
    stream.set_nodelay(true)?;
    let peer = stream.peer_addr()?;
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let tls_stream = acceptor.accept(stream).await?;
    log::debug!("accepted TLS connection from {peer}");
    let peer_cert = tls_stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first().cloned());
    let (reader, writer) = split(tls_stream);
    Ok(TlsServerConn {
        writer: Mutex::new(FramedWrite::new(writer)),
        reader: Mutex::new(FramedRead::new(reader)),
        peer_cert,
    })
}

#[async_trait]
impl Peer for TlsClientConn {
    async fn send(&self, buf: &[u8]) -> io::Result<()> {
        self.writer.lock().await.send(buf).await
    }

    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.lock().await.recv(buf).await
    }

    async fn close(&self) {
        let mut writer = self.writer.lock().await;
        if let Err(e) = writer.stream.shutdown().await {
            log::debug!("failed to close TLS connection cleanly: {e}");
        }
    }
}

#[async_trait]
impl Peer for TlsServerConn {
    async fn send(&self, buf: &[u8]) -> io::Result<()> {
        self.writer.lock().await.send(buf).await
    }

    async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.lock().await.recv(buf).await
    }

    async fn close(&self) {
        let mut writer = self.writer.lock().await;
        if let Err(e) = writer.stream.shutdown().await {
            log::debug!("failed to close TLS connection cleanly: {e}");
        }
    }
}

/// Length-prefixed framing over an async byte stream (write side).
struct FramedWrite<S> {
    stream: S,
}

impl<S> FramedWrite<S>
where
    S: AsyncWrite + Unpin + Send,
{
    fn new(stream: S) -> Self {
        Self { stream }
    }

    async fn send(&mut self, buf: &[u8]) -> io::Result<()> {
        let frame = encode_frame(buf)?;
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }
}

/// Length-prefixed framing over an async byte stream (read side).
struct FramedRead<S> {
    stream: S,
    read_buf: Vec<u8>,
}

impl<S> FramedRead<S>
where
    S: AsyncRead + Unpin + Send,
{
    fn new(stream: S) -> Self {
        Self {
            stream,
            read_buf: Vec::new(),
        }
    }

    /// Reads exactly one frame into `buf` and returns its payload length.
    ///
    /// Returns `Ok(0)` if the peer closed the connection cleanly. The
    /// internal read buffer keeps any bytes belonging to subsequent frames
    /// so pipelined frames are never lost.
    async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.read_buf.len() >= HEADER_SIZE {
                let len = self.pending_frame_len(buf.len())?;
                if self.read_buf.len() >= HEADER_SIZE + len {
                    buf[..len].copy_from_slice(&self.read_buf[HEADER_SIZE..HEADER_SIZE + len]);
                    self.read_buf.drain(..HEADER_SIZE + len);
                    return Ok(len);
                }
            }

            let mut chunk = [0u8; 4096];
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                return if self.read_buf.is_empty() {
                    Ok(0)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed in the middle of a frame",
                    ))
                };
            }
            self.read_buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Validates the frame length header and returns the expected payload
    /// length.
    ///
    /// Requires at least [`HEADER_SIZE`] bytes in the read buffer.
    fn pending_frame_len(&self, buf_len: usize) -> io::Result<usize> {
        let header: [u8; HEADER_SIZE] = self.read_buf[..HEADER_SIZE]
            .try_into()
            .map_err(|_| io::Error::other("short frame header"))?;
        let len = u32::from_be_bytes(header) as usize;
        if len == 0 {
            // a zero length payload would be indistinguishable from a clean
            // EOF (Ok(0)), so empty frames are treated as protocol violations
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "received empty frame",
            ))
        } else if len > MAX_FRAME_SIZE {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frame of {len} bytes exceeds MAX_FRAME_SIZE ({MAX_FRAME_SIZE})"),
            ))
        } else if len > buf_len {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frame of {len} bytes exceeds caller buffer of {buf_len} bytes"),
            ))
        } else {
            Ok(len)
        }
    }
}

/// Wraps `payload` in a frame: a 4-byte big-endian length prefix followed
/// by the payload bytes.
fn encode_frame(payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "payload of {} bytes exceeds MAX_FRAME_SIZE ({MAX_FRAME_SIZE})",
                payload.len()
            ),
        ));
    }
    // the size check above guarantees the length fits into u32
    let len = payload.len() as u32;
    let mut frame = Vec::with_capacity(HEADER_SIZE + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, duplex};

    /// Fills `buf` with a sentinel byte so tests can detect whether `recv`
    /// wrote exactly the frame payload and nothing else.
    fn sentinel_buf() -> [u8; MAX_FRAME_SIZE] {
        [0xaau8; MAX_FRAME_SIZE]
    }

    #[tokio::test]
    async fn encode_frame_prepends_be_length() {
        let payload = [0xabu8; 21];
        let frame = encode_frame(&payload).unwrap();
        assert_eq!(frame.len(), 4 + payload.len());
        assert_eq!(&frame[..4], &(payload.len() as u32).to_be_bytes());
        assert_eq!(&frame[4..], &payload[..]);
    }

    #[tokio::test]
    async fn encode_frame_accepts_payload_at_size_limit() {
        let payload = [0u8; MAX_FRAME_SIZE];
        assert!(encode_frame(&payload).is_ok());
    }

    #[tokio::test]
    async fn oversized_payload_is_rejected_with_invalid_data() {
        let payload = [0u8; MAX_FRAME_SIZE + 1];
        let err = encode_frame(&payload).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn recv_decodes_exactly_the_payload_length() {
        let (mut writer, reader) = duplex(1024);
        let mut conn = FramedRead::new(reader);
        let payload = [7u8; 32];
        writer
            .write_all(&encode_frame(&payload).unwrap())
            .await
            .unwrap();
        let mut buf = sentinel_buf();
        let n = conn.recv(&mut buf).await.unwrap();
        assert_eq!(n, payload.len());
        assert_eq!(&buf[..n], &payload[..]);
        // bytes behind the payload must remain untouched
        assert!(buf[n..].iter().all(|&b| b == 0xaa));
    }

    #[tokio::test]
    async fn recv_returns_exactly_one_frame_per_call() {
        let (mut writer, reader) = duplex(1024);
        let mut conn = FramedRead::new(reader);
        let first = [1u8, 2, 3];
        let second = [4u8, 5];
        writer
            .write_all(&encode_frame(&first).unwrap())
            .await
            .unwrap();
        writer
            .write_all(&encode_frame(&second).unwrap())
            .await
            .unwrap();
        let mut buf = sentinel_buf();
        assert_eq!(conn.recv(&mut buf).await.unwrap(), first.len());
        assert_eq!(&buf[..first.len()], &first[..]);
        assert_eq!(conn.recv(&mut buf).await.unwrap(), second.len());
        assert_eq!(&buf[..second.len()], &second[..]);
    }

    #[tokio::test]
    async fn recv_rejects_oversized_frame_header_with_invalid_data() {
        let (mut writer, reader) = duplex(1024);
        let mut conn = FramedRead::new(reader);
        let len = (MAX_FRAME_SIZE + 1) as u32;
        writer.write_all(&len.to_be_bytes()).await.unwrap();
        let mut buf = sentinel_buf();
        let err = conn.recv(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn recv_rejects_empty_frame_with_invalid_data() {
        // a zero length frame must not be reported as a clean EOF (Ok(0)),
        // otherwise peers could be dropped silently on protocol violations
        let (mut writer, reader) = duplex(1024);
        let mut conn = FramedRead::new(reader);
        writer.write_all(&0u32.to_be_bytes()).await.unwrap();
        let mut buf = sentinel_buf();
        let err = conn.recv(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn recv_rejects_frame_larger_than_buffer_with_invalid_data() {
        let (mut writer, reader) = duplex(1024);
        let mut conn = FramedRead::new(reader);
        let payload = [9u8; 16];
        writer
            .write_all(&encode_frame(&payload).unwrap())
            .await
            .unwrap();
        let mut buf = [0u8; 4];
        let err = conn.recv(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn recv_reports_clean_eof_as_zero() {
        let (writer, reader) = duplex(1024);
        let mut conn = FramedRead::new(reader);
        drop(writer);
        let mut buf = sentinel_buf();
        assert_eq!(conn.recv(&mut buf).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn recv_reports_truncated_frame_as_unexpected_eof() {
        let (mut writer, reader) = duplex(1024);
        let mut conn = FramedRead::new(reader);
        writer.write_all(&16u32.to_be_bytes()).await.unwrap();
        writer.write_all(&[1u8, 2, 3]).await.unwrap();
        drop(writer);
        let mut buf = sentinel_buf();
        let err = conn.recv(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    // compile-time assertions that the TLS connections implement `Peer`
    // and can be shared as `PeerRef`
    const _: () = {
        const fn assert_peer<T: Peer + 'static>() {}
        assert_peer::<TlsClientConn>();
        assert_peer::<TlsServerConn>();
    };
}
