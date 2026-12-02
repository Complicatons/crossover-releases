use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    mem::swap,
    task::{Poll, ready},
};

use async_trait::async_trait;
use futures::StreamExt;
use futures_core::Stream;

use input_event::{Event, KeyboardEvent, scancode};

pub use error::{CaptureCreationError, CaptureError, InputCaptureError};

pub mod error;

/// edge hysteresis for barrier activation (upstream ledger item 2)
pub mod edge;

#[cfg(libei)]
mod libei;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(layer_shell)]
mod layer_shell;

#[cfg(windows)]
mod windows;

#[cfg(x11)]
mod x11;

/// fallback input capture (does not produce events)
mod dummy;

pub type CaptureHandle = u64;

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum CaptureEvent {
    /// capture on this capture handle is now active
    Begin,
    /// input event coming from capture handle
    Input(Event),
    /// the backend released capture on its own (grab lost to another
    /// client, e.g. the lock screen, or a fatal backend condition).
    /// The consumer must run its full release flow so the peer is
    /// notified; backends that emit this keep their internal state in
    /// sync instead of desyncing from the consumer.
    End,
    /// a backend condition that is not an input event and not a
    /// release — surfaced to the consumer as-is (secure-desktop
    /// blindness, display topology changes)
    Notice(BackendNotice),
}

/// A non-input backend notice (upstream ledger items 6 and 9).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BackendNotice {
    /// the secure desktop is active (UAC prompt / Windows lock screen):
    /// a user-privilege daemon cannot send input there. The consumer
    /// must surface this loudly instead of leaving the user in silent
    /// blindness.
    SecureDesktop,
    /// the display topology changed; the fields are the new
    /// virtual-screen shape in physical pixels (re-queried at change
    /// time — never stale cached geometry)
    DisplayChanged { width: u32, height: u32 },
}

impl Display for CaptureEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureEvent::Begin => write!(f, "begin capture"),
            CaptureEvent::Input(e) => write!(f, "{e}"),
            CaptureEvent::End => write!(f, "capture ended"),
            CaptureEvent::Notice(BackendNotice::SecureDesktop) => {
                write!(f, "secure desktop active (UAC)")
            }
            CaptureEvent::Notice(BackendNotice::DisplayChanged { width, height }) => {
                write!(f, "display changed: {width}x{height}")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Self::Right,
            Position::Right => Self::Left,
            Position::Top => Self::Bottom,
            Position::Bottom => Self::Top,
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    #[cfg(libei)]
    InputCapturePortal,
    #[cfg(layer_shell)]
    LayerShell,
    #[cfg(x11)]
    X11,
    #[cfg(windows)]
    Windows,
    #[cfg(target_os = "macos")]
    MacOs,
    Dummy,
}

impl Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei)]
            Backend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell)]
            Backend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11)]
            Backend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            Backend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            Backend::MacOs => write!(f, "MacOS"),
            Backend::Dummy => write!(f, "dummy"),
        }
    }
}

/// How long a capture session may see zero physical input before the
/// backend releases it PRE-EMPTIVELY (N1, chaos-sweep on-device
/// evidence): a locker whose grab path contends with the active
/// capture grab can wedge indefinitely (xfce4-screensaver hung 30 s+
/// behind the XI device grab, and one of two runs never completed the
/// pending lock even after release). Releasing while the controller
/// user is away — which is precisely when the auto-lock fires — means
/// the locker's grab never contends with ours. Post-hoc detection
/// cannot be done pre-wedge here: logind's `Lock` signal and DBus
/// method-call eavesdropping are unprivileged-observable on Kali
/// (BecomeMonitor denied), and the wedged locker answers no queries.
/// The session re-arms on the next edge cross.
pub const CONTROLLER_IDLE_RELEASE: std::time::Duration = std::time::Duration::from_secs(60);

/// Pure pre-emptive idle-release decision (N1): a capture session that
/// has seen no physical input for [`CONTROLLER_IDLE_RELEASE`] is
/// released so the screensaver's lock grab never contends with ours.
/// Free function so both backends share one tested rule.
pub fn controller_idle_release_due(
    last_input: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    match last_input {
        Some(t) => now.duration_since(t) >= CONTROLLER_IDLE_RELEASE,
        // no input ever observed in this backend: the session may have
        // been activated without a single event (e.g. right at spawn);
        // treat spawn time as "just used" by requiring input evidence
        None => false,
    }
}

/// Capture-side auto-repeat debounce (upstream-bug-ledger item 1):
/// an OS auto-repeat shows up as N duplicate key-downs for a key that
/// is already tracked as pressed. Only the first press is forwarded —
/// the receiving peer's input-emulation layer synthesizes its own
/// repeat locally, so forwarding N presses would flood the wire for
/// zero effect. Free function so the decision is directly unit-testable.
fn is_repeat_press(pressed_keys: &HashSet<scancode::Linux>, key: u32, state: u8) -> bool {
    let already_pressed = scancode::Linux::try_from(key)
        .ok()
        .is_some_and(|sc| pressed_keys.contains(&sc));
    state != 0 && already_pressed
}

pub struct InputCapture {
    /// capture backend
    capture: Box<dyn Capture>,
    /// keys pressed by active capture
    pressed_keys: HashSet<scancode::Linux>,
    /// map from position to ids
    position_map: HashMap<Position, Vec<CaptureHandle>>,
    /// map from id to position
    id_map: HashMap<CaptureHandle, Position>,
    /// pending events
    pending: VecDeque<(CaptureHandle, CaptureEvent)>,
}

impl InputCapture {
    /// create a new client with the given id
    pub async fn create(&mut self, id: CaptureHandle, pos: Position) -> Result<(), CaptureError> {
        assert!(!self.id_map.contains_key(&id));

        self.id_map.insert(id, pos);

        if let Some(v) = self.position_map.get_mut(&pos) {
            v.push(id);
            Ok(())
        } else {
            self.position_map.insert(pos, vec![id]);
            self.capture.create(pos).await
        }
    }

    /// destroy the client with the given id, if it exists
    pub async fn destroy(&mut self, id: CaptureHandle) -> Result<(), CaptureError> {
        let pos = self
            .id_map
            .remove(&id)
            .expect("no position for this handle");

        log::debug!("destroying capture {id} @ {pos}");
        let remaining = self.position_map.get_mut(&pos).expect("id vector");
        remaining.retain(|&i| i != id);

        log::debug!("remaining ids @ {pos}: {remaining:?}");
        if remaining.is_empty() {
            log::debug!("destroying capture @ {pos} - no remaining ids");
            self.position_map.remove(&pos);
            self.capture.destroy(pos).await?;
        }
        Ok(())
    }

    /// release mouse
    pub async fn release(&mut self) -> Result<(), CaptureError> {
        self.pressed_keys.clear();
        self.capture.release().await
    }

    /// N9 self-heal: re-assert every configured barrier at the BACKEND
    /// level. Only offered by backends whose `create` is idempotent
    /// (the windows hook's `CLIENTS` set insert, the X11
    /// `create_strip` early return); for those, re-sending is a no-op
    /// when healthy and a REPAIR when the backend lost the
    /// registration (chaos-sweep N9: capture silently stopped
    /// activating after rapid release cycling / a daemon restart,
    /// persisting until another deactivate/activate or a full daemon
    /// restart — hook state dead while the async side claimed
    /// everything active, confirmed live on-device on the merged
    /// build). Called periodically by the consumer so no restart is
    /// ever required.
    pub async fn reassert_barriers(&mut self) -> Result<(), CaptureError> {
        if !self.capture.self_healing_create() {
            return Ok(());
        }
        let positions: Vec<Position> = self.position_map.keys().copied().collect();
        for pos in positions {
            self.capture.create(pos).await?;
        }
        Ok(())
    }

    /// Drain and return every key the capture has forwarded as
    /// down-but-not-up. The caller is expected to synthesize key-up
    /// events to the remote peer for each — otherwise the peer
    /// retains phantom-held keys after capture is released. The
    /// canonical case is the release-bind chord
    /// (Ctrl+Shift+Alt+Meta): the down events were sent while
    /// capture was active, but the matching up events arrive after
    /// the local tap has flipped to passthrough and never reach
    /// the peer.
    pub fn take_pressed_keys(&mut self) -> HashSet<scancode::Linux> {
        std::mem::take(&mut self.pressed_keys)
    }

    /// destroy the input capture
    pub async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.capture.terminate().await
    }

    /// creates a new [`InputCapture`]
    pub async fn new(backend: Option<Backend>) -> Result<Self, CaptureCreationError> {
        let capture = create(backend).await?;
        Ok(Self {
            capture,
            id_map: Default::default(),
            pending: Default::default(),
            position_map: Default::default(),
            pressed_keys: HashSet::new(),
        })
    }

    /// check whether the given keys are pressed
    pub fn keys_pressed(&self, keys: &[scancode::Linux]) -> bool {
        keys.iter().all(|k| self.pressed_keys.contains(k))
    }

    /// Read-only view of every key currently held down on the active
    /// capture. The consumer needs the complete held set — not just a
    /// subset check — for chord decisions such as the Ctrl+Shift+L
    /// remote-lock chord, which must require that no other key is held.
    pub fn pressed_keys(&self) -> &HashSet<scancode::Linux> {
        &self.pressed_keys
    }

    fn update_pressed_keys(&mut self, key: u32, state: u8) {
        if let Ok(scancode) = scancode::Linux::try_from(key) {
            log::debug!("key: {key}, state: {state}, scancode: {scancode:?}");
            match state {
                1 => self.pressed_keys.insert(scancode),
                _ => self.pressed_keys.remove(&scancode),
            };
        }
    }

    /// Capture-side auto-repeat debounce (upstream-bug-ledger item 1).
    fn is_repeat_press(&self, key: u32, state: u8) -> bool {
        is_repeat_press(&self.pressed_keys, key, state)
    }
}

impl Stream for InputCapture {
    type Item = Result<(CaptureHandle, CaptureEvent), CaptureError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if let Some(e) = self.pending.pop_front() {
            return Poll::Ready(Some(Ok(e)));
        }

        // ready: poll the backend until an event that will actually be
        // forwarded arrives. Debounced auto-repeats are consumed here;
        // the loop (not a `Pending` return) keeps polling, because
        // returning `Pending` after consuming an event without polling
        // again would drop the registered waker and stall the stream.
        let (pos, event) = loop {
            let event = ready!(self.capture.poll_next_unpin(cx));

            // stream closed
            let Some(event) = event else {
                return Poll::Ready(None);
            };

            // error occurred
            let (pos, event) = match event {
                Ok(e) => e,
                Err(e) => return Poll::Ready(Some(Err(e))),
            };

            if let CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) =
                &event
            {
                if self.is_repeat_press(*key, *state) {
                    log::trace!("dropping auto-repeat for key {key}");
                    continue;
                }
            }

            break (pos, event);
        };

        // handle key presses
        if let CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })) = event {
            self.update_pressed_keys(key, state);
        }

        let len = self
            .position_map
            .get(&pos)
            .map(|ids| ids.len())
            .unwrap_or(0);

        match len {
            0 => Poll::Pending,
            1 => Poll::Ready(Some(Ok((
                self.position_map.get(&pos).expect("no id")[0],
                event,
            )))),
            _ => {
                let mut position_map = HashMap::new();
                swap(&mut self.position_map, &mut position_map);
                {
                    for &id in position_map.get(&pos).expect("position") {
                        self.pending.push_back((id, event));
                    }
                }
                swap(&mut self.position_map, &mut position_map);

                Poll::Ready(Some(Ok(self.pending.pop_front().expect("event"))))
            }
        }
    }
}

// The capture task is local. Wayland read guards must stay on its thread.
#[async_trait(?Send)]
trait Capture: Stream<Item = Result<(Position, CaptureEvent), CaptureError>> + Unpin {
    /// create a new client with the given id
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// destroy the client with the given id, if it exists
    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError>;

    /// release mouse
    async fn release(&mut self) -> Result<(), CaptureError>;

    /// destroy the input capture
    async fn terminate(&mut self) -> Result<(), CaptureError>;

    /// Whether `create` is idempotent for an already-registered
    /// position, i.e. a repeated create is a safe no-op that repairs a
    /// lost registration (the N9 self-heal). Only backends with a
    /// guarded registration path opt in.
    fn self_healing_create(&self) -> bool {
        false
    }
}

async fn create_backend(
    backend: Backend,
) -> Result<
    Box<dyn Capture<Item = Result<(Position, CaptureEvent), CaptureError>>>,
    CaptureCreationError,
> {
    match backend {
        #[cfg(libei)]
        Backend::InputCapturePortal => Ok(Box::new(libei::LibeiInputCapture::new().await?)),
        #[cfg(layer_shell)]
        Backend::LayerShell => Ok(Box::new(layer_shell::LayerShellInputCapture::new()?)),
        #[cfg(x11)]
        Backend::X11 => Ok(Box::new(x11::X11InputCapture::new()?)),
        #[cfg(windows)]
        Backend::Windows => Ok(Box::new(windows::WindowsInputCapture::new())),
        #[cfg(target_os = "macos")]
        Backend::MacOs => Ok(Box::new(macos::MacOSInputCapture::new().await?)),
        Backend::Dummy => Ok(Box::new(dummy::DummyInputCapture::new())),
    }
}

async fn create(
    backend: Option<Backend>,
) -> Result<
    Box<dyn Capture<Item = Result<(Position, CaptureEvent), CaptureError>>>,
    CaptureCreationError,
> {
    if let Some(backend) = backend {
        let b = create_backend(backend).await;
        if b.is_ok() {
            log::info!("using capture backend: {backend}");
        }
        return b;
    }

    for backend in [
        #[cfg(libei)]
        Backend::InputCapturePortal,
        #[cfg(layer_shell)]
        Backend::LayerShell,
        #[cfg(x11)]
        Backend::X11,
        #[cfg(windows)]
        Backend::Windows,
        #[cfg(target_os = "macos")]
        Backend::MacOs,
    ] {
        match create_backend(backend).await {
            Ok(b) => {
                log::info!("using capture backend: {backend}");
                return Ok(b);
            }
            Err(e) if e.cancelled_by_user() => return Err(e),
            Err(e) => log::warn!("{backend} input capture backend unavailable: {e}"),
        }
    }
    Err(CaptureCreationError::NoAvailableBackend)
}

/// The hard-coded PANIC RELEASE CHORD (upstream ledger item 3, IL
/// #1056 — users hard-rebooted because capture could not be released):
/// hold ALL FOUR left-hand release modifiers (Ctrl, Shift, Alt, Meta)
/// and press Escape. Backends detect the chord locally while the
/// capture grab is active — no protocol state, no async consumer, no
/// peer involved — unhook/ungrab unconditionally and exit the daemon
/// process. Pure so the composition is unit-tested.
pub fn panic_chord_held(pressed: &HashSet<scancode::Linux>) -> bool {
    use scancode::Linux as K;
    [
        K::KeyLeftCtrl,
        K::KeyLeftShift,
        K::KeyLeftAlt,
        K::KeyLeftMeta,
        K::KeyEsc,
    ]
    .iter()
    .all(|k| pressed.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(keys: &[scancode::Linux]) -> HashSet<scancode::Linux> {
        keys.iter().copied().collect()
    }

    /// N1: a session with no input for the idle threshold is released
    /// (pre-emptively, before the screensaver's lock grab contends).
    #[test]
    fn controller_idle_release_fires_at_threshold() {
        let t0 = std::time::Instant::now();
        // fresh session with input observed: not due
        assert!(!controller_idle_release_due(Some(t0), t0));
        // just under the threshold: not due
        assert!(!controller_idle_release_due(
            Some(t0),
            t0 + CONTROLLER_IDLE_RELEASE - std::time::Duration::from_millis(1)
        ));
        // at/over the threshold: due
        assert!(controller_idle_release_due(
            Some(t0),
            t0 + CONTROLLER_IDLE_RELEASE
        ));
        // no input evidence in this backend yet: never spuriously due
        assert!(!controller_idle_release_due(
            None,
            t0 + CONTROLLER_IDLE_RELEASE * 10
        ));
    }

    /// Auto-repeat debounce (ledger item 1): a key-down for a key that
    /// is already tracked as pressed is a repeat and must be dropped;
    /// everything else flows.
    #[test]
    fn auto_repeat_presses_are_debounced() {
        let pressed = held(&[scancode::Linux::KeyA]);
        let key_a = scancode::Linux::KeyA as u32;
        // repeat key-down: dropped
        assert!(is_repeat_press(&pressed, key_a, 1));
        // first press (not yet tracked): forwarded
        assert!(!is_repeat_press(&pressed, scancode::Linux::KeyB as u32, 1));
        // key-up of a held key is never a repeat (state 0)
        assert!(!is_repeat_press(&pressed, key_a, 0));
        // unmapped scancode can never be a repeat (never tracked)
        assert!(!is_repeat_press(&pressed, u32::MAX, 1));
    }

    /// The panic release chord requires all four release modifiers AND
    /// Escape (ledger item 3).
    #[test]
    fn panic_chord_needs_all_four_modifiers_plus_escape() {
        let full = held(&[
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyLeftAlt,
            scancode::Linux::KeyLeftMeta,
            scancode::Linux::KeyEsc,
        ]);
        assert!(panic_chord_held(&full));
        // any missing key disables the chord (no accidental exits)
        for drop_key in [
            scancode::Linux::KeyLeftCtrl,
            scancode::Linux::KeyLeftShift,
            scancode::Linux::KeyLeftAlt,
            scancode::Linux::KeyLeftMeta,
            scancode::Linux::KeyEsc,
        ] {
            let partial: HashSet<_> = full.difference(&held(&[drop_key])).copied().collect();
            assert!(
                !panic_chord_held(&partial),
                "missing {drop_key:?} must disable the chord"
            );
        }
        // extra keys do NOT block the escape hatch
        let mut noisy = full.clone();
        noisy.insert(scancode::Linux::KeyA);
        assert!(panic_chord_held(&noisy));
        // empty state never triggers
        assert!(!panic_chord_held(&HashSet::new()));
    }
}
