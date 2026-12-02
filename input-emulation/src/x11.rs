use async_trait::async_trait;
use std::ptr;
use x11::{
    xlib::{self, XCloseDisplay},
    xtest,
};

use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
};

use crate::error::EmulationError;

use super::{Emulation, EmulationHandle, error::X11EmulationCreationError};

/// One "click" of discrete scroll in the [`PointerEvent::AxisDiscrete120`]
/// convention (value is measured in 1/120ths of a click).
const SCROLL_CLICK: f64 = 120.0;

/// Discrete-scroll conversion for an X11 target (upstream ledger item
/// 8, wlroots #509 class): the wire protocol is DISCRETE — high-
/// resolution wheels arrive as many small `AxisDiscrete120` deltas,
/// not one click per notch. X button events are whole clicks only, so
/// the fractional deltas accumulate per axis and whole clicks are
/// emitted as they complete (sub-click remainders are retained, never
/// dropped — the scroll total stays exact). Pure for tests; `acc` is
/// the per-axis accumulator.
fn clicks_pending(acc: &mut f64, value: f64) -> i32 {
    *acc += value;
    let clicks = (*acc / SCROLL_CLICK).trunc() as i32;
    *acc -= f64::from(clicks) * SCROLL_CLICK;
    clicks
}

pub(crate) struct X11Emulation {
    display: *mut xlib::Display,
    /// per-axis fractional scroll accumulators (axis 0 = vertical,
    /// axis 1 = horizontal), see [`clicks_pending`]
    scroll_acc: [f64; 2],
}

unsafe impl Send for X11Emulation {}

impl X11Emulation {
    pub(crate) fn new() -> Result<Self, X11EmulationCreationError> {
        let display = unsafe {
            match xlib::XOpenDisplay(ptr::null()) {
                d if std::ptr::eq(d, ptr::null_mut::<xlib::Display>()) => {
                    Err(X11EmulationCreationError::OpenDisplay)
                }
                display => Ok(display),
            }
        }?;
        Ok(Self {
            display,
            scroll_acc: [0.0; 2],
        })
    }

    fn relative_motion(&self, dx: i32, dy: i32) {
        unsafe {
            xtest::XTestFakeRelativeMotionEvent(self.display, dx, dy, 0, 0);
        }
    }

    fn emulate_mouse_button(&self, button: u32, state: u32) {
        unsafe {
            let x11_button = match button {
                BTN_RIGHT => 3,
                BTN_MIDDLE => 2,
                BTN_BACK => 8,
                BTN_FORWARD => 9,
                BTN_LEFT => 1,
                _ => 1,
            };
            xtest::XTestFakeButtonEvent(self.display, x11_button, state as i32, 0);
        };
    }

    const SCROLL_UP: u32 = 4;
    const SCROLL_DOWN: u32 = 5;
    const SCROLL_LEFT: u32 = 6;
    const SCROLL_RIGHT: u32 = 7;

    fn emulate_scroll(&mut self, axis: u8, value: f64) {
        // Scroll SIGN convention (upstream ledger item 8, LM #513
        // inverted-horizontal-scroll class — audited and pinned):
        //
        //   wire:      NEGATIVE value = up / left
        //   Windows:   WM_MOUSEWHEEL up = +120 → wire -120 (negated at
        //              capture); WM_MOUSEHWHEEL right = +120 → wire +120
        //   X11 capture: button 4/5 (up/down) → wire -120/+120;
        //              button 6/7 (left/right) → wire -120/+120
        //   X11 target: value < 0 → button 4/6 (up/left),
        //              value > 0 → button 5/7 (down/right)
        //
        // Every hop cancels; the round trip is sign-true on both
        // platforms and cross-platform.
        let direction = match axis {
            1 => {
                if value < 0.0 {
                    Self::SCROLL_LEFT
                } else {
                    Self::SCROLL_RIGHT
                }
            }
            _ => {
                if value < 0.0 {
                    Self::SCROLL_UP
                } else {
                    Self::SCROLL_DOWN
                }
            }
        };
        let acc = &mut self.scroll_acc[(axis == 1) as usize];
        let clicks = clicks_pending(acc, value);

        unsafe {
            for _ in 0..clicks.unsigned_abs() {
                xtest::XTestFakeButtonEvent(self.display, direction, 1, 0);
                xtest::XTestFakeButtonEvent(self.display, direction, 0, 0);
            }
        }
    }

    #[allow(dead_code)]
    fn emulate_key(&self, key: u32, state: u8) {
        let key = key + 8; // xorg keycodes are shifted by 8
        unsafe {
            xtest::XTestFakeKeyEvent(self.display, key, state as i32, 0);
        }
    }
}

impl Drop for X11Emulation {
    fn drop(&mut self) {
        unsafe {
            XCloseDisplay(self.display);
        }
    }
}

#[async_trait]
impl Emulation for X11Emulation {
    async fn consume(&mut self, event: Event, _: EmulationHandle) -> Result<(), EmulationError> {
        match event {
            Event::Pointer(pointer_event) => match pointer_event {
                PointerEvent::Motion { time: _, dx, dy } => {
                    self.relative_motion(dx as i32, dy as i32);
                }
                PointerEvent::Button {
                    time: _,
                    button,
                    state,
                } => {
                    self.emulate_mouse_button(button, state);
                }
                PointerEvent::Axis {
                    time: _,
                    axis,
                    value,
                } => {
                    self.emulate_scroll(axis, value);
                }
                PointerEvent::AxisDiscrete120 { axis, value } => {
                    self.emulate_scroll(axis, value as f64);
                }
            },
            Event::Keyboard(KeyboardEvent::Key {
                time: _,
                key,
                state,
            }) => {
                self.emulate_key(key, state);
            }
            _ => {}
        }
        unsafe {
            xlib::XFlush(self.display);
        }
        // FIXME
        Ok(())
    }

    async fn create(&mut self, _: EmulationHandle) {
        // for our purposes it does not matter what client sent the event
    }

    async fn destroy(&mut self, _: EmulationHandle) {
        // for our purposes it does not matter what client sent the event
    }

    async fn terminate(&mut self) {
        /* nothing to do */
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// High-resolution wheels (ledger item 8): three sub-click deltas
    /// of a vertical high-res wheel accumulate to exactly one click;
    /// the remainder is retained, never dropped.
    #[test]
    fn sub_click_deltas_accumulate_to_whole_clicks() {
        let mut acc = 0.0;
        assert_eq!(clicks_pending(&mut acc, -40.0), 0);
        assert_eq!(clicks_pending(&mut acc, -40.0), 0);
        assert_eq!(clicks_pending(&mut acc, -40.0), -1);
        assert!(acc.abs() < 1e-9, "remainder must be empty, got {acc}");
    }

    /// A full click emits exactly one click; two clicks emit two.
    #[test]
    fn whole_clicks_pass_through() {
        let mut acc = 0.0;
        assert_eq!(clicks_pending(&mut acc, 120.0), 1);
        assert_eq!(clicks_pending(&mut acc, 240.0), 2);
    }

    /// Opposite directions cancel the retained remainder.
    #[test]
    fn opposite_scroll_cancels_remainder() {
        let mut acc = 0.0;
        assert_eq!(clicks_pending(&mut acc, 60.0), 0);
        assert_eq!(clicks_pending(&mut acc, -60.0), 0);
        assert!(acc.abs() < 1e-9);
    }

    /// Independent accumulators per axis: interleaved vertical and
    /// horizontal deltas never cross-contaminate.
    #[test]
    fn axes_accumulate_independently() {
        let mut v = 0.0;
        let mut h = 0.0;
        assert_eq!(clicks_pending(&mut v, 40.0), 0);
        assert_eq!(clicks_pending(&mut h, -40.0), 0);
        assert_eq!(clicks_pending(&mut v, 80.0), 1);
        assert_eq!(clicks_pending(&mut h, -80.0), -1);
        assert!(v.abs() < 1e-9 && h.abs() < 1e-9);
    }
}
