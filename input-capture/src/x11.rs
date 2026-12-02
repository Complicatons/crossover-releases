use std::pin::Pin;
use std::task::{Context, Poll, ready};

use async_trait::async_trait;
use futures::Stream;
use tokio::sync::mpsc::{Receiver, channel};

use event_thread::EventThread;

use super::{Capture, CaptureError, CaptureEvent, Position, error::X11InputCaptureCreationError};

mod event_thread;

pub struct X11InputCapture {
    event_rx: Receiver<(Position, CaptureEvent)>,
    thread: EventThread,
}

impl X11InputCapture {
    pub fn new() -> std::result::Result<Self, X11InputCaptureCreationError> {
        /* generous capacity: the X event thread never blocks on the
        consumer, so the channel (plus the thread's pending buffer) must
        absorb bursts of fast input instead of dropping them */
        let (event_tx, event_rx) = channel(event_thread::EVENT_CHANNEL_CAPACITY);
        let thread = EventThread::new(event_tx)?;
        Ok(Self { event_rx, thread })
    }
}

#[async_trait(?Send)]
impl Capture for X11InputCapture {
    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.thread.create(pos);
        Ok(())
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.thread.destroy(pos);
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        self.thread.release_capture();
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.thread.terminate();
        Ok(())
    }

    /// `create_strip` early-returns when the strip window already
    /// exists: a repeated create is a no-op when healthy and a repair
    /// when the event thread lost the strip (N9 self-heal).
    fn self_healing_create(&self) -> bool {
        true
    }
}

impl Stream for X11InputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match ready!(self.event_rx.poll_recv(cx)) {
            None => Poll::Ready(None),
            Some(e) => Poll::Ready(Some(Ok(e))),
        }
    }
}

/// A rectangle in screen coordinates, used to describe barrier strips.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Geometry of the barrier strip for `pos` on a screen of the given size.
///
/// The strip is 1 px thick and runs along the full OUTER edge of the
/// screen: the cursor must cross into it (i.e. reach the outermost pixel
/// column/row) to activate capture for the client at `pos`. Mirrors the
/// semantics of the windows backend's per-display boundary check.
///
/// Pure function — must not call into X.
pub(crate) fn barrier_rect(width: u32, height: u32, pos: Position) -> Rect {
    let (width, height) = (width.max(1) as i32, height.max(1) as i32);
    match pos {
        Position::Left => Rect {
            x: 0,
            y: 0,
            width: 1,
            height: height as u32,
        },
        Position::Right => Rect {
            x: width - 1,
            y: 0,
            width: 1,
            height: height as u32,
        },
        Position::Top => Rect {
            x: 0,
            y: 0,
            width: width as u32,
            height: 1,
        },
        Position::Bottom => Rect {
            x: 0,
            y: height - 1,
            width: width as u32,
            height: 1,
        },
    }
}

/// Map an X keycode to the corresponding Linux evdev scancode.
///
/// Xorg keycodes are evdev scancodes shifted by 8 (keycode 9 = Esc =
/// scancode 1), the same offset `input-emulation/src/x11.rs` applies in
/// the reverse direction. Keycodes below 9 are not valid keys.
///
/// Pure function — must not call into X.
pub(crate) fn x_keycode_to_linux(keycode: u32) -> Option<u32> {
    if !(9..=255).contains(&keycode) {
        return None;
    }
    Some(keycode - 8)
}

/// Map an X pointer button number to the evdev button constant used by
/// [`input_event::Event`]. Wheel "buttons" (4..=7) are not real buttons —
/// they are mapped to axis events by [`x_button_to_wheel`].
///
/// Pure function — must not call into X.
pub(crate) fn x_button_to_button(button: u32) -> Option<u32> {
    match button {
        1 => Some(input_event::BTN_LEFT),
        2 => Some(input_event::BTN_MIDDLE),
        3 => Some(input_event::BTN_RIGHT),
        8 => Some(input_event::BTN_BACK),
        9 => Some(input_event::BTN_FORWARD),
        _ => None,
    }
}

/// Map an X wheel button to a discrete scroll event `(axis, value)`.
///
/// X reports wheel movement as button 4/5 (vertical) and 6/7 (horizontal)
/// press/release pairs; a single click is 120 in the
/// [`input_event::PointerEvent::AxisDiscrete120`] convention. The sign
/// follows the rest of the codebase: a NEGATIVE value means "scroll
/// up"/"scroll left" (see `input-emulation/src/x11.rs::emulate_scroll`,
/// which maps `value < 0` to scroll button 4/6, and the windows backend,
/// which negates `WM_MOUSEWHEEL`).
///
/// Pure function — must not call into X.
pub(crate) fn x_button_to_wheel(button: u32) -> Option<(u8, i32)> {
    match button {
        4 => Some((0, -120)),
        5 => Some((0, 120)),
        6 => Some((1, -120)),
        7 => Some((1, 120)),
        _ => None,
    }
}

/// Extract the relative motion delta `(dx, dy)` from an XI2 raw event's
/// valuator data. `mask`/`raw_values` are the `XIValuatorState` mask and
/// the `XIRawEvent::raw_values` array (one entry per possible valuator
/// index, indexed by valuator number — the layout libXi produces for
/// cookie event data). Valuator 0 is x, valuator 1 is y; a valuator that
/// is not reported contributes 0.
///
/// Pure function — must not call into X.
pub(crate) fn extract_raw_delta(mask: &[u8], raw_values: &[f64]) -> (f64, f64) {
    let n = mask.len() * 8;
    let value = |i: usize| -> f64 {
        if i >= n || i >= raw_values.len() {
            return 0.0;
        }
        if x11::xinput2::XIMaskIsSet(mask, i as i32) {
            raw_values[i]
        } else {
            0.0
        }
    };
    (value(0), value(1))
}

/// Target position for the 1 px inward cursor nudge after releasing a
/// capture at `pos` on a screen of the given size. The nudge moves the
/// cursor off the barrier strip so the next deliberate edge crossing —
/// not the release itself — re-activates capture.
///
/// Pure function — must not call into X.
pub(crate) fn nudge_inward(pos: Position, width: i32, height: i32, x: i32, y: i32) -> (i32, i32) {
    match pos {
        Position::Left => (1, y),
        Position::Right => ((width - 2).max(0), y),
        Position::Top => (x, 1),
        Position::Bottom => (x, (height - 2).max(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use input_event::{Event, PointerEvent};

    /// screen 1920x1080, one display, a client at the Right edge gets a
    /// barrier covering the right edge, full height, 1 px thick
    #[test]
    fn barrier_right_edge_full_height_1px() {
        let r = barrier_rect(1920, 1080, Position::Right);
        assert_eq!(
            r,
            Rect {
                x: 1919,
                y: 0,
                width: 1,
                height: 1080
            }
        );
    }

    #[test]
    fn barrier_left_edge() {
        let r = barrier_rect(1920, 1080, Position::Left);
        assert_eq!(
            r,
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1080
            }
        );
    }

    #[test]
    fn barrier_top_edge() {
        let r = barrier_rect(1920, 1080, Position::Top);
        assert_eq!(
            r,
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1
            }
        );
    }

    #[test]
    fn barrier_bottom_edge() {
        let r = barrier_rect(1920, 1080, Position::Bottom);
        assert_eq!(
            r,
            Rect {
                x: 0,
                y: 1079,
                width: 1920,
                height: 1
            }
        );
    }

    #[test]
    fn barrier_small_screen() {
        let r = barrier_rect(1, 1, Position::Right);
        assert_eq!(
            r,
            Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1
            }
        );
    }

    /// X keycode 9 (Esc) maps to evdev scancode 1; the offset is -8.
    #[test]
    fn keycode_offset_is_minus_8() {
        assert_eq!(x_keycode_to_linux(9), Some(1)); // Esc
        assert_eq!(x_keycode_to_linux(38), Some(30)); // a
        assert_eq!(x_keycode_to_linux(52), Some(44)); // z
    }

    #[test]
    fn keycode_out_of_range_rejected() {
        assert_eq!(x_keycode_to_linux(0), None);
        assert_eq!(x_keycode_to_linux(8), None);
        assert_eq!(x_keycode_to_linux(256), None);
    }

    #[test]
    fn button_mapping() {
        assert_eq!(x_button_to_button(1), Some(input_event::BTN_LEFT));
        assert_eq!(x_button_to_button(2), Some(input_event::BTN_MIDDLE));
        assert_eq!(x_button_to_button(3), Some(input_event::BTN_RIGHT));
        assert_eq!(x_button_to_button(8), Some(input_event::BTN_BACK));
        assert_eq!(x_button_to_button(9), Some(input_event::BTN_FORWARD));
        // wheel buttons are not buttons
        assert_eq!(x_button_to_button(4), None);
        assert_eq!(x_button_to_button(7), None);
        assert_eq!(x_button_to_button(10), None);
    }

    #[test]
    fn wheel_mapping() {
        // negative value = up/left, matching emulate_scroll in input-emulation
        assert_eq!(x_button_to_wheel(4), Some((0, -120)));
        assert_eq!(x_button_to_wheel(5), Some((0, 120)));
        assert_eq!(x_button_to_wheel(6), Some((1, -120)));
        assert_eq!(x_button_to_wheel(7), Some((1, 120)));
        assert_eq!(x_button_to_wheel(1), None);
        assert_eq!(x_button_to_wheel(8), None);
    }

    /// Both valuators present: raw x/y deltas pass through.
    #[test]
    fn raw_delta_both_valuators() {
        let mask = [0b11];
        let raw = [3.0, -2.5];
        assert_eq!(extract_raw_delta(&mask, &raw), (3.0, -2.5));
    }

    /// Only the y valuator is present: x contributes 0.
    #[test]
    fn raw_delta_single_valuator() {
        let mask = [0b10];
        let raw = [7.0, 4.0];
        assert_eq!(extract_raw_delta(&mask, &raw), (0.0, 4.0));
    }

    #[test]
    fn raw_delta_no_valuators() {
        assert_eq!(extract_raw_delta(&[], &[]), (0.0, 0.0));
        assert_eq!(extract_raw_delta(&[0], &[5.0]), (0.0, 0.0));
    }

    /// A shorter raw_values slice must not be read out of bounds.
    #[test]
    fn raw_delta_respects_raw_len() {
        let mask = [0b11];
        let raw = [1.0];
        assert_eq!(extract_raw_delta(&mask, &raw), (1.0, 0.0));
    }

    #[test]
    fn nudge_direction() {
        // nudge moves 1 px away from the barrier edge
        assert_eq!(
            nudge_inward(Position::Right, 1920, 1080, 1919, 500),
            (1918, 500)
        );
        assert_eq!(nudge_inward(Position::Left, 1920, 1080, 0, 500), (1, 500));
        assert_eq!(nudge_inward(Position::Top, 1920, 1080, 500, 0), (500, 1));
        assert_eq!(
            nudge_inward(Position::Bottom, 1920, 1080, 500, 1079),
            (500, 1078)
        );
    }

    #[test]
    fn nudge_on_tiny_screen() {
        // never produces a negative coordinate
        assert_eq!(nudge_inward(Position::Right, 1, 1, 0, 0), (0, 0));
        assert_eq!(nudge_inward(Position::Bottom, 1, 1, 0, 0), (0, 0));
    }

    /// Motion deltas coalesce (same as the windows backend's event
    /// buffering discipline).
    #[test]
    fn motion_events_coalesce() {
        let mut pending = std::collections::VecDeque::new();
        event_thread::coalesce_motion(
            &mut pending,
            Position::Right,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: 0,
                dx: 1.0,
                dy: 2.0,
            })),
        );
        event_thread::coalesce_motion(
            &mut pending,
            Position::Right,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: 0,
                dx: 3.0,
                dy: -1.0,
            })),
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending.pop_front(),
            Some((
                Position::Right,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                    time: 0,
                    dx: 4.0,
                    dy: 1.0,
                }))
            ))
        );
    }

    /// Non-motion events break the coalescing run.
    #[test]
    fn non_motion_breaks_coalescing() {
        let mut pending = std::collections::VecDeque::new();
        event_thread::coalesce_motion(
            &mut pending,
            Position::Right,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: 0,
                dx: 1.0,
                dy: 2.0,
            })),
        );
        event_thread::coalesce_motion(&mut pending, Position::Right, CaptureEvent::Begin);
        event_thread::coalesce_motion(
            &mut pending,
            Position::Right,
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: 0,
                dx: 3.0,
                dy: -1.0,
            })),
        );
        assert_eq!(pending.len(), 3);
    }
}
