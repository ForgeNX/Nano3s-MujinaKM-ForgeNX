//! Whole-chain stall watch and recovery for the Nano 3S.
//!
//! Evidence (ixcanaan.12, 2026-12-06/07, America/New_York): after about
//! 2 h 45 min of normal mining, rtos_core's STATUS cadence fell from one
//! per 15 s to roughly one per 90 s (4-5 jobs queued between two STATUS
//! lines instead of 1), nonces for job ids minerd no longer knew started
//! to arrive in bursts, and accepted shares fell from ~25/min to ~4/min.
//! Forty minutes later 11 of the 12 chips lost telemetry (-273 C, 0 mV),
//! board power dropped from ~128 W to ~59 W and no share was found for
//! 15 h. rtos_core kept receiving and applying jobs, so:
//!
//! - the stale-status reboot never fired: it needs 300 s of continuous
//!   silence and a STATUS still landed every ~90 s;
//! - rtos_core's own hard watchdog never fired: its loop still progressed;
//! - the dead-chip guard (.13) watches single chips while the rest hash
//!   and stops at a flag after one minerd restart, without a reboot.
//!
//! Only the reboot of the next install brought the chain back. This guard
//! judges the chain as a whole on three signals, each only while mining
//! and after [`WARMUP_S`]:
//!
//! 1. **No nonces**: no nonce for a job minerd knows for [`NO_NONCE_S`]
//!    (longer if the pool difficulty makes shares rare). Nonces count,
//!    not accepted shares, and the signal is off while no new job has
//!    arrived for [`JOB_GAP_S`], so a pool outage alone (all pools down,
//!    chips fine) never trips it.
//! 2. **Chain without telemetry**: at least [`MAJORITY`] chips missing or
//!    without temperature/voltage for [`NO_TELEMETRY_S`], or the chain
//!    reading 0 GH/s with fresh status for as long.
//! 3. **Starved status**: fewer than [`STARVED_MIN_STATUS`] fresh STATUS
//!    messages in the last [`STARVED_WINDOW_S`] (one per 15 s is normal).
//!
//! Recovery escalates like the dead-chip guard, one rung per failed step:
//! chain re-init (at most [`MAX_REINITS`] in [`REINIT_WINDOW_S`]), then a
//! minerd restart (at most one per [`RESTART_MIN_INTERVAL_S`]), then a
//! full reboot through `request_recovery_reboot` (rate-limited to one per
//! hour by its marker in /data). While a reboot is rate-limited the guard
//! keeps the stalled flag up and asks again every [`REBOOT_RETRY_S`].

use std::collections::VecDeque;

use serde::Serialize;
use utoipa::ToSchema;

/// Chips on the chain.
pub const CHIPS: usize = 12;
/// Chips without telemetry that make a chain-wide failure.
pub const MAJORITY: usize = CHIPS / 2 + 1;
/// Seconds after a chain start, re-init or restart before judging.
pub const WARMUP_S: u64 = 180;
/// Minimum seconds without a nonce for a known job.
pub const NO_NONCE_S: u64 = 600;
/// The no-nonce window also covers this many expected shares.
pub const NO_NONCE_EXPECTED_SHARES: f64 = 30.0;
/// The no-nonce window is never longer than this.
pub const NO_NONCE_MAX_S: u64 = 4 * 3600;
/// No new job for this long: a pool may be down, nonces are not judged.
pub const JOB_GAP_S: u64 = 300;
/// Seconds the chain must read without telemetry (or 0 GH/s).
pub const NO_TELEMETRY_S: u64 = 120;
/// Window for the STATUS cadence check.
pub const STARVED_WINDOW_S: u64 = 300;
/// Fresh STATUS messages expected at least in [`STARVED_WINDOW_S`]
/// (20 at the normal 15 s cadence; fewer than 7 means > 45 s apart).
pub const STARVED_MIN_STATUS: usize = 7;
/// Chain re-inits allowed in [`REINIT_WINDOW_S`].
pub const MAX_REINITS: usize = 2;
pub const REINIT_WINDOW_S: u64 = 30 * 60;
/// Minimum seconds between two minerd restarts asked for by this guard.
pub const RESTART_MIN_INTERVAL_S: u64 = 60 * 60;
/// While a reboot is rate-limited, ask again this often.
pub const REBOOT_RETRY_S: u64 = 10 * 60;
/// Kept across a minerd restart (a reboot clears /tmp).
pub const STATE_PATH: &str = "/tmp/mujina_chain_stall.state";

/// Why the chain counts as stalled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StallSignal {
    NoNonces,
    NoTelemetry,
    ZeroHashrate,
    StarvedStatus,
}

impl StallSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            StallSignal::NoNonces => "no nonces",
            StallSignal::NoTelemetry => "most chips without telemetry",
            StallSignal::ZeroHashrate => "chain at 0 GH/s",
            StallSignal::StarvedStatus => "rtos_core status starved",
        }
    }
}

/// A fresh STATUS, reduced to what this guard needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChainReading {
    /// Chips enumerated in the status.
    pub chips: usize,
    /// Enumerated chips without temperature or voltage.
    pub no_telemetry: usize,
    /// Chain SmartSpeed rate, GH/s.
    pub ghsspd: f32,
}

impl ChainReading {
    fn telemetry_lost(&self) -> bool {
        let missing = CHIPS.saturating_sub(self.chips);
        self.chips == 0 || missing + self.no_telemetry >= MAJORITY
    }
}

/// One main-loop sample (~200 ms).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// Uptime seconds.
    pub now_s: f64,
    /// Chain has work and is not idle, paused or manually paused.
    pub mining: bool,
    /// Nonces for known jobs so far (monotonic).
    pub nonces: u64,
    /// Seconds since the last new job reached the worker.
    pub job_age_s: f64,
    /// Expected seconds per nonce at the current difficulty, if known.
    pub expected_nonce_interval_s: Option<f64>,
    /// Set when a new STATUS landed since the last sample.
    pub fresh: Option<ChainReading>,
}

/// What the caller should do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Reinit,
    RestartMinerd,
    Reboot,
    Recovered,
}

/// State kept across a minerd restart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Persisted {
    pub reinit_at: Vec<u64>,
    pub restart_at: Option<u64>,
    pub reboot_asked_at: Option<u64>,
    pub reinits_total: u32,
    pub restarts_total: u32,
    pub reboots_asked_total: u32,
    pub recovered_total: u32,
    pub failed_in_a_row: u32,
    pub awaiting_result: bool,
    pub stalled: bool,
    pub last_action: Option<(String, u64)>,
}

impl Persisted {
    pub fn to_text(&self) -> String {
        let mut o = String::new();
        let join = |v: &[u64]| v.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        o.push_str(&format!("reinit_at={}\n", join(&self.reinit_at)));
        if let Some(t) = self.restart_at {
            o.push_str(&format!("restart_at={t}\n"));
        }
        if let Some(t) = self.reboot_asked_at {
            o.push_str(&format!("reboot_asked_at={t}\n"));
        }
        o.push_str(&format!("reinits_total={}\n", self.reinits_total));
        o.push_str(&format!("restarts_total={}\n", self.restarts_total));
        o.push_str(&format!("reboots_asked_total={}\n", self.reboots_asked_total));
        o.push_str(&format!("recovered_total={}\n", self.recovered_total));
        o.push_str(&format!("failed_in_a_row={}\n", self.failed_in_a_row));
        o.push_str(&format!("awaiting_result={}\n", u8::from(self.awaiting_result)));
        o.push_str(&format!("stalled={}\n", u8::from(self.stalled)));
        if let Some((w, t)) = &self.last_action {
            o.push_str(&format!("last_action={w}@{t}\n"));
        }
        o
    }

    pub fn from_text(text: &str) -> Self {
        let mut p = Persisted::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "reinit_at" => p.reinit_at = v.split(',').filter_map(|x| x.trim().parse().ok()).collect(),
                "restart_at" => p.restart_at = v.parse().ok(),
                "reboot_asked_at" => p.reboot_asked_at = v.parse().ok(),
                "reinits_total" => p.reinits_total = v.parse().unwrap_or(0),
                "restarts_total" => p.restarts_total = v.parse().unwrap_or(0),
                "reboots_asked_total" => p.reboots_asked_total = v.parse().unwrap_or(0),
                "recovered_total" => p.recovered_total = v.parse().unwrap_or(0),
                "failed_in_a_row" => p.failed_in_a_row = v.parse().unwrap_or(0),
                "awaiting_result" => p.awaiting_result = v == "1",
                "stalled" => p.stalled = v == "1",
                "last_action" => {
                    if let Some((w, t)) = v.rsplit_once('@')
                        && let Ok(t) = t.parse()
                    {
                        p.last_action = Some((w.to_string(), t));
                    }
                }
                _ => {}
            }
        }
        p
    }
}

/// API view (`GET /api/v0/boards/nano3s-0/chain-stall`, `/nano3s-detail`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, ToSchema)]
pub struct ChainStallStatus {
    /// `ok`, `warmup`, `suspect` (a signal is building), `recovering`
    /// (a step ran, waiting for the result) or `stalled`.
    pub state: String,
    pub stalled: bool,
    /// Signals that are true right now.
    pub signals: Vec<StallSignal>,
    /// Signals that started the last recovery step.
    pub last_trigger: Vec<StallSignal>,
    /// Seconds since the last nonce for a known job.
    pub last_nonce_age_s: Option<u64>,
    /// Current no-nonce window, seconds.
    pub no_nonce_window_s: u64,
    /// Chips missing or without telemetry in the last fresh status.
    pub chips_without_telemetry: u32,
    /// Fresh STATUS messages in the last cadence window.
    pub status_in_window: u32,
    pub reinits_total: u32,
    pub restarts_total: u32,
    pub reboots_asked_total: u32,
    pub recovered_total: u32,
    pub reinits_in_window: u32,
    pub last_action: Option<String>,
    pub last_action_age_s: Option<u64>,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct ChainStallGuard {
    warm_from_s: f64,
    was_mining: bool,
    last_nonces: u64,
    last_nonce_s: f64,
    nonce_since_action: bool,
    telemetry_lost_since: Option<f64>,
    zero_since: Option<f64>,
    last_reading: Option<ChainReading>,
    fresh_at: VecDeque<f64>,
    signals: Vec<StallSignal>,
    last_trigger: Vec<StallSignal>,
    window_s: u64,
    now_s: f64,
    p: Persisted,
}

impl ChainStallGuard {
    pub fn new(now_s: f64, persisted: Persisted) -> Self {
        Self {
            warm_from_s: now_s,
            was_mining: false,
            last_nonces: 0,
            last_nonce_s: now_s,
            nonce_since_action: false,
            telemetry_lost_since: None,
            zero_since: None,
            last_reading: None,
            fresh_at: VecDeque::new(),
            signals: Vec::new(),
            last_trigger: Vec::new(),
            window_s: NO_NONCE_S,
            now_s,
            p: persisted,
        }
    }

    pub fn persisted(&self) -> &Persisted {
        &self.p
    }

    /// The chain was reset (start, re-init, restart): warmup starts over.
    pub fn note_chain_reset(&mut self, now_s: f64) {
        self.warm_from_s = now_s;
        self.last_nonce_s = now_s;
        self.telemetry_lost_since = None;
        self.zero_since = None;
        self.fresh_at.clear();
        self.signals.clear();
    }

    /// Clears the flag and the escalation state (keeps totals).
    pub fn reset_flag(&mut self, now_s: f64) {
        self.p.stalled = false;
        self.p.awaiting_result = false;
        self.p.failed_in_a_row = 0;
        self.p.reinit_at.clear();
        self.p.last_action = Some(("reset".into(), now_s as u64));
        self.note_chain_reset(now_s);
    }

    /// A signal is building or the flag is up. The power-target loop holds
    /// its rail and clock meanwhile instead of reading the idle chain's
    /// low power as headroom.
    pub fn suspected(&self) -> bool {
        self.p.stalled
            || self.telemetry_lost_since.is_some()
            || self.zero_since.is_some()
            || !self.signals.is_empty()
    }

    fn no_nonce_window(expected: Option<f64>) -> u64 {
        let by_rate = expected
            .filter(|e| e.is_finite() && *e > 0.0)
            .map_or(0.0, |e| e * NO_NONCE_EXPECTED_SHARES);
        (by_rate.ceil() as u64).clamp(NO_NONCE_S, NO_NONCE_MAX_S)
    }

    pub fn tick(&mut self, s: Sample) -> Action {
        self.now_s = s.now_s;
        let now = s.now_s;
        if s.nonces != self.last_nonces {
            self.last_nonces = s.nonces;
            self.last_nonce_s = now;
            self.nonce_since_action = true;
        }
        if !s.mining {
            // Idle, paused or without a job (e.g. every pool down and the
            // scheduler went idle): nothing to judge.
            self.was_mining = false;
            self.note_chain_reset(now);
            return Action::None;
        }
        if !self.was_mining {
            self.was_mining = true;
            self.note_chain_reset(now);
        }
        if let Some(r) = s.fresh {
            self.last_reading = Some(r);
            self.fresh_at.push_back(now);
            if r.telemetry_lost() {
                self.telemetry_lost_since.get_or_insert(now);
            } else {
                self.telemetry_lost_since = None;
            }
            if r.chips > 0 && !(r.ghsspd > 0.0) {
                self.zero_since.get_or_insert(now);
            } else {
                self.zero_since = None;
            }
        }
        while self.fresh_at.front().is_some_and(|&t| now - t > STARVED_WINDOW_S as f64) {
            self.fresh_at.pop_front();
        }
        if s.job_age_s > JOB_GAP_S as f64 {
            // No new job: the pool side may be down. Chips that hash keep
            // finding nonces for the last job, but do not judge it.
            self.last_nonce_s = now;
        }
        let warm = now - self.warm_from_s;
        if warm < WARMUP_S as f64 {
            self.signals.clear();
            return Action::None;
        }
        self.window_s = Self::no_nonce_window(s.expected_nonce_interval_s);
        let since = |t: Option<f64>| t.is_some_and(|t| now - t >= NO_TELEMETRY_S as f64);
        let mut sig = Vec::new();
        if now - self.last_nonce_s.max(self.warm_from_s) >= self.window_s as f64 {
            sig.push(StallSignal::NoNonces);
        }
        if since(self.telemetry_lost_since) {
            sig.push(StallSignal::NoTelemetry);
        }
        if since(self.zero_since) {
            sig.push(StallSignal::ZeroHashrate);
        }
        if warm >= (WARMUP_S + STARVED_WINDOW_S) as f64 && self.fresh_at.len() < STARVED_MIN_STATUS {
            sig.push(StallSignal::StarvedStatus);
        }
        self.signals = sig;

        if self.signals.is_empty() {
            if self.p.awaiting_result && self.nonce_since_action {
                self.p.awaiting_result = false;
                self.p.stalled = false;
                self.p.failed_in_a_row = 0;
                self.p.recovered_total = self.p.recovered_total.saturating_add(1);
                self.p.last_action = Some(("recovered".into(), now as u64));
                return Action::Recovered;
            }
            return Action::None;
        }

        let now_u = now as u64;
        self.last_trigger = self.signals.clone();
        if self.p.awaiting_result {
            self.p.failed_in_a_row = self.p.failed_in_a_row.saturating_add(1);
        }
        self.p.stalled = true;
        self.p.awaiting_result = true;
        self.nonce_since_action = false;
        self.p.reinit_at.retain(|&t| now_u.saturating_sub(t) < REINIT_WINDOW_S);
        if self.p.failed_in_a_row == 0 && self.p.reinit_at.len() < MAX_REINITS {
            self.p.reinit_at.push(now_u);
            self.p.reinits_total = self.p.reinits_total.saturating_add(1);
            self.p.last_action = Some(("chain re-init".into(), now_u));
            self.note_chain_reset(now);
            return Action::Reinit;
        }
        let restart_ok = self.p.failed_in_a_row <= 1
            && self.p.restart_at.is_none_or(|t| now_u.saturating_sub(t) >= RESTART_MIN_INTERVAL_S);
        if restart_ok {
            self.p.restart_at = Some(now_u);
            self.p.restarts_total = self.p.restarts_total.saturating_add(1);
            self.p.last_action = Some(("minerd restart".into(), now_u));
            self.note_chain_reset(now);
            return Action::RestartMinerd;
        }
        let reboot_due = self.p.reboot_asked_at.is_none_or(|t| now_u.saturating_sub(t) >= REBOOT_RETRY_S);
        if reboot_due {
            self.p.reboot_asked_at = Some(now_u);
            self.p.reboots_asked_total = self.p.reboots_asked_total.saturating_add(1);
            self.p.last_action = Some(("reboot".into(), now_u));
            // If the reboot is rate-limited the process lives on: judge
            // again after another warmup.
            self.note_chain_reset(now);
            return Action::Reboot;
        }
        // Waiting out the reboot retry; the flag stays up.
        self.p.failed_in_a_row = self.p.failed_in_a_row.saturating_sub(1);
        Action::None
    }

    pub fn status(&self) -> ChainStallStatus {
        let now_u = self.now_s as u64;
        let in_window = self
            .p
            .reinit_at
            .iter()
            .filter(|&&t| now_u.saturating_sub(t) < REINIT_WINDOW_S)
            .count() as u32;
        let warm = self.now_s - self.warm_from_s < WARMUP_S as f64;
        let rebooting = self.p.last_action.as_ref().is_some_and(|(w, _)| w == "reboot");
        let state = if self.p.stalled && self.p.awaiting_result && self.signals.is_empty() && !rebooting {
            "recovering"
        } else if self.p.stalled {
            "stalled"
        } else if !self.was_mining {
            "ok"
        } else if self.suspected() {
            "suspect"
        } else if warm {
            "warmup"
        } else {
            "ok"
        };
        let shown = if self.signals.is_empty() { &self.last_trigger } else { &self.signals };
        let sigs = shown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
        let message = match state {
            "stalled" => format!(
                "Chain stalled ({}). Recovery: {} re-init(s), {} minerd restart(s), {} reboot request(s) so far.",
                if sigs.is_empty() { "waiting".to_string() } else { sigs },
                self.p.reinits_total,
                self.p.restarts_total,
                self.p.reboots_asked_total
            ),
            "recovering" => format!(
                "Recovery step ran ({}); checking the chain again after warmup.",
                self.p.last_action.as_ref().map_or("", |(w, _)| w.as_str())
            ),
            "suspect" => "Chain looks stalled; recovery starts if it stays that way.".to_string(),
            "warmup" => "Chain warming up.".to_string(),
            _ => "Chain mining.".to_string(),
        };
        let chips_without_telemetry = self
            .last_reading
            .map_or(0, |r| (CHIPS.saturating_sub(r.chips) + r.no_telemetry).min(CHIPS) as u32);
        ChainStallStatus {
            state: state.to_string(),
            stalled: self.p.stalled,
            signals: self.signals.clone(),
            last_trigger: self.last_trigger.clone(),
            last_nonce_age_s: self.was_mining.then(|| (self.now_s - self.last_nonce_s).max(0.0) as u64),
            no_nonce_window_s: self.window_s,
            chips_without_telemetry,
            status_in_window: self.fresh_at.len() as u32,
            reinits_total: self.p.reinits_total,
            restarts_total: self.p.restarts_total,
            reboots_asked_total: self.p.reboots_asked_total,
            recovered_total: self.p.recovered_total,
            reinits_in_window: in_window,
            last_action: self.p.last_action.as_ref().map(|(w, _)| w.clone()),
            last_action_age_s: self.p.last_action.as_ref().map(|(_, t)| now_u.saturating_sub(*t)),
            message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: ChainReading = ChainReading { chips: 12, no_telemetry: 0, ghsspd: 6140.0 };
    /// The .12 capture: 11 chips at -273 C / 0 mV, RTOS rate frozen.
    const STALLED_12: ChainReading = ChainReading { chips: 12, no_telemetry: 11, ghsspd: 6142.0 };

    /// Drives the guard at 1 s steps. `status_every` is the STATUS cadence,
    /// `nonce_every` the nonce cadence (0 = none), `job_every` the job
    /// cadence (0 = none). Returns the first non-None action and its time.
    struct Sim {
        g: ChainStallGuard,
        t: f64,
        nonces: u64,
        last_job: f64,
    }

    impl Sim {
        fn new() -> Self {
            Sim { g: ChainStallGuard::new(0.0, Persisted::default()), t: 0.0, nonces: 0, last_job: 0.0 }
        }
        fn run(
            &mut self,
            secs: u64,
            reading: ChainReading,
            status_every: u64,
            nonce_every: u64,
            job_every: u64,
            mining: bool,
        ) -> Option<(Action, f64)> {
            for _ in 0..secs {
                self.t += 1.0;
                let ti = self.t as u64;
                if nonce_every > 0 && ti % nonce_every == 0 {
                    self.nonces += 1;
                }
                if job_every > 0 && ti % job_every == 0 {
                    self.last_job = self.t;
                }
                let fresh = (status_every > 0 && ti % status_every == 0).then_some(reading);
                let a = self.g.tick(Sample {
                    now_s: self.t,
                    mining,
                    nonces: self.nonces,
                    job_age_s: self.t - self.last_job,
                    expected_nonce_interval_s: Some(3.0),
                    fresh,
                });
                if a != Action::None {
                    return Some((a, self.t));
                }
            }
            None
        }
    }

    #[test]
    fn a_healthy_chain_never_trips() {
        let mut s = Sim::new();
        assert_eq!(s.run(6 * 3600, GOOD, 15, 3, 30, true), None);
        assert_eq!(s.g.status().state, "ok");
        assert!(!s.g.suspected());
    }

    #[test]
    fn the_ix12_stall_escalates_reinit_restart_reboot() {
        let mut s = Sim::new();
        assert_eq!(s.run(1800, GOOD, 15, 3, 30, true), None);
        // Phase 2 of the capture: STATUS every 90 s, 11 chips gone,
        // no nonces, jobs still arriving.
        let start = s.t;
        let (a, t) = s.run(3600, STALLED_12, 90, 0, 30, true).unwrap();
        assert_eq!(a, Action::Reinit);
        assert!(t - start <= 300.0, "caught within 5 min, took {}", t - start);
        assert_eq!(s.g.status().state, "recovering");
        let (a, _) = s.run(3600, STALLED_12, 90, 0, 30, true).unwrap();
        assert_eq!(a, Action::RestartMinerd);
        // minerd restarts: a new guard from the saved text.
        let saved = Persisted::from_text(&s.g.persisted().to_text());
        assert_eq!(&saved, s.g.persisted());
        s.g = ChainStallGuard::new(s.t, saved);
        let (a, _) = s.run(3600, STALLED_12, 90, 0, 30, true).unwrap();
        assert_eq!(a, Action::Reboot);
        let st = s.g.status();
        assert!(st.stalled);
        assert_eq!((st.reinits_total, st.restarts_total, st.reboots_asked_total), (1, 1, 1));
        // Reboot rate-limited (the process lives on): asked again, not
        // more often than every REBOOT_RETRY_S, never another re-init.
        let before = s.t;
        let (a, t) = s.run(3600, STALLED_12, 90, 0, 30, true).unwrap();
        assert_eq!(a, Action::Reboot);
        assert!(t - before >= REBOOT_RETRY_S as f64);
        assert_eq!(s.g.status().reinits_total, 1);
        assert_eq!(s.g.status().state, "stalled");
    }

    #[test]
    fn starved_status_alone_is_a_stall() {
        // Phase 1 of the capture: telemetry fine on the rare STATUS that
        // lands, a trickle of nonces, but STATUS every 90 s.
        let mut s = Sim::new();
        assert_eq!(s.run(600, GOOD, 15, 3, 30, true), None);
        let start = s.t;
        let (a, t) = s.run(3600, GOOD, 90, 15, 30, true).unwrap();
        assert_eq!(a, Action::Reinit);
        assert!(t - start <= STARVED_WINDOW_S as f64 + 5.0, "took {}", t - start);
        assert!(s.g.persisted().stalled);
    }

    #[test]
    fn a_pool_outage_never_trips() {
        let mut s = Sim::new();
        assert_eq!(s.run(900, GOOD, 15, 3, 30, true), None);
        // Every pool down, the scheduler keeps the last job: chips hash
        // on, so nonces keep coming, but no new job arrives for hours.
        assert_eq!(s.run(4 * 3600, GOOD, 15, 3, 0, true), None);
        // Same outage where the chips' nonces for the old job also dry up
        // (no new work to roll): still nothing, no job means no judgement.
        assert_eq!(s.run(4 * 3600, GOOD, 15, 0, 0, true), None);
        // Scheduler goes idle instead (chain paused, telemetry may drop).
        assert_eq!(s.run(4 * 3600, STALLED_12, 0, 0, 0, false), None);
        let st = s.g.status();
        assert_eq!((st.reinits_total, st.restarts_total, st.reboots_asked_total), (0, 0, 0));
        assert!(!st.stalled);
        // Pools back: jobs and nonces resume, still fine.
        assert_eq!(s.run(3600, GOOD, 15, 3, 30, true), None);
    }

    #[test]
    fn no_nonces_with_jobs_arriving_trips_after_the_window() {
        let mut s = Sim::new();
        assert_eq!(s.run(900, GOOD, 15, 3, 30, true), None);
        let start = s.t;
        let (a, t) = s.run(3600, GOOD, 15, 0, 30, true).unwrap();
        assert_eq!(a, Action::Reinit);
        let took = t - start;
        assert!(took >= NO_NONCE_S as f64 && took <= NO_NONCE_S as f64 + 2.0, "took {took}");
        assert_eq!(s.g.status().last_trigger, vec![StallSignal::NoNonces]);
    }

    #[test]
    fn the_nonce_window_grows_with_rare_shares() {
        assert_eq!(ChainStallGuard::no_nonce_window(None), NO_NONCE_S);
        assert_eq!(ChainStallGuard::no_nonce_window(Some(3.0)), NO_NONCE_S);
        assert_eq!(ChainStallGuard::no_nonce_window(Some(40.0)), 1200);
        assert_eq!(ChainStallGuard::no_nonce_window(Some(1e9)), NO_NONCE_MAX_S);
        assert_eq!(ChainStallGuard::no_nonce_window(Some(f64::NAN)), NO_NONCE_S);
    }

    #[test]
    fn warmup_and_a_short_glitch_do_not_trip() {
        let mut s = Sim::new();
        // Boot: every chip 0 GH/s for the first SmartSpeed window.
        let boot = ChainReading { ghsspd: 0.0, ..GOOD };
        assert_eq!(s.run(WARMUP_S - 1, boot, 15, 0, 30, true), None);
        assert_eq!(s.run(900, GOOD, 15, 3, 30, true), None);
        // One STATUS with 11 chips gone, then fine.
        assert_eq!(s.run(15, STALLED_12, 15, 3, 30, true), None);
        assert!(s.g.suspected());
        assert_eq!(s.run(900, GOOD, 15, 3, 30, true), None);
        assert!(!s.g.suspected());
    }

    #[test]
    fn a_successful_reinit_counts_a_recovery_and_rearms() {
        let mut s = Sim::new();
        assert_eq!(s.run(900, GOOD, 15, 3, 30, true), None);
        assert_eq!(s.run(3600, STALLED_12, 15, 0, 30, true).unwrap().0, Action::Reinit);
        let (a, _) = s.run(3600, GOOD, 15, 3, 30, true).unwrap();
        assert_eq!(a, Action::Recovered);
        let st = s.g.status();
        assert!(!st.stalled);
        assert_eq!((st.state.as_str(), st.recovered_total), ("ok", 1));
        // A second stall later starts at a re-init again.
        assert_eq!(s.run(3600, STALLED_12, 15, 0, 30, true).unwrap().0, Action::Reinit);
        // A third inside 30 min goes to a restart (budget 2).
        assert_eq!(s.run(3600, GOOD, 15, 3, 30, true).unwrap().0, Action::Recovered);
        assert!(s.t < REINIT_WINDOW_S as f64 + 900.0);
        let (a, _) = s.run(3600, STALLED_12, 15, 0, 30, true).unwrap();
        assert_eq!(a, Action::RestartMinerd);
    }

    #[test]
    fn missing_chips_count_toward_the_majority() {
        assert!(ChainReading { chips: 5, no_telemetry: 0, ghsspd: 1.0 }.telemetry_lost());
        assert!(ChainReading { chips: 0, no_telemetry: 0, ghsspd: 0.0 }.telemetry_lost());
        assert!(ChainReading { chips: 10, no_telemetry: 5, ghsspd: 1.0 }.telemetry_lost());
        assert!(!ChainReading { chips: 12, no_telemetry: 6, ghsspd: 1.0 }.telemetry_lost());
        assert!(!GOOD.telemetry_lost());
    }

    #[test]
    fn reset_clears_the_flag() {
        let mut s = Sim::new();
        assert_eq!(s.run(900, GOOD, 15, 3, 30, true), None);
        assert_eq!(s.run(3600, STALLED_12, 15, 0, 30, true).unwrap().0, Action::Reinit);
        s.g.reset_flag(s.t);
        let st = s.g.status();
        assert!(!st.stalled);
        assert_eq!(st.reinits_in_window, 0);
        assert_eq!(st.reinits_total, 1, "totals are kept");
    }

    #[test]
    fn persisted_text_round_trips_and_ignores_junk() {
        let p = Persisted {
            reinit_at: vec![10, 20],
            restart_at: Some(30),
            reboot_asked_at: Some(40),
            reinits_total: 2,
            restarts_total: 1,
            reboots_asked_total: 3,
            recovered_total: 1,
            failed_in_a_row: 2,
            awaiting_result: true,
            stalled: true,
            last_action: Some(("reboot".into(), 40)),
        };
        assert_eq!(Persisted::from_text(&p.to_text()), p);
        assert_eq!(Persisted::from_text("junk\nreinit_at=a,5"), Persisted { reinit_at: vec![5], ..Default::default() });
    }
}
