//! Edge hysteresis for barrier activation (upstream-bug-ledger item 2,
//! LM #388 / Barrier #490 enter-leave storms).
//!
//! Pure time-based decision logic, no I/O, unit-tested:
//!
//! * **entry suppression** — a barrier trigger within
//!   [`ENTRY_SUPPRESSION`] of the last release (or of the last
//!   activation itself) is a crossing artifact of the grab/edge, not a
//!   human edge crossing; it must not activate a new capture session.
//!   This is the enter half of the ping-pong storm.
//! * **entry inset** — an activation must never live *at* the shared
//!   edge pixel: the backend warps the cursor [`INSET_PX`] pixels
//!   inward on entry (never to the screen center), keeping the session
//!   clear of the strip window and of compositor hot corners.
//! * **leave min-hold** — a leave arriving within [`MIN_HOLD`] of the
//!   entry is below human-possible intervals: it is the leave half of
//!   an enter/leave storm. Callers DEFER it (never drop it — a genuine
//!   release must not be lost), so a real pull-back is only delayed by
//!   at most [`MIN_HOLD`].

use std::time::{Duration, Instant};

/// suppression window after a release (or activation) during which a
/// barrier trigger is treated as an edge-crossing artifact
pub const ENTRY_SUPPRESSION: Duration = Duration::from_millis(250);

/// a leave within this window of the entry is below human-possible
/// intervals (the leave half of an enter/leave storm)
pub const MIN_HOLD: Duration = Duration::from_millis(250);

/// pixels the cursor is kept away from the shared screen edge at
/// entry — never at the edge, never at the screen center
pub const INSET_PX: i32 = 10;

/// Time-based edge-bounce guard for one capture backend.
///
/// Public so the shared consumer (the `crossover` service crate) and
/// the backends can share one definition of the hysteresis windows.
#[derive(Debug, Default)]
pub struct EdgeGuard {
    last_release: Option<Instant>,
    last_activation: Option<Instant>,
}

impl EdgeGuard {
    /// May a barrier trigger activate a capture session at `now`?
    /// Suppressed within [`ENTRY_SUPPRESSION`] of the last release or
    /// of the last activation (grab/edge crossing artifacts).
    pub fn can_activate(&self, now: Instant) -> bool {
        let suppressed_since =
            |t: Option<Instant>| t.is_some_and(|t| now.duration_since(t) < ENTRY_SUPPRESSION);
        !(suppressed_since(self.last_release) || suppressed_since(self.last_activation))
    }

    /// Record a session activation at `now`.
    pub fn note_activation(&mut self, now: Instant) {
        self.last_activation = Some(now);
    }

    /// Record a session release at `now`.
    pub fn note_release(&mut self, now: Instant) {
        self.last_release = Some(now);
    }

    /// How long a leave arriving at `now` must be DEFERRED to satisfy
    /// the min-hold (below-human-possible interval), or `None` when the
    /// leave is outside the min-hold window and may run immediately.
    /// Deferred — never dropped: a genuine release loses at most
    /// [`MIN_HOLD`], an enter/leave storm collapses instead of
    /// ping-ponging.
    pub fn leave_delay(&self, now: Instant) -> Option<Duration> {
        self.last_activation
            .map(|t| MIN_HOLD.saturating_sub(now.duration_since(t)))
            .filter(|d| !d.is_zero())
    }
}

/// Inset position for an entry at `(x, y)` on a screen of the given
/// size, for the barrier at `pos`: the point is kept [`INSET_PX`]
/// pixels away from the shared edge (never at the edge, never the
/// screen center — the point stays wherever the user entered, only
/// pushed off the edge when it is closer than [`INSET_PX`] to it),
/// clamped into the screen bounds.
///
/// Pure function — must not call into X or Win32.
pub fn entry_inset(pos: crate::Position, width: i32, height: i32, x: i32, y: i32) -> (i32, i32) {
    let (w, h) = (width.max(1), height.max(1));
    let (x, y) = (x.clamp(0, w - 1), y.clamp(0, h - 1));
    match pos {
        crate::Position::Left => (x.max(INSET_PX).min(w - 1), y),
        crate::Position::Right => (x.min(w - 1 - INSET_PX).max(0), y),
        crate::Position::Top => (x, y.max(INSET_PX).min(h - 1)),
        crate::Position::Bottom => (x, y.min(h - 1 - INSET_PX).max(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Position;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn activation_allowed_then_suppressed_after_release() {
        let mut guard = EdgeGuard::default();
        let t0 = Instant::now();
        // first entry: always allowed
        assert!(guard.can_activate(t0));
        guard.note_activation(t0);
        // re-trigger within the suppression window of the activation:
        // crossing artifact, suppressed
        assert!(!guard.can_activate(t0 + ms(100)));
        // a release re-arms the suppression window
        guard.note_release(t0 + ms(300));
        assert!(!guard.can_activate(t0 + ms(400)));
        // after the window has fully elapsed, activation is allowed again
        assert!(guard.can_activate(t0 + ms(300) + ENTRY_SUPPRESSION + ms(1)));
    }

    #[test]
    fn leave_within_min_hold_is_defered_never_dropped() {
        let mut guard = EdgeGuard::default();
        let t0 = Instant::now();
        guard.note_activation(t0);
        // 100 ms after entry: 150 ms remaining to hold
        assert_eq!(guard.leave_delay(t0 + ms(100)), Some(ms(150)));
        // exactly at the boundary: no deferral
        assert_eq!(guard.leave_delay(t0 + MIN_HOLD), None);
        // later: no deferral
        assert_eq!(guard.leave_delay(t0 + ms(1000)), None);
        // without an activation there is nothing to hold
        assert_eq!(EdgeGuard::default().leave_delay(t0), None);
    }

    #[test]
    fn leave_delay_is_zero_after_the_hold_elapsed() {
        let mut guard = EdgeGuard::default();
        let t0 = Instant::now();
        guard.note_activation(t0);
        guard.note_release(t0 + ms(500));
        // a leave long after the entry must not be deferred
        assert_eq!(guard.leave_delay(t0 + ms(5000)), None);
    }

    #[test]
    fn entry_inset_pushes_off_the_shared_edge() {
        // entering at the left edge x=0 on a 1920x1080 screen: kept
        // INSET_PX inward, y untouched
        assert_eq!(
            entry_inset(Position::Left, 1920, 1080, 0, 500),
            (INSET_PX, 500)
        );
        assert_eq!(
            entry_inset(Position::Right, 1920, 1080, 1919, 500),
            (1919 - INSET_PX, 500)
        );
        assert_eq!(
            entry_inset(Position::Top, 1920, 1080, 500, 0),
            (500, INSET_PX)
        );
        assert_eq!(
            entry_inset(Position::Bottom, 1920, 1080, 500, 1079),
            (500, 1079 - INSET_PX)
        );
    }

    #[test]
    fn entry_inset_keeps_points_already_inside() {
        // a point already more than INSET_PX away from the shared edge
        // is not moved
        assert_eq!(
            entry_inset(Position::Left, 1920, 1080, 500, 500),
            (500, 500)
        );
    }

    #[test]
    fn entry_inset_stays_in_bounds_on_tiny_screens() {
        // a screen smaller than the inset must clamp, never go negative
        let (x, y) = entry_inset(Position::Left, 5, 5, 0, 0);
        assert_eq!((x, y), (INSET_PX.min(4), 0));
        let (x, y) = entry_inset(Position::Bottom, 1, 1, 0, 0);
        assert_eq!((x, y), (0, 0));
    }

    #[test]
    fn entry_inset_is_not_the_screen_center() {
        // entry inset keeps the entered corner region, it never snaps
        // to the middle of the screen
        let (x, _) = entry_inset(Position::Left, 1920, 1080, 0, 0);
        assert_eq!(x, INSET_PX);
        assert_ne!(x, 1920 / 2);
    }
}
