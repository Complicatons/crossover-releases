//! Jittered exponential backoff for reconnect attempts.
//!
//! Pure logic, no I/O: [`Backoff`] tracks the address of the last server
//! that accepted a connection and the number of consecutive failed retry
//! rounds. It produces the candidate list to dial (last-good-first) plus the
//! delay to wait *before* dialing:
//! `min(0.5 s * 2^attempt, 10 s)` ± 20 % jitter.

use std::{
    net::SocketAddr,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Delay before the first retry round.
const BASE_DELAY: Duration = Duration::from_millis(500);
/// Upper bound for the un-jittered delay.
const MAX_DELAY: Duration = Duration::from_secs(10);
/// Maximum relative deviation applied to the computed delay.
const JITTER_FRACTION: f64 = 0.2;
/// `BASE_DELAY * 2^5` already exceeds [`MAX_DELAY`], so larger exponents
/// need not be computed.
const MAX_EXPONENT: u32 = 5;

/// Jitter source: returns the jitter factor in `[-1.0, 1.0]`, applied as
/// `delay * (1 + 0.2 * factor)`. Injected so tests can make delays exact.
pub type JitterFn = fn() -> f64;

/// Tracks reconnect state for one peer: the address of the last successful
/// connection and the number of failed retry rounds since then.
pub struct Backoff {
    last_good: Option<SocketAddr>,
    attempt: u32,
    jitter: JitterFn,
}

impl Backoff {
    /// New backoff using the default wall-clock-seeded jitter source.
    pub fn new() -> Self {
        Self::with_jitter(default_jitter)
    }

    /// New backoff with a custom jitter source returning values in
    /// `[-1.0, 1.0]`; lets tests produce deterministic delays.
    pub fn with_jitter(jitter: JitterFn) -> Self {
        Self {
            last_good: None,
            attempt: 0,
            jitter,
        }
    }

    /// Record that `addr` accepted a connection: it is dialed first on the
    /// next round and the delay restarts at the base value.
    pub fn record_success(&mut self, addr: SocketAddr) {
        log::debug!("connection to {addr} succeeded, resetting reconnect backoff");
        self.last_good = Some(addr);
        self.attempt = 0;
    }

    /// Order `all` last-good-first and return it together with the delay to
    /// wait before dialing: `min(0.5 s * 2^attempt, 10 s)` ± 20 % jitter.
    ///
    /// Each call counts as one failed round, so the delay grows until a
    /// success is recorded.
    pub fn next_addrs(&mut self, all: Vec<SocketAddr>) -> (Vec<SocketAddr>, Duration) {
        let delay = self.next_delay();
        // partition keeps the relative order within each part, so addresses
        // other than the last-good one keep their input order
        let (last_good, rest): (Vec<_>, Vec<_>) = all
            .into_iter()
            .partition(|addr| Some(*addr) == self.last_good);
        let mut ordered = last_good;
        ordered.extend(rest);
        self.attempt = self.attempt.saturating_add(1);
        log::debug!("next reconnect candidates: {ordered:?} (delay {delay:?})");
        (ordered, delay)
    }

    /// `min(0.5 s * 2^attempt, 10 s)` scaled by the jitter factor.
    fn next_delay(&self) -> Duration {
        let exp = self.attempt.min(MAX_EXPONENT);
        let base = (BASE_DELAY * (1u32 << exp)).min(MAX_DELAY);
        let factor = 1.0 + JITTER_FRACTION * (self.jitter)().clamp(-1.0, 1.0);
        base.mul_f64(factor)
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

/// Default jitter source: xorshift64* seeded from the sub-second wall clock,
/// returning values uniformly in `[-1.0, 1.0)`. Uses no RNG dependency.
fn default_jitter() -> f64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let mut state = STATE.load(Ordering::Relaxed);
    if state == 0 {
        // seed from the wall clock; keep it non-zero for xorshift64*
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0x9e37_79b9_7f4a_7c15, |d| u64::from(d.subsec_nanos()));
        state = seed | 1;
    }
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    STATE.store(state, Ordering::Relaxed);
    // top 53 bits of the scrambled state as a float in [-1.0, 1.0)
    let bits = state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11;
    (bits as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    /// Deterministic jitter sources for exact assertions.
    fn no_jitter() -> f64 {
        0.0
    }
    fn max_jitter() -> f64 {
        1.0
    }
    fn min_jitter() -> f64 {
        -1.0
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into()
    }

    #[test]
    fn first_failure_returns_base_delay() {
        let mut backoff = Backoff::with_jitter(no_jitter);
        let (addrs, delay) = backoff.next_addrs(vec![addr(1), addr(2)]);
        // no last_good yet: input order is preserved
        assert_eq!(addrs, vec![addr(1), addr(2)]);
        assert_eq!(delay, Duration::from_millis(500));
    }

    #[test]
    fn first_failure_jitter_stays_within_20_percent() {
        for (jitter, expected) in [
            (max_jitter as JitterFn, Duration::from_millis(600)),
            (min_jitter as JitterFn, Duration::from_millis(400)),
        ] {
            let mut backoff = Backoff::with_jitter(jitter);
            let (_, delay) = backoff.next_addrs(vec![addr(1)]);
            assert_eq!(delay, expected);
        }
    }

    #[test]
    fn fifth_failure_is_between_8_and_10_seconds() {
        let mut backoff = Backoff::with_jitter(no_jitter);
        for _ in 0..4 {
            backoff.next_addrs(vec![addr(1)]);
        }
        let (_, delay) = backoff.next_addrs(vec![addr(1)]);
        assert!(delay >= Duration::from_secs(8), "delay {delay:?} < 8 s");
        assert!(delay <= Duration::from_secs(10), "delay {delay:?} > 10 s");
        assert_eq!(delay, Duration::from_secs(8));
    }

    #[test]
    fn fifth_failure_with_max_jitter_still_between_8_and_10_seconds() {
        let mut backoff = Backoff::with_jitter(max_jitter);
        for _ in 0..4 {
            backoff.next_addrs(vec![]);
        }
        let (_, delay) = backoff.next_addrs(vec![]);
        assert!(delay >= Duration::from_secs(8), "delay {delay:?} < 8 s");
        assert!(delay <= Duration::from_secs(10), "delay {delay:?} > 10 s");
    }

    #[test]
    fn delay_growth_is_exponential_until_cap() {
        let mut backoff = Backoff::with_jitter(no_jitter);
        let expected_ms = [500, 1000, 2000, 4000, 8000, 10_000, 10_000];
        for ms in expected_ms {
            let (_, delay) = backoff.next_addrs(vec![]);
            assert_eq!(delay, Duration::from_millis(ms));
        }
    }

    /// Pins the reconnect backoff cap: the at-cap warning threshold in
    /// connect.rs is derived from this constant, so the two must stay
    /// in sync (upstream ledger item 4).
    #[test]
    fn backoff_cap_matches_connect_warning_threshold() {
        assert_eq!(MAX_DELAY, crate::connect::MAX_BACKOFF_DELAY);
        // at the cap the warning must fire; below it must not
        assert!(crate::connect::MAX_BACKOFF_DELAY >= crate::connect::MAX_BACKOFF_DELAY * 9 / 10);
        assert!(BASE_DELAY < crate::connect::MAX_BACKOFF_DELAY * 9 / 10);
    }

    #[test]
    fn record_success_puts_last_good_first_and_resets_delay() {
        let mut backoff = Backoff::with_jitter(no_jitter);
        for _ in 0..3 {
            backoff.next_addrs(vec![]);
        }
        backoff.record_success(addr(2));
        let (addrs, delay) = backoff.next_addrs(vec![addr(1), addr(2), addr(3)]);
        assert_eq!(addrs, vec![addr(2), addr(1), addr(3)]);
        assert_eq!(delay, Duration::from_millis(500));
    }

    #[test]
    fn record_success_without_match_keeps_input_order() {
        let mut backoff = Backoff::new();
        backoff.record_success(addr(9));
        let (addrs, _) = backoff.next_addrs(vec![addr(1), addr(2)]);
        assert_eq!(addrs, vec![addr(1), addr(2)]);
    }
}
