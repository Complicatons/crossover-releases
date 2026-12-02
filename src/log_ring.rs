//! Bounded daemon log sink (upstream-bug-ledger item 10, Input Leap's
//! reconnect-storm log leak): the daemon logs through `env_logger`
//! into a writer that passes every record through to stderr while
//! keeping the most recent [`LogRing::capacity`] lines in memory.
//!
//! A reconnect storm (or any noisy failure mode) must not grow the
//! daemon's RAM without bound: old lines are evicted FIFO, so the ring
//! holds a fixed number of [`String`]s at most. The retained tail is
//! exposed through [`LogRing::snapshot`] for support dumps (a future
//! CLI subcommand can print it; v1 only guarantees the bounding).

use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

/// Default capacity in lines (Input Leap capped its in-memory log at
/// 10k lines; the same bound here).
pub const DEFAULT_LOG_RING_LINES: usize = 10_000;

/// A line-capped in-memory ring of log records.
#[derive(Debug)]
pub struct LogRing {
    inner: Mutex<Ring>,
}

#[derive(Debug)]
struct Ring {
    lines: VecDeque<String>,
    capacity: usize,
    /// total lines ever written (diagnostic)
    written: u64,
}

impl LogRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Ring {
                lines: VecDeque::with_capacity(capacity.min(4096)),
                capacity: capacity.max(1),
                written: 0,
            }),
        }
    }

    /// Append one line, evicting the oldest line when full.
    fn push(&self, line: String) {
        let mut ring = match self.inner.lock() {
            Ok(ring) => ring,
            // a poisoned lock (a formatting panic) must never kill the
            // logging path: recover the (possibly truncated) state
            Err(poisoned) => poisoned.into_inner(),
        };
        if ring.lines.len() >= ring.capacity {
            ring.lines.pop_front();
        }
        ring.lines.push_back(line);
        ring.written = ring.written.saturating_add(1);
    }

    /// The retained tail, oldest first. Empty when nothing was logged.
    pub fn snapshot(&self) -> Vec<String> {
        match self.inner.lock() {
            Ok(ring) => ring.lines.iter().cloned().collect(),
            Err(poisoned) => poisoned.into_inner().lines.iter().cloned().collect(),
        }
    }

    /// Total lines ever written (diagnostic for support dumps).
    pub fn total_written(&self) -> u64 {
        match self.inner.lock() {
            Ok(ring) => ring.written,
            Err(poisoned) => poisoned.into_inner().written,
        }
    }
}

/// A `std::io::Write` adapter that forwards everything to stderr and
/// additionally retains the last [`DEFAULT_LOG_RING_LINES`] lines.
///
/// `env_logger` may call `write` once per record with an incomplete
/// line; lines are accumulated until a newline and pushed to the ring
/// whole, so a snapshot never contains torn records.
pub struct RingWriter {
    ring: Arc<LogRing>,
    partial: Mutex<Vec<u8>>,
}

impl RingWriter {
    /// Build the shared ring and its writer. The returned [`Arc`] is
    /// the handle for later support dumps.
    pub fn install() -> (Self, Arc<LogRing>) {
        let ring = Arc::new(LogRing::new(DEFAULT_LOG_RING_LINES));
        (
            Self {
                ring: Arc::clone(&ring),
                partial: Mutex::new(Vec::new()),
            },
            ring,
        )
    }
}

impl Write for RingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // stderr first: the console output is never delayed by the ring
        //
        // N5 note (chaos-sweep watch-item): this write BLOCKS when the
        // stderr target is slow (the sweep hit a ~14 s full-daemon
        // stall with stderr redirected through a PowerShell pipe —
        // every write from every thread serializes behind the blocked
        // write). The RELEASE daemon never redirects stderr (windowless
        // daemon, hidden stderr handle), so this is only a hazard for
        // service wrappers that pipe stderr. If a wrapper ever needs
        // it, make this write non-blocking (spawn a dedicated writer
        // thread draining a channel; the ring keeps the records).
        let _ = std::io::stderr().write_all(buf);
        let mut partial = match self.partial.lock() {
            Ok(p) => p,
            Err(poisoned) => poisoned.into_inner(),
        };
        partial.extend_from_slice(buf);
        // push complete lines into the ring
        while let Some(pos) = partial.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = partial.drain(..=pos).collect();
            // strip the trailing newline
            line.pop();
            let line = String::from_utf8_lossy(&line).into_owned();
            self.ring.push(line);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ledger item 10: the ring is bounded — writes far beyond the
    /// capacity evict the oldest lines, memory stays capped.
    #[test]
    fn ring_is_bounded_with_fifo_eviction() {
        let ring = LogRing::new(3);
        for i in 0..10 {
            ring.push(format!("line {i}"));
        }
        let snapshot = ring.snapshot();
        assert_eq!(snapshot.len(), 3);
        // the newest lines survived, the oldest were evicted
        assert_eq!(snapshot[0], "line 7");
        assert_eq!(snapshot[2], "line 9");
        // the total count is retained as a diagnostic
        assert_eq!(ring.total_written(), 10);
    }

    /// The writer keeps whole lines: bytes arriving split across
    /// multiple `write` calls (env_logger does this) are joined until
    /// a newline before entering the ring.
    #[test]
    fn torn_writes_are_joined_into_whole_lines() {
        let (mut writer, ring) = RingWriter::install();
        for (i, chunk) in ["hel", "lo w", "orld\n", "next line\n"].iter().enumerate() {
            let _ = writer.write_all(chunk.as_bytes());
            let _ = i;
        }
        let snapshot = ring.snapshot();
        assert_eq!(snapshot, vec!["hello world", "next line"]);
    }

    /// The ring survives a panic inside the formatting path: the lock
    /// is poisoned, the logging path must keep working.
    #[test]
    fn poisoned_lock_does_not_kill_logging() {
        let ring = LogRing::new(4);
        ring.push("before".to_owned());
        // poison the lock
        let _ = {
            let guard = ring.inner.lock().unwrap();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = guard;
                panic!("poison");
            }))
        };
        ring.push("after".to_owned());
        let snapshot = ring.snapshot();
        assert!(snapshot.contains(&"after".to_owned()));
    }
}
