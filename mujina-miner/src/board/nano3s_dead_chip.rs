//! Dead-chip watch and automatic recovery for the Nano 3S chain.
//!
//! Evidence (ixcanaan.11, 2026-12-06): after 5 h 22 min of mining, chip 10
//! stopped answering. From then on its status read temperature -273 C,
//! 0 mV, 0 GH/s and a 100 % SmartSpeed fail rate, its nonce timeouts kept
//! climbing, CRC and register-read errors stayed at 0, and the other 11
//! chips mined on (6.17 -> 5.64 TH/s, exactly 11/12). Nothing in minerd
//! noticed. Only the reboot about six minutes later brought the chip back,
//! because a boot resets and re-enumerates the chain.
//!
//! A chain re-init does the same reset without a reboot: rtos_core asserts
//! RST, the chain is re-powered, re-enumerated, and the last clocks, rail
//! and per-chip offsets are re-applied (the stalled-hashrate tuner path
//! has used this since .5). This module decides when to do it:
//!
//! 1. A chip is **dead** when its status has no telemetry (temperature
//!    below 0 C, or 0 mV), when it reports 0 GH/s with a 100 % fail rate
//!    while other chips hash, or when it is missing from the chain.
//! 2. Only after warmup ([`WARMUP_S`], past the ~131 s first SmartSpeed
//!    window, during which every chip reads 0 GH/s and 100 % by formula),
//!    and only for [`DEAD_TICKS`] status ticks in a row (~15 s each).
//! 3. Then the chain is re-initialised, at most [`MAX_REINITS`] times in
//!    [`REINIT_WINDOW_S`].
//! 4. If the budget is used up, or [`FAILED_REINITS_TO_ESCALATE`] re-inits
//!    in a row did not bring the chip back, minerd restarts itself (at most
//!    once per [`RESTART_MIN_INTERVAL_S`]).
//! 5. If that does not help either, it stops trying and raises a flag the
//!    API and the dashboard show until a reboot or a manual reset.
//!
//! State that must survive the minerd restart is kept in /tmp (cleared by
//! a reboot, which is itself a full recovery) with times on the uptime
//! clock, so an NTP jump cannot open or close a rate-limit window.

use serde::Serialize;
use utoipa::ToSchema;

/// Chips on the chain.
pub const CHIPS: usize = 12;
/// Consecutive status ticks (~15 s each) a chip must look dead.
pub const DEAD_TICKS: u32 = 4;
/// Seconds after a chain start or re-init before chips are judged.
pub const WARMUP_S: u64 = 180;
/// Chain re-inits allowed within [`REINIT_WINDOW_S`].
pub const MAX_REINITS: usize = 3;
/// Rate-limit window for re-inits, seconds.
pub const REINIT_WINDOW_S: u64 = 30 * 60;
/// Re-inits in a row that left a chip dead before escalating.
pub const FAILED_REINITS_TO_ESCALATE: u32 = 2;
/// Minimum seconds between two minerd restarts.
pub const RESTART_MIN_INTERVAL_S: u64 = 60 * 60;
/// Where the state is kept across a minerd restart.
pub const STATE_PATH: &str = "/tmp/mujina_dead_chip.state";
/// This many dead chips at once is a whole-chain stall, not dead chips:
/// it is left to `nano3s_chain_stall`, which escalates up to a reboot.
pub const WHOLE_CHAIN_DEAD: usize = CHIPS / 2 + 1;

/// Why a chip counts as dead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeadReason {
    /// No temperature or voltage reading (-273 C, 0 mV).
    NoTelemetry,
    /// 0 GH/s at a 100 % fail rate while other chips hash.
    NoHash,
    /// Not enumerated on the chain.
    Missing,
}

impl DeadReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DeadReason::NoTelemetry => "no telemetry",
            DeadReason::NoHash => "0 GH/s, 100 % fail",
            DeadReason::Missing => "missing from the chain",
        }
    }
}

/// One chip's status fields that matter here.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChipReading {
    pub temp_c: f32,
    pub volt_mv: f32,
    pub ghsspd: f32,
    pub spd_dh: f32,
}

/// Dead reason for one chip, if any. `chain_hashing` is true when any chip
/// reports a real rate, i.e. the first SmartSpeed window has passed and the
/// chain has work; without it 0 GH/s means nothing.
pub fn dead_reason(chip: Option<&ChipReading>, chain_hashing: bool) -> Option<DeadReason> {
    let Some(c) = chip else {
        return Some(DeadReason::Missing);
    };
    // NaN-safe: a NaN reading is no reading.
    if !(c.temp_c >= 0.0) || !(c.volt_mv > 0.0) {
        return Some(DeadReason::NoTelemetry);
    }
    if chain_hashing && !(c.ghsspd > 0.0) && c.spd_dh >= 100.0 {
        return Some(DeadReason::NoHash);
    }
    None
}

/// What the caller should do after a tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    /// Re-initialise the chain (RST, re-enumerate, re-apply tuning).
    Reinit { chips: Vec<u8> },
    /// Restart minerd (save the state first; the startup script relaunches).
    RestartMinerd { chips: Vec<u8> },
    /// Stop trying; keep the flag up.
    GiveUp { chips: Vec<u8> },
    /// The chips came back after the last recovery step.
    Recovered,
}

/// State kept across a minerd restart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Persisted {
    /// Uptime seconds of recent re-inits (inside the window).
    pub reinit_at: Vec<u64>,
    /// Uptime seconds of the last minerd restart this guard asked for.
    pub restart_at: Option<u64>,
    pub reinits_total: u32,
    pub restarts_total: u32,
    pub recovered_total: u32,
    /// Recovery steps in a row that left a chip dead.
    pub failed_in_a_row: u32,
    /// A recovery step ran and its result is not known yet.
    pub awaiting_result: bool,
    pub gave_up: bool,
    pub gave_up_chips: Vec<u8>,
    /// Chips the pending recovery step is for (while `awaiting_result`).
    pub recovering_chips: Vec<u8>,
    /// Last action and the uptime second it ran.
    pub last_action: Option<(String, u64)>,
}

fn join(v: &[impl ToString]) -> String {
    v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")
}

fn split<T: std::str::FromStr>(s: &str) -> Vec<T> {
    s.split(',').filter_map(|x| x.trim().parse().ok()).collect()
}

impl Persisted {
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("reinit_at={}\n", join(&self.reinit_at)));
        if let Some(t) = self.restart_at {
            out.push_str(&format!("restart_at={t}\n"));
        }
        out.push_str(&format!("reinits_total={}\n", self.reinits_total));
        out.push_str(&format!("restarts_total={}\n", self.restarts_total));
        out.push_str(&format!("recovered_total={}\n", self.recovered_total));
        out.push_str(&format!("failed_in_a_row={}\n", self.failed_in_a_row));
        out.push_str(&format!("awaiting_result={}\n", u8::from(self.awaiting_result)));
        out.push_str(&format!("gave_up={}\n", u8::from(self.gave_up)));
        out.push_str(&format!("gave_up_chips={}\n", join(&self.gave_up_chips)));
        out.push_str(&format!("recovering_chips={}\n", join(&self.recovering_chips)));
        if let Some((what, at)) = &self.last_action {
            out.push_str(&format!("last_action={what}@{at}\n"));
        }
        out
    }

    /// Parses [`Persisted::to_text`]. Unknown or bad lines are skipped.
    pub fn from_text(text: &str) -> Self {
        let mut p = Persisted::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "reinit_at" => p.reinit_at = split(v),
                "restart_at" => p.restart_at = v.parse().ok(),
                "reinits_total" => p.reinits_total = v.parse().unwrap_or(0),
                "restarts_total" => p.restarts_total = v.parse().unwrap_or(0),
                "recovered_total" => p.recovered_total = v.parse().unwrap_or(0),
                "failed_in_a_row" => p.failed_in_a_row = v.parse().unwrap_or(0),
                "awaiting_result" => p.awaiting_result = v == "1",
                "gave_up" => p.gave_up = v == "1",
                "gave_up_chips" => p.gave_up_chips = split(v),
                "recovering_chips" => p.recovering_chips = split(v),
                "last_action" => {
                    if let Some((what, at)) = v.rsplit_once('@')
                        && let Ok(at) = at.parse()
                    {
                        p.last_action = Some((what.to_string(), at));
                    }
                }
                _ => {}
            }
        }
        p
    }
}

/// One dead chip in the API view.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
pub struct DeadChip {
    pub chip: u8,
    pub reason: DeadReason,
    /// Status ticks in a row it has looked dead.
    pub ticks: u32,
}

/// API view (`GET /api/v0/boards/nano3s-0/chip-health`, `/nano3s-detail`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, ToSchema)]
pub struct DeadChipStatus {
    /// `ok`, `watching` (a chip looks dead, not long enough yet),
    /// `recovering` (a step ran, waiting for the result) or `gave_up`.
    pub state: String,
    pub dead_chips: Vec<DeadChip>,
    pub reinits_total: u32,
    pub restarts_total: u32,
    pub recovered_total: u32,
    /// Re-inits inside the current 30-minute window.
    pub reinits_in_window: u32,
    pub max_reinits_in_window: u32,
    pub gave_up: bool,
    pub gave_up_chips: Vec<u8>,
    pub last_action: Option<String>,
    /// Seconds since the last action.
    pub last_action_age_s: Option<u64>,
    /// One line for people.
    pub message: String,
}

/// Watches the chain one status tick at a time.
#[derive(Clone, Debug)]
pub struct DeadChipGuard {
    streak: [u32; CHIPS],
    reasons: [Option<DeadReason>; CHIPS],
    warm_from_s: u64,
    now_s: u64,
    p: Persisted,
}

impl DeadChipGuard {
    /// `now_s` is the uptime clock. Warmup starts now.
    pub fn new(now_s: u64, persisted: Persisted) -> Self {
        Self {
            streak: [0; CHIPS],
            reasons: [None; CHIPS],
            warm_from_s: now_s,
            now_s,
            p: persisted,
        }
    }

    pub fn persisted(&self) -> &Persisted {
        &self.p
    }

    /// Chips a chain re-init or minerd restart is currently trying to bring
    /// back. The PSU override's chip-fault check ignores their own missing
    /// telemetry until the step's result is known.
    pub fn recovering_chips(&self) -> &[u8] {
        if self.p.awaiting_result { &self.p.recovering_chips } else { &[] }
    }

    /// The chain was reset or its clocks or rail changed: start warmup over.
    pub fn note_chain_reset(&mut self, now_s: u64) {
        self.warm_from_s = now_s;
        self.streak = [0; CHIPS];
    }

    /// Clears the flag and the counters' escalation state (keeps totals).
    pub fn reset_flag(&mut self, now_s: u64) {
        self.p.gave_up = false;
        self.p.gave_up_chips.clear();
        self.p.failed_in_a_row = 0;
        self.p.awaiting_result = false;
        self.p.recovering_chips.clear();
        self.p.reinit_at.clear();
        self.p.last_action = Some(("reset".into(), now_s));
        self.note_chain_reset(now_s);
    }

    /// One status tick. `chips` holds the enumerated chips in order (fewer
    /// than [`CHIPS`] means some are missing). `mining` is false while the
    /// chain is idle, paused, without a job or without fresh status; such
    /// ticks judge nothing, and so does a status with no chips at all (a
    /// whole-chain failure is the stall and stale-status paths' job).
    pub fn tick(&mut self, now_s: u64, chips: &[ChipReading], mining: bool) -> Action {
        self.now_s = now_s;
        if !mining || chips.is_empty() {
            self.streak = [0; CHIPS];
            self.reasons = [None; CHIPS];
            return Action::None;
        }
        let hashing = chips.iter().any(|c| c.ghsspd > 0.0);
        for i in 0..CHIPS {
            self.reasons[i] = dead_reason(chips.get(i), hashing);
        }
        if now_s.saturating_sub(self.warm_from_s) < WARMUP_S {
            self.streak = [0; CHIPS];
            return Action::None;
        }
        if self.reasons.iter().filter(|r| r.is_some()).count() >= WHOLE_CHAIN_DEAD {
            // Most of the chain is gone at once (ixcanaan.12, 2026-12-06:
            // 11 of 12 without telemetry for 15 h). The chain-stall guard
            // owns that case; two guards re-initialising the same chain
            // would fight over the warmup.
            self.streak = [0; CHIPS];
            return Action::None;
        }
        for i in 0..CHIPS {
            self.streak[i] = if self.reasons[i].is_some() {
                self.streak[i].saturating_add(1)
            } else {
                0
            };
        }
        let any_dead = self.reasons.iter().any(Option::is_some);
        if self.p.awaiting_result && !any_dead {
            self.p.awaiting_result = false;
            self.p.recovering_chips.clear();
            self.p.failed_in_a_row = 0;
            self.p.recovered_total = self.p.recovered_total.saturating_add(1);
            self.p.last_action = Some(("recovered".into(), now_s));
            return Action::Recovered;
        }
        let ripe: Vec<u8> = (0..CHIPS)
            .filter(|&i| self.streak[i] >= DEAD_TICKS)
            .map(|i| i as u8)
            .collect();
        if ripe.is_empty() || self.p.gave_up {
            return Action::None;
        }
        if self.p.awaiting_result {
            // The last step ran, warmup passed and a chip is still dead.
            self.p.failed_in_a_row = self.p.failed_in_a_row.saturating_add(1);
        }
        self.p.reinit_at.retain(|&t| now_s.saturating_sub(t) < REINIT_WINDOW_S);
        let budget_left = self.p.reinit_at.len() < MAX_REINITS;
        let escalate = !budget_left || self.p.failed_in_a_row >= FAILED_REINITS_TO_ESCALATE;
        self.p.awaiting_result = true;
        self.p.recovering_chips = ripe.clone();
        self.note_chain_reset(now_s);
        if !escalate {
            self.p.reinit_at.push(now_s);
            self.p.reinits_total = self.p.reinits_total.saturating_add(1);
            self.p.last_action = Some(("chain re-init".into(), now_s));
            return Action::Reinit { chips: ripe };
        }
        let restart_ok = self
            .p
            .restart_at
            .is_none_or(|t| now_s.saturating_sub(t) >= RESTART_MIN_INTERVAL_S);
        if restart_ok {
            self.p.restart_at = Some(now_s);
            self.p.restarts_total = self.p.restarts_total.saturating_add(1);
            self.p.last_action = Some(("minerd restart".into(), now_s));
            return Action::RestartMinerd { chips: ripe };
        }
        self.p.awaiting_result = false;
        self.p.recovering_chips.clear();
        self.p.gave_up = true;
        self.p.gave_up_chips = ripe.clone();
        self.p.last_action = Some(("gave up".into(), now_s));
        Action::GiveUp { chips: ripe }
    }

    pub fn status(&self) -> DeadChipStatus {
        let dead_chips: Vec<DeadChip> = (0..CHIPS)
            .filter_map(|i| {
                self.reasons[i].map(|reason| DeadChip {
                    chip: i as u8,
                    reason,
                    ticks: self.streak[i],
                })
            })
            .collect();
        let in_window = self
            .p
            .reinit_at
            .iter()
            .filter(|&&t| self.now_s.saturating_sub(t) < REINIT_WINDOW_S)
            .count() as u32;
        let state = if self.p.gave_up {
            "gave_up"
        } else if self.p.awaiting_result {
            "recovering"
        } else if !dead_chips.is_empty() {
            "watching"
        } else {
            "ok"
        };
        let list = |v: &[u8]| v.iter().map(|c| format!("#{c}")).collect::<Vec<_>>().join(", ");
        let message = match state {
            "gave_up" => format!(
                "Chip {} stopped responding. Automatic recovery tried {} chain re-init(s) and a minerd \
                 restart and has stopped. Reboot the miner to recover it.",
                list(&self.p.gave_up_chips),
                in_window
            ),
            "recovering" => format!(
                "Recovery step ran ({}); checking the chips again after warmup.",
                self.p.last_action.as_ref().map_or("", |(w, _)| w.as_str())
            ),
            "watching" => {
                let ids: Vec<u8> = dead_chips.iter().map(|d| d.chip).collect();
                format!("Chip {} not responding; re-init if it stays that way.", list(&ids))
            }
            _ => "All chips responding.".to_string(),
        };
        DeadChipStatus {
            state: state.to_string(),
            dead_chips,
            reinits_total: self.p.reinits_total,
            restarts_total: self.p.restarts_total,
            recovered_total: self.p.recovered_total,
            reinits_in_window: in_window,
            max_reinits_in_window: MAX_REINITS as u32,
            gave_up: self.p.gave_up,
            gave_up_chips: self.p.gave_up_chips.clone(),
            last_action: self.p.last_action.as_ref().map(|(w, _)| w.clone()),
            last_action_age_s: self.p.last_action.as_ref().map(|(_, t)| self.now_s.saturating_sub(*t)),
            message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok() -> ChipReading {
        ChipReading { temp_c: 58.0, volt_mv: 320.0, ghsspd: 510.0, spd_dh: 2.0 }
    }

    /// Chip 10 as captured at 15:51 EST on .11.
    fn chip10_dead() -> ChipReading {
        ChipReading { temp_c: -273.0, volt_mv: 0.0, ghsspd: 0.0, spd_dh: 100.0 }
    }

    fn chain(dead: &[usize]) -> Vec<ChipReading> {
        (0..CHIPS).map(|i| if dead.contains(&i) { chip10_dead() } else { ok() }).collect()
    }

    /// Ticks every 15 s from `t` until an action other than None, or `max`.
    fn run(g: &mut DeadChipGuard, t: &mut u64, chips: &[ChipReading], max: u32) -> Action {
        for _ in 0..max {
            *t += 15;
            let a = g.tick(*t, chips, true);
            if a != Action::None {
                return a;
            }
        }
        Action::None
    }

    #[test]
    fn reasons_match_the_chip10_capture() {
        assert_eq!(dead_reason(Some(&chip10_dead()), true), Some(DeadReason::NoTelemetry));
        assert_eq!(dead_reason(Some(&ok()), true), None);
        assert_eq!(dead_reason(None, true), Some(DeadReason::Missing));
        let nohash = ChipReading { ghsspd: 0.0, spd_dh: 100.0, ..ok() };
        assert_eq!(dead_reason(Some(&nohash), true), Some(DeadReason::NoHash));
        // First SmartSpeed window: every chip 0 GH/s / 100 % by formula.
        assert_eq!(dead_reason(Some(&nohash), false), None);
        let nan = ChipReading { temp_c: f32::NAN, ..ok() };
        assert_eq!(dead_reason(Some(&nan), true), Some(DeadReason::NoTelemetry));
        let low_rate = ChipReading { ghsspd: 0.0, spd_dh: 60.0, ..ok() };
        assert_eq!(dead_reason(Some(&low_rate), true), None, "100 % fail is required");
    }

    #[test]
    fn nothing_is_judged_during_warmup_or_while_not_mining() {
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let dead = chain(&[10]);
        let mut t = 0;
        // 11 ticks = 165 s < 180 s warmup.
        for _ in 0..11 {
            t += 15;
            assert_eq!(g.tick(t, &dead, true), Action::None);
        }
        assert_eq!(g.status().state, "watching", "the chip is shown, not acted on");
        for _ in 0..20 {
            t += 15;
            assert_eq!(g.tick(t, &dead, false), Action::None);
        }
        assert_eq!(g.status().state, "ok");
    }

    #[test]
    fn a_dead_chip_after_warmup_triggers_a_reinit_after_n_ticks() {
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = WARMUP_S;
        let good = chain(&[]);
        assert_eq!(run(&mut g, &mut t, &good, 40), Action::None);
        let start = t;
        let a = run(&mut g, &mut t, &chain(&[10]), 40);
        assert_eq!(a, Action::Reinit { chips: vec![10] });
        assert_eq!((t - start) / 15, u64::from(DEAD_TICKS));
        assert_eq!(g.recovering_chips(), &[10], "the override check ignores chip 10 meanwhile");
        let s = g.status();
        assert_eq!(s.state, "recovering");
        assert_eq!((s.reinits_total, s.reinits_in_window), (1, 1));
        // Warmup again, then the chip is back: one recovery counted.
        let a = run(&mut g, &mut t, &good, 40);
        assert_eq!(a, Action::Recovered);
        assert!(g.recovering_chips().is_empty());
        let s = g.status();
        assert_eq!((s.state.as_str(), s.recovered_total), ("ok", 1));
    }

    #[test]
    fn two_failed_reinits_escalate_to_a_restart_then_give_up() {
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = 0;
        let dead = chain(&[10]);
        assert_eq!(run(&mut g, &mut t, &dead, 100), Action::Reinit { chips: vec![10] });
        assert_eq!(run(&mut g, &mut t, &dead, 100), Action::Reinit { chips: vec![10] });
        assert_eq!(run(&mut g, &mut t, &dead, 100), Action::RestartMinerd { chips: vec![10] });

        // minerd restarts: a new guard from the saved text.
        let saved = Persisted::from_text(&g.persisted().to_text());
        assert_eq!(&saved, g.persisted());
        let mut g = DeadChipGuard::new(t + 10, saved);
        t += 10;
        assert_eq!(run(&mut g, &mut t, &dead, 100), Action::GiveUp { chips: vec![10] });
        let s = g.status();
        assert!(s.gave_up);
        assert_eq!(s.state, "gave_up");
        assert_eq!(s.gave_up_chips, vec![10]);
        assert!(g.recovering_chips().is_empty(), "after giving up the override check sees the chip again");
        assert_eq!((s.reinits_total, s.restarts_total), (2, 1));
        assert!(s.message.contains("#10") && s.message.contains("Reboot"), "{}", s.message);
        // Stopped: no more actions however long it stays dead.
        assert_eq!(run(&mut g, &mut t, &dead, 200), Action::None);
        // A manual reset re-arms it.
        g.reset_flag(t);
        assert_eq!(g.status().state, "watching");
        assert_eq!(run(&mut g, &mut t, &dead, 100), Action::Reinit { chips: vec![10] });
    }

    #[test]
    fn reinits_are_rate_limited_to_three_in_thirty_minutes() {
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = 0;
        let good = chain(&[]);
        // A chip that drops, recovers after each re-init, and drops again.
        for _ in 0..MAX_REINITS {
            assert!(matches!(run(&mut g, &mut t, &chain(&[3]), 100), Action::Reinit { .. }));
            assert_eq!(run(&mut g, &mut t, &good, 100), Action::Recovered);
        }
        assert!(t < REINIT_WINDOW_S);
        assert_eq!(
            run(&mut g, &mut t, &chain(&[3]), 100),
            Action::RestartMinerd { chips: vec![3] },
            "a 4th drop inside 30 min escalates"
        );
        assert_eq!(run(&mut g, &mut t, &good, 100), Action::Recovered);
        // Past the window the budget is back.
        t += REINIT_WINDOW_S;
        g.note_chain_reset(t);
        assert!(matches!(run(&mut g, &mut t, &chain(&[3]), 100), Action::Reinit { .. }));
        assert_eq!(g.status().recovered_total, 4);
    }

    #[test]
    fn a_missing_chip_and_a_whole_idle_chain() {
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = 0;
        let eleven: Vec<ChipReading> = chain(&[]).into_iter().take(11).collect();
        assert_eq!(run(&mut g, &mut t, &eleven, 100), Action::Reinit { chips: vec![11] });
        // Every chip at 0 GH/s with good telemetry is a chain without work,
        // not 12 dead chips.
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = 0;
        let nojob: Vec<ChipReading> =
            (0..CHIPS).map(|_| ChipReading { ghsspd: 0.0, spd_dh: 100.0, ..ok() }).collect();
        assert_eq!(run(&mut g, &mut t, &nojob, 100), Action::None);
        // A status without any chip is not 12 missing chips either.
        assert_eq!(run(&mut g, &mut t, &[], 100), Action::None);
    }

    #[test]
    fn a_majority_of_dead_chips_is_left_to_the_chain_stall_guard() {
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = 0;
        // The .12 stall: every chip but #1 without telemetry.
        let stalled = chain(&[0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(run(&mut g, &mut t, &stalled, 200), Action::None);
        assert_eq!(g.status().dead_chips.len(), 11, "still shown");
        let seven = chain(&[0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(run(&mut g, &mut t, &seven, 200), Action::None);
        // Six dead chips is still the dead-chip guard's job.
        let six = chain(&[0, 1, 2, 3, 4, 5]);
        assert!(matches!(run(&mut g, &mut t, &six, 200), Action::Reinit { .. }));
        // Only five chips enumerated: seven missing.
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = 0;
        let five: Vec<ChipReading> = chain(&[]).into_iter().take(5).collect();
        assert_eq!(run(&mut g, &mut t, &five, 200), Action::None);
    }

    #[test]
    fn a_settings_change_restarts_the_warmup() {
        let mut g = DeadChipGuard::new(0, Persisted::default());
        let mut t = WARMUP_S;
        let dead = chain(&[10]);
        for _ in 0..(DEAD_TICKS - 1) {
            t += 15;
            assert_eq!(g.tick(t, &dead, true), Action::None);
        }
        g.note_chain_reset(t);
        let start = t;
        let a = run(&mut g, &mut t, &dead, 100);
        assert!(matches!(a, Action::Reinit { .. }));
        assert!(t - start >= WARMUP_S);
    }

    #[test]
    fn persisted_text_round_trips_and_ignores_junk() {
        let p = Persisted {
            reinit_at: vec![100, 900],
            restart_at: Some(1200),
            reinits_total: 5,
            restarts_total: 1,
            recovered_total: 4,
            failed_in_a_row: 1,
            awaiting_result: true,
            gave_up: true,
            gave_up_chips: vec![5, 10],
            recovering_chips: vec![10],
            last_action: Some(("minerd restart".into(), 1200)),
        };
        assert_eq!(Persisted::from_text(&p.to_text()), p);
        assert_eq!(Persisted::from_text("garbage\nreinit_at=x,7\n").reinit_at, vec![7]);
        assert_eq!(Persisted::from_text(""), Persisted::default());
    }
}
