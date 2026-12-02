//! OS text-clipboard abstraction for clipboard sync.
//!
//! Every access to the OS clipboard — polling for local changes and
//! the daemon's own writes — is serialized on a single dedicated OS
//! thread. This is not just about avoiding blocking calls in async
//! code: the X11 backend's connection is tied to one thread, and
//! serializing a `Set` with the polls closes the echo-suppression
//! race (a poll can never observe the pre-write clipboard *after* the
//! service already recorded the new value).
//!
//! The watcher thread reports local clipboard changes on a channel;
//! the echo-suppression decision (never re-broadcast a clipboard we
//! just applied from a peer) lives in the service, which is the
//! authoritative guard.

use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("clipboard is not supported on this platform")]
    Unsupported,
    #[error("clipboard access failed: `{0}`")]
    Access(String),
}

/// Compile-time clipboard support on the current platform. Windows
/// uses the native clipboard; Linux/BSD use X11 (via XWayland on
/// Wayland compositors); macOS has no backend in v1.
pub const SUPPORTED: bool = cfg!(windows) || cfg!(x11_clipboard);

/// The capability bitmask this build advertises in the `Hello`
/// handshake. A peer that sees a bit set may send us the corresponding
/// events; a peer that does not advertise it never receives any.
///
/// Clipboard sync is platform-dependent ([`SUPPORTED`]); file transfer
/// and remote lock have no platform dependency (file transfer needs
/// only a Downloads directory, remote lock only a per-OS lock command,
/// see [`crate::config::Config::lock_command`]), so their bits are
/// always advertised.
pub fn capability_bit() -> u8 {
    let mut capabilities = lan_mouse_proto::CAP_FILE_TRANSFER | lan_mouse_proto::CAP_REMOTE_LOCK;
    if SUPPORTED {
        capabilities |= lan_mouse_proto::CAP_CLIPBOARD;
    }
    capabilities
}

/// how often the watcher polls the OS clipboard for local changes
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Commands the service can send to the worker thread.
enum Command {
    /// read the current clipboard text
    Get(tokio::sync::oneshot::Sender<Option<String>>),
    /// write text to the clipboard
    Set(
        String,
        tokio::sync::oneshot::Sender<Result<(), ClipboardError>>,
    ),
}

/// A handle to the serialized clipboard worker thread.
#[derive(Clone)]
pub struct Clipboard {
    commands: std::sync::mpsc::Sender<Command>,
}

impl Clipboard {
    /// Spawn the worker thread. Returns the handle plus the stream of
    /// locally observed clipboard text changes.
    pub fn spawn() -> (Self, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let (commands, command_rx) = std::sync::mpsc::channel();
        let (changes, change_rx) = tokio::sync::mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("clipboard".to_owned())
            .spawn(move || worker(command_rx, changes))
            .expect("failed to spawn clipboard worker thread");
        (Self { commands }, change_rx)
    }

    /// Read the current clipboard text, if it holds text at all.
    pub async fn get(&self) -> Option<String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.commands.send(Command::Get(tx)).is_err() {
            log::warn!("clipboard worker is gone, cannot read");
            return None;
        }
        rx.await.ok().flatten()
    }

    /// Write `text` to the OS clipboard. Because all access is
    /// serialized, no poll can interleave with this write.
    pub async fn set(&self, text: String) -> Result<(), ClipboardError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.commands.send(Command::Set(text, tx)).is_err() {
            return Err(ClipboardError::Access(
                "clipboard worker is gone".to_owned(),
            ));
        }
        rx.await.unwrap_or(Err(ClipboardError::Access(
            "clipboard worker dropped the reply".to_owned(),
        )))
    }
}

/// Worker loop: drain commands, then poll for local changes. The
/// `last` baseline is updated both by our own writes and by observed
/// changes, so the worker never reports the same content twice.
fn worker(
    commands: std::sync::mpsc::Receiver<Command>,
    changes: tokio::sync::mpsc::UnboundedSender<String>,
) {
    let mut backend = match platform::new_backend() {
        Ok(backend) => backend,
        Err(e) => {
            log::warn!("clipboard sync disabled: {e}");
            return;
        }
    };
    // baseline: never announce the clipboard content that already
    // exists at startup — only subsequent changes are synced
    let mut last = backend.get_text();
    loop {
        match commands.recv_timeout(POLL_INTERVAL) {
            Ok(Command::Get(tx)) => {
                let _ = tx.send(backend.get_text());
            }
            Ok(Command::Set(text, tx)) => {
                let result = backend.set_text(&text);
                // our own successful write must never be reported as a
                // local change (echo suppression at the source)
                if result.is_ok() {
                    last = Some(text);
                }
                let _ = tx.send(result);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // the service dropped the handle
                break;
            }
        }
        if let Some(text) = backend.get_text() {
            if last.as_deref() != Some(text.as_str()) {
                log::debug!("local clipboard changed ({} bytes)", text.len());
                last = Some(text.clone());
                if changes.send(text).is_err() {
                    // the service is gone
                    break;
                }
            }
        }
    }
}

/// Platform backend: blocking reads and writes, always called from the
/// single worker thread.
trait Backend {
    /// current clipboard text, or `None` when the clipboard holds no
    /// text or the access failed transiently (the next poll retries)
    fn get_text(&mut self) -> Option<String>;
    /// put text on the clipboard
    fn set_text(&mut self, text: &str) -> Result<(), ClipboardError>;
}

#[cfg(windows)]
mod platform {
    use super::*;

    struct WindowsClipboard;

    pub fn new_backend() -> Result<Box<dyn Backend>, ClipboardError> {
        Ok(Box::new(WindowsClipboard))
    }

    impl Backend for WindowsClipboard {
        fn get_text(&mut self) -> Option<String> {
            use clipboard_win::formats;
            use clipboard_win::{get_clipboard_string, is_format_avail};
            if !is_format_avail(formats::Unicode.into()) {
                // clipboard holds no text (may hold files or an image)
                return None;
            }
            // transient open failures (another application holds the
            // clipboard open) are mapped to None; the next poll retries
            get_clipboard_string().ok()
        }

        fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
            use clipboard_win::set_clipboard_string;
            set_clipboard_string(text).map_err(|e| ClipboardError::Access(e.to_string()))
        }
    }
}

#[cfg(x11_clipboard)]
mod platform {
    use super::*;

    struct X11Clipboard(x11_clipboard::Clipboard);

    /// per-poll timeout for the X11 selection round trip
    const LOAD_TIMEOUT: Duration = Duration::from_millis(300);

    pub fn new_backend() -> Result<Box<dyn Backend>, ClipboardError> {
        let clipboard =
            x11_clipboard::Clipboard::new().map_err(|e| ClipboardError::Access(e.to_string()))?;
        Ok(Box::new(X11Clipboard(clipboard)))
    }

    impl Backend for X11Clipboard {
        fn get_text(&mut self) -> Option<String> {
            let clipboard = &self.0;
            let bytes = clipboard
                .load(
                    clipboard.setter.atoms.clipboard,
                    clipboard.setter.atoms.utf8_string,
                    clipboard.setter.atoms.property,
                    LOAD_TIMEOUT,
                )
                .ok()?;
            // whole-clipboard UTF-8 validation, never per-chunk
            String::from_utf8(bytes).ok()
        }

        fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
            let clipboard = &self.0;
            clipboard
                .store(
                    clipboard.setter.atoms.clipboard,
                    clipboard.setter.atoms.utf8_string,
                    text.as_bytes().to_vec(),
                )
                .map_err(|e| ClipboardError::Access(e.to_string()))
        }
    }
}

#[cfg(not(any(windows, x11_clipboard)))]
mod platform {
    use super::*;

    pub fn new_backend() -> Result<Box<dyn Backend>, ClipboardError> {
        Err(ClipboardError::Unsupported)
    }
}
