//! Per-pool latency: connect round trip and share-submit response time.
//!
//! Two things are measured for every pool, Stratum V1 and V2 alike:
//!
//! - **connect**: the TCP connect to the pool (SYN to SYN-ACK, one network
//!   round trip, DNS excluded), plus a protocol handshake round trip
//!   (`mining.subscribe` on V1, the Noise NX exchange on V2).
//! - **share**: from writing a share to the socket to the pool's accept or
//!   reject answer for it. Kept over the last [`SHARE_WINDOW`] answers as
//!   last / average / 95th percentile.
//!
//! There is no periodic ping. Neither protocol has a keep-alive request a
//! pool must answer, and a fake request (for example re-sending
//! `mining.suggest_difficulty`) would add load and change pool state. Share
//! answers arrive several times a minute on both pools, so they already
//! give a live round-trip reading at no extra cost.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub use crate::api_client::types::PoolLatency;

/// Share answers kept for the rolling figures.
pub const SHARE_WINDOW: usize = 64;

/// A share with no answer after this long counts as "no reply".
pub const NO_REPLY_AFTER: Duration = Duration::from_secs(30);

/// Under this many milliseconds is green on the pool cards.
pub const GREEN_BELOW_MS: u32 = 100;
/// Up to this many milliseconds is amber; above it is red.
pub const AMBER_UP_TO_MS: u32 = 300;

/// Milliseconds in `d`, saturating, rounded to nearest.
pub fn millis(d: Duration) -> u32 {
    let us = d.as_micros();
    u32::try_from((us + 500) / 1000).unwrap_or(u32::MAX)
}

/// Colour band for a latency, as the pool cards show it.
pub fn grade(ms: Option<u32>) -> &'static str {
    match ms {
        Some(ms) if ms < GREEN_BELOW_MS => "green",
        Some(ms) if ms <= AMBER_UP_TO_MS => "amber",
        _ => "red",
    }
}

/// Rolling latency figures for one pool session.
#[derive(Debug, Default, Clone)]
pub struct LatencyTracker {
    connect_ms: Option<u32>,
    handshake_ms: Option<u32>,
    shares: VecDeque<u32>,
    no_reply: u64,
}

impl LatencyTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new connection: replaces the connect figures. Share history is
    /// kept, since it describes the same pool.
    pub fn record_connect(&mut self, connect_ms: Option<u32>, handshake_ms: Option<u32>) {
        if connect_ms.is_some() {
            self.connect_ms = connect_ms;
        }
        if handshake_ms.is_some() {
            self.handshake_ms = handshake_ms;
        }
    }

    pub fn record_share(&mut self, ms: u32) {
        if self.shares.len() == SHARE_WINDOW {
            self.shares.pop_front();
        }
        self.shares.push_back(ms);
    }

    pub fn record_no_reply(&mut self, count: u32) {
        self.no_reply = self.no_reply.saturating_add(u64::from(count));
    }

    pub fn snapshot(&self) -> PoolLatency {
        let n = self.shares.len();
        let (avg, p95) = if n == 0 {
            (None, None)
        } else {
            let sum: u64 = self.shares.iter().map(|&v| u64::from(v)).sum();
            let mut sorted: Vec<u32> = self.shares.iter().copied().collect();
            sorted.sort_unstable();
            // Nearest-rank percentile: the smallest value with at least 95 %
            // of the samples at or below it.
            let rank = (n * 95).div_ceil(100).max(1);
            (
                Some(((sum + n as u64 / 2) / n as u64) as u32),
                Some(sorted[rank - 1]),
            )
        };
        PoolLatency {
            connect: self.connect_ms,
            handshake: self.handshake_ms,
            share_last: self.shares.back().copied(),
            share_avg: avg,
            share_p95: p95,
            share_samples: n as u32,
            share_no_reply: self.no_reply,
        }
    }
}

/// Submit times of shares still waiting for an answer, by sequence number.
///
/// Stratum V2 answers shares asynchronously: `SubmitShares.Success` covers
/// every share up to `last_sequence_number` (a batch), and
/// `SubmitShares.Error` names one share. Sequence numbers rise by one per
/// submit on a connection and wrap at `u32::MAX`.
#[derive(Debug, Default)]
pub struct SubmitClock {
    pending: VecDeque<(u32, Instant)>,
}

/// Shares tracked at most. Older ones are dropped as "no reply".
const MAX_PENDING: usize = 512;

/// `a` is at or before `b` in wrapping sequence order.
fn seq_le(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < (1 << 31)
}

impl SubmitClock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// A share was written with sequence number `seq`. Returns how many
    /// tracked shares were dropped to make room (count them as no reply).
    pub fn submitted(&mut self, seq: u32, at: Instant) -> u32 {
        let mut dropped = 0;
        while self.pending.len() >= MAX_PENDING {
            self.pending.pop_front();
            dropped += 1;
        }
        self.pending.push_back((seq, at));
        dropped
    }

    /// The pool accepted every share up to `last_seq`. Returns each one's
    /// answer time, oldest first.
    pub fn acked_upto(&mut self, last_seq: u32, at: Instant) -> Vec<u32> {
        let mut out = Vec::new();
        while let Some(&(seq, sent)) = self.pending.front() {
            if !seq_le(seq, last_seq) {
                break;
            }
            self.pending.pop_front();
            out.push(millis(at.saturating_duration_since(sent)));
        }
        out
    }

    /// The pool rejected share `seq`. Returns its answer time if tracked.
    pub fn rejected(&mut self, seq: u32, at: Instant) -> Option<u32> {
        let i = self.pending.iter().position(|&(s, _)| s == seq)?;
        let (_, sent) = self.pending.remove(i)?;
        Some(millis(at.saturating_duration_since(sent)))
    }

    /// Drops shares unanswered for longer than `max_age`. Returns how many.
    pub fn expire(&mut self, at: Instant, max_age: Duration) -> u32 {
        let mut n = 0;
        while let Some(&(_, sent)) = self.pending.front() {
            if at.saturating_duration_since(sent) <= max_age {
                break;
            }
            self.pending.pop_front();
            n += 1;
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grades_follow_the_card_colours() {
        assert_eq!(grade(Some(0)), "green");
        assert_eq!(grade(Some(99)), "green");
        assert_eq!(grade(Some(100)), "amber");
        assert_eq!(grade(Some(300)), "amber");
        assert_eq!(grade(Some(301)), "red");
        assert_eq!(grade(None), "red", "no reply is red");
    }

    #[test]
    fn millis_rounds_and_saturates() {
        assert_eq!(millis(Duration::from_micros(1_499)), 1);
        assert_eq!(millis(Duration::from_micros(1_500)), 2);
        assert_eq!(millis(Duration::from_secs(10_000_000)), u32::MAX);
    }

    #[test]
    fn empty_tracker_reports_nothing() {
        let s = LatencyTracker::new().snapshot();
        assert_eq!(s, PoolLatency::default());
        assert_eq!(s.share_samples, 0);
    }

    #[test]
    fn last_avg_and_p95_over_the_window() {
        let mut t = LatencyTracker::new();
        t.record_connect(Some(42), Some(55));
        for ms in 1..=100 {
            t.record_share(ms);
        }
        let s = t.snapshot();
        assert_eq!(s.connect, Some(42));
        assert_eq!(s.handshake, Some(55));
        // Window keeps the last 64: 37..=100.
        assert_eq!(s.share_samples, SHARE_WINDOW as u32);
        assert_eq!(s.share_last, Some(100));
        assert_eq!(s.share_avg, Some(69)); // (37+100)/2 = 68.5, rounded
        // Nearest rank: ceil(64*0.95) = 61st of 37..=100 is 97.
        assert_eq!(s.share_p95, Some(97));
    }

    #[test]
    fn one_sample_is_its_own_p95() {
        let mut t = LatencyTracker::new();
        t.record_share(250);
        let s = t.snapshot();
        assert_eq!((s.share_last, s.share_avg, s.share_p95), (Some(250), Some(250), Some(250)));
    }

    #[test]
    fn reconnect_replaces_connect_but_keeps_share_history() {
        let mut t = LatencyTracker::new();
        t.record_connect(Some(30), Some(31));
        t.record_share(80);
        t.record_connect(Some(120), None);
        let s = t.snapshot();
        assert_eq!(s.connect, Some(120));
        assert_eq!(s.handshake, Some(31), "a missing handshake figure keeps the old one");
        assert_eq!(s.share_last, Some(80));
        t.record_no_reply(2);
        t.record_no_reply(1);
        assert_eq!(t.snapshot().share_no_reply, 3);
    }

    #[test]
    fn sv2_batch_ack_times_every_covered_share() {
        let t0 = Instant::now();
        let mut c = SubmitClock::new();
        c.submitted(0, t0);
        c.submitted(1, t0 + Duration::from_millis(10));
        c.submitted(2, t0 + Duration::from_millis(20));
        let got = c.acked_upto(1, t0 + Duration::from_millis(50));
        assert_eq!(got, vec![50, 40]);
        assert_eq!(c.pending(), 1);
        assert_eq!(c.rejected(2, t0 + Duration::from_millis(70)), Some(50));
        assert_eq!(c.rejected(2, t0 + Duration::from_millis(70)), None);
        assert_eq!(c.pending(), 0);
    }

    #[test]
    fn sv2_sequence_numbers_wrap() {
        let t0 = Instant::now();
        let mut c = SubmitClock::new();
        c.submitted(u32::MAX - 1, t0);
        c.submitted(u32::MAX, t0);
        c.submitted(0, t0);
        c.submitted(1, t0);
        assert_eq!(c.acked_upto(0, t0 + Duration::from_millis(5)).len(), 3);
        assert_eq!(c.pending(), 1);
    }

    #[test]
    fn unanswered_shares_expire_as_no_reply() {
        let t0 = Instant::now();
        let mut c = SubmitClock::new();
        c.submitted(7, t0);
        c.submitted(8, t0 + Duration::from_secs(20));
        assert_eq!(c.expire(t0 + Duration::from_secs(31), NO_REPLY_AFTER), 1);
        assert_eq!(c.pending(), 1);
        let mut dropped = 0;
        for s in 0..(MAX_PENDING as u32 + 3) {
            dropped += c.submitted(100 + s, t0);
        }
        assert_eq!(dropped, 4);
        assert_eq!(c.pending(), MAX_PENDING);
    }
}
