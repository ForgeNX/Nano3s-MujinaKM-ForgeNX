//! Canaan's official Avalon Nano 3S operating rows and the two pieces of
//! Canaan's control loop the firmware reuses: the FIT_POUT rail walk toward a
//! row's power target, and one-grid-step-at-a-time rail writes.
//!
//! Source: canaan_sdk_for_linux v1.1.2-alpha, `board_cali_nano3s.h`
//! (`{max_pout, temp, volt, pll_start, pll_interval}`) and `pout_reg.c`
//! (FIT_POUT: one 26 mV DC-DC step per 5 s tick toward `max_pout`, band
//! -2/+1 W, rail limited to VOL_MIN..VOL_MAX).
//!
//! The row voltage is Canaan's *seed*. A factory-calibrated unit carries
//! `/data/factory/hashrate_cali.ini` and its seed is close to the final rail;
//! an uncalibrated unit (Ryan's has no cali file) needs FIT_POUT to climb.
//! Measured on that unit: Low 174 MHz settled at ~3756 mV, Mid 302 at ~3834,
//! High 396 at ~3990 (VOL_MAX). The bare seeds (3200/3300/3450) do not hash.
//!
//! Everything here is pure (no IPC, no files) so it tests on the host, and
//! nothing is Nano-specific beyond the row table: another Canaan board plugs
//! in its own rows.
#![allow(dead_code)]

use std::time::{Duration, Instant};

use super::a3197s::{DCDC_STEP_MV, DCDC_VOL_REF_MV, RAIL_FORBIDDEN_MV, RAIL_MAX_MV, RAIL_MIN_MV};

/// One row of Canaan's `board_cali_nano3s.h`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CanaanRow {
    pub name: &'static str,
    /// FIT_POUT power target (W, INA226 input power).
    pub power_w: f32,
    /// Chip temperature target (C).
    pub temp_c: f32,
    /// Seed rail voltage (mV).
    pub mv: u16,
    /// PLL0 start (MHz). PLL1..3 sit `interval_mhz` apart above it.
    pub pll_mhz: u32,
    pub interval_mhz: u32,
}

impl CanaanRow {
    /// The four PLL domains: base, +20, +40, +60.
    pub(crate) fn domains(&self) -> [u32; 4] {
        self.domains_const()
    }

    pub(crate) const fn domains_const(&self) -> [u32; 4] {
        let b = self.pll_mhz;
        let i = self.interval_mhz;
        [b, b + i, b + 2 * i, b + 3 * i]
    }
}

pub(crate) const ROW_LOW: CanaanRow =
    CanaanRow { name: "low", power_w: 62.0, temp_c: 80.0, mv: 3200, pll_mhz: 174, interval_mhz: 20 };
pub(crate) const ROW_MID: CanaanRow =
    CanaanRow { name: "mid", power_w: 95.0, temp_c: 85.0, mv: 3300, pll_mhz: 302, interval_mhz: 20 };
pub(crate) const ROW_HIGH: CanaanRow =
    CanaanRow { name: "high", power_w: 133.0, temp_c: 90.0, mv: 3450, pll_mhz: 396, interval_mhz: 20 };

/// Low / Mid / High, in rising power order.
pub(crate) const ROWS: [CanaanRow; 3] = [ROW_LOW, ROW_MID, ROW_HIGH];

/// Canaan's aging pass sweeps +/-6 MHz up to 6 times around `pll_start`.
pub(crate) const AGING_STEP_MHZ: u32 = 6;
pub(crate) const AGING_MAX_STEPS: u32 = 6;

/// Lowest / highest clock the Canaan V/F data covers, aging included.
pub(crate) const VF_MIN_MHZ: u32 = ROW_LOW.pll_mhz;
pub(crate) const VF_MAX_MHZ: u32 = ROW_HIGH.pll_mhz + AGING_STEP_MHZ * AGING_MAX_STEPS;

/// FIT_POUT tick and band (pout_reg.c).
pub(crate) const FIT_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const FIT_BAND_BELOW_W: f64 = 2.0;
pub(crate) const FIT_BAND_ABOVE_W: f64 = 1.0;

/// Our continuous board cap on the factory 140 W EPR supply. Canaan's High
/// row says 133 W; this build stops at 130 W, leaving 7 W to the 137 W trip.
/// MaxHash, the High preset and FIT_POUT all stop here. A user PSU override
/// (aftermarket/custom supply) replaces this cap with its own value.
pub(crate) const FACTORY_CAP_W: f64 = 130.0;
/// PD contract at which [`FACTORY_CAP_W`] applies: the 28 V EPR tier, which is
/// always exactly 5 A (140 W). Smaller contracts keep IxTech's 80 % rule.
pub(crate) const EPR_CONTRACT_W: f64 = 140.0;
/// After FIT_POUT has stepped down once, the rail only rises again when power
/// falls this fraction of the goal below it. One 26 mV step moves ~2.9 % of
/// board power (P ~ V^4.4 measured on this unit). ixcanaan.2 used 4.5 %
/// (124.15 W at the 130 W cap); a single INA226 dip to ~123.9 W re-armed
/// and the rail hunted 3938 <-> 3964 mV. 7.5 % (120.25 W) sits more than
/// two noisy dips below the cap, together with a 6-sample average.
pub(crate) const FIT_REARM_FRACTION: f64 = 0.075;
/// INA226 samples averaged for the FIT_POUT decision (except an immediate
/// step-down when the latest reading is already over the cap).
pub(crate) const FIT_POWER_SAMPLES: usize = 6;
/// After a FIT move, wait this many fresh INA samples before the next
/// down-step so the lagging mean cannot walk Mid through 3782 mV.
pub(crate) const FIT_HOLDOFF_SAMPLES: usize = FIT_POWER_SAMPLES;

/// High-row minimum commanded rail (mV). ixcanaan.4 held 3938 mV at 396 MHz
/// and dropped chips; ixcanaan.5 floored only pll0 >= 396, so shedding
/// 396->390 let FIT step to 3938. 384 MHz is the second 6 MHz shed step
/// (396-12) and is still above Mid's maximum offset clock (302+50 = 352),
/// so Mid can still settle near 3834 mV.
pub(crate) const HIGH_MIN_RAIL_MV: i32 = 3964;
/// pll0 at or above this uses [`HIGH_MIN_RAIL_MV`]. Covers High 396 and
/// the first two shed steps (390, 384).
pub(crate) const HIGH_FLOOR_MIN_PLL_MHZ: u32 = 384;
pub(crate) const CLOCK_SHED_MIN_MHZ: u32 = ROW_MID.pll_mhz;
pub(crate) const CLOCK_SHED_STEP_MHZ: u32 = AGING_STEP_MHZ;

/// Descending pll0 thresholds: first match wins. Mid/Low stay on FIT_MIN_MV.
pub(crate) const MIN_RAIL_TABLE: &[(u32, i32)] = &[
    (HIGH_FLOOR_MIN_PLL_MHZ, HIGH_MIN_RAIL_MV),
    (0, FIT_MIN_MV),
];

/// Rail limits on the DC-DC grid: the first grid point at or above VOL_MIN
/// (3210) and VOL_MAX (3990).
pub(crate) const FIT_MIN_MV: i32 = grid_ceil(RAIL_MIN_MV as i32);
pub(crate) const FIT_MAX_MV: i32 = RAIL_MAX_MV as i32;

/// Spacing between single-step rail writes. rtos_core keeps ONE pending
/// SET_VOLTAGE_RAW and applies it once per worker pass, so writes 250 ms
/// apart were coalesced into one big jump (test.12b: 3964 -> 3808 and
/// 3496 -> 3808 in single i2c writes; test.11 hung right after a single
/// 3300 -> 3808 jump). FIT_POUT's 5 s steps always landed one by one.
pub(crate) const RAIL_STEP_INTERVAL: Duration = Duration::from_millis(2500);

/// Rail rtos_core leaves after chain bring-up (stage6, main.c).
pub(crate) const RTOS_BRINGUP_MV: i32 = 3496;

/// Rounds up onto the DC-DC grid (3600 +/- n*26).
pub(crate) const fn grid_ceil(mv: i32) -> i32 {
    let d = mv - DCDC_VOL_REF_MV;
    let n = if d >= 0 { (d + DCDC_STEP_MV - 1) / DCDC_STEP_MV } else { -((-d) / DCDC_STEP_MV) };
    DCDC_VOL_REF_MV + n * DCDC_STEP_MV
}

/// Nearest grid point.
pub(crate) fn grid_snap(mv: i32) -> i32 {
    let d = (mv - DCDC_VOL_REF_MV) as f64 / DCDC_STEP_MV as f64;
    DCDC_VOL_REF_MV + d.round() as i32 * DCDC_STEP_MV
}

/// One grid step from `mv` toward `dir` (+1/-1), skipping 3600 mV.
pub(crate) fn grid_step(mv: i32, dir: i32) -> i32 {
    let mut n = grid_snap(mv) + dir.signum() * DCDC_STEP_MV;
    if n == RAIL_FORBIDDEN_MV as i32 {
        n += dir.signum() * DCDC_STEP_MV;
    }
    n
}

/// One FIT_POUT decision: `Some(new_mv)` when the rail should move one step
/// toward `target_w`, `None` inside the -2/+1 W band or at a limit.
pub(crate) fn fit_pout_step(power_w: f64, target_w: f64, cur_mv: i32, lo_mv: i32, hi_mv: i32) -> Option<i32> {
    let mut backed_off = false;
    fit_pout_step_capped(power_w, target_w, f64::INFINITY, &mut backed_off, cur_mv, lo_mv, hi_mv)
}

/// FIT_POUT with the board cap and hysteresis. The goal is
/// `min(target_w, cap_w)`. When the cap is what limits it, power may not sit
/// above the cap at all (no +1 W band). Once a step down has happened
/// (`backed_off`, which the caller clears when the goal changes), the rail
/// only rises again below `goal - FIT_REARM_FRACTION * goal`, so it settles
/// instead of hunting across the goal.
pub(crate) fn fit_pout_step_capped(
    power_w: f64,
    target_w: f64,
    cap_w: f64,
    backed_off: &mut bool,
    cur_mv: i32,
    lo_mv: i32,
    hi_mv: i32,
) -> Option<i32> {
    if !(power_w > 0.0) || !target_w.is_finite() {
        return None;
    }
    let capped = cap_w.is_finite() && target_w >= cap_w;
    let goal = if capped { cap_w } else { target_w };
    let above = if capped { 0.0 } else { FIT_BAND_ABOVE_W };
    let below = if *backed_off { (goal * FIT_REARM_FRACTION).max(FIT_BAND_BELOW_W) } else { FIT_BAND_BELOW_W };
    let dir = if power_w > goal + above {
        *backed_off = true;
        -1
    } else if power_w < goal - below {
        1
    } else {
        return None;
    };
    let next = grid_step(cur_mv, dir);
    if next > hi_mv || next < lo_mv {
        return None;
    }
    Some(next)
}

/// Mean of up to the last [`FIT_POWER_SAMPLES`] positive readings.
pub(crate) fn fit_mean_power(window: &[f64]) -> Option<f64> {
    let v: Vec<f64> = window.iter().copied().filter(|p| *p > 0.0).collect();
    if v.is_empty() {
        None
    } else {
        Some(v.iter().sum::<f64>() / v.len() as f64)
    }
}

/// Power used for a FIT_POUT decision. If the cap is what limits the goal
/// and the latest reading is already over it, use that reading so the rail
/// steps down immediately and never sits above 130 W. Otherwise use the
/// window mean so a single noisy dip does not re-arm.
pub(crate) fn fit_decision_power(latest: f64, window: &[f64], cap_w: f64, target_w: f64) -> f64 {
    let capped = cap_w.is_finite() && target_w >= cap_w;
    if capped && latest > cap_w {
        latest
    } else {
        fit_mean_power(window).unwrap_or(latest)
    }
}

/// Minimum commanded rail for domain-0 clock `pll0`.
pub(crate) fn min_rail_mv_for_pll0(pll0: u32) -> i32 {
    for &(mhz, mv) in MIN_RAIL_TABLE {
        if pll0 >= mhz {
            return mv;
        }
    }
    FIT_MIN_MV
}

/// Fastest clock on the chain: domain 0 plus the largest positive per-chip
/// offset. The High floor protects every chip, not only the base clock.
pub(crate) fn max_chip_clock_mhz(pll0: u32, offsets: &[i16]) -> u32 {
    let up = offsets.iter().copied().max().unwrap_or(0).max(0) as u32;
    pll0.saturating_add(up)
}

/// Minimum commanded rail for the chain's fastest chip.
pub(crate) fn min_rail_mv_for_chain(pll0: u32, offsets: &[i16]) -> i32 {
    min_rail_mv_for_pll0(max_chip_clock_mhz(pll0, offsets))
}

/// Why a manual setpoint breaks the High floor, if it does: any chip at
/// [`HIGH_FLOOR_MIN_PLL_MHZ`] or more needs [`HIGH_MIN_RAIL_MV`].
pub(crate) fn high_floor_error(pll0: u32, offsets: &[i16], rail_mv: i32) -> Option<String> {
    let need = min_rail_mv_for_chain(pll0, offsets);
    if rail_mv >= need {
        return None;
    }
    let fastest = max_chip_clock_mhz(pll0, offsets);
    let who = if fastest == pll0 {
        format!("{pll0} MHz")
    } else {
        format!("{pll0} MHz with a chip at {fastest} MHz")
    };
    Some(format!(
        "{who} needs a core rail of at least {need} mV (requested {rail_mv} mV): chips dropped below \
         {HIGH_MIN_RAIL_MV} mV at {HIGH_FLOOR_MIN_PLL_MHZ} MHz and above. Raise the voltage or lower \
         the clock below {HIGH_FLOOR_MIN_PLL_MHZ} MHz"
    ))
}

/// Per-chip offsets limited so no chip reaches [`HIGH_FLOOR_MIN_PLL_MHZ`]
/// while the rail is below [`HIGH_MIN_RAIL_MV`]. Only raises are limited;
/// a base clock already at the floor is the rail floor's job.
pub(crate) fn cap_offsets_for_rail<const N: usize>(pll0: u32, offsets: [i16; N], rail_mv: i32) -> [i16; N] {
    if rail_mv >= HIGH_MIN_RAIL_MV || pll0 >= HIGH_FLOOR_MIN_PLL_MHZ {
        return offsets;
    }
    let max_up = (HIGH_FLOOR_MIN_PLL_MHZ - 1 - pll0).min(i16::MAX as u32) as i16;
    offsets.map(|o| o.min(max_up))
}

pub(crate) fn fit_in_holdoff(samples_since_step: usize, latest_w: f64, cap_w: f64) -> bool {
    samples_since_step < FIT_HOLDOFF_SAMPLES && !(latest_w > cap_w)
}

pub(crate) fn shed_clock(pll0: u32) -> u32 {
    pll0.saturating_sub(CLOCK_SHED_STEP_MHZ).max(CLOCK_SHED_MIN_MHZ)
}

pub(crate) fn restore_clock(pll0: u32, pll0_target: u32) -> u32 {
    (pll0 + CLOCK_SHED_STEP_MHZ).min(pll0_target)
}

/// FIT (or the no-target 137 W safety trip) move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FitMove {
    Hold,
    Rail(i32),
    Clock(u32),
}

/// One FIT decision that never breaks the clock's rail floor. If a down
/// step would go below the floor, shed domain 0 instead (not below Mid
/// 302). Restore clock under the re-arm band only after the rail is at
/// the next clock's floor.
pub(crate) fn fit_decide(
    latest_w: f64,
    window: &[f64],
    target_w: f64,
    cap_w: f64,
    backed_off: &mut bool,
    cur_mv: i32,
    pll0: u32,
    pll0_target: u32,
    samples_since_step: usize,
) -> FitMove {
    if fit_in_holdoff(samples_since_step, latest_w, cap_w) {
        return FitMove::Hold;
    }
    let decision_w = fit_decision_power(latest_w, window, cap_w, target_w);
    let floor = min_rail_mv_for_pll0(pll0);
    match fit_pout_step_capped(
        decision_w,
        target_w,
        cap_w,
        backed_off,
        cur_mv,
        FIT_MIN_MV,
        FIT_MAX_MV,
    ) {
        Some(next) if next < cur_mv && next < floor => {
            let shed = shed_clock(pll0);
            if shed < pll0 {
                FitMove::Clock(shed)
            } else {
                FitMove::Hold
            }
        }
        Some(next) if next > cur_mv && pll0 < pll0_target => {
            let want = (pll0 + CLOCK_SHED_STEP_MHZ).min(pll0_target);
            let need = min_rail_mv_for_pll0(want);
            if cur_mv < need {
                FitMove::Rail(grid_step(cur_mv, 1).min(need).max(cur_mv))
            } else {
                FitMove::Clock(restore_clock(pll0, pll0_target))
            }
        }
        Some(next) => FitMove::Rail(next),
        None if pll0 < pll0_target => {
            let want = (pll0 + CLOCK_SHED_STEP_MHZ).min(pll0_target);
            let need = min_rail_mv_for_pll0(want);
            let rearm = {
                let capped = cap_w.is_finite() && target_w >= cap_w;
                let goal = if capped { cap_w } else { target_w };
                goal * (1.0 - FIT_REARM_FRACTION)
            };
            if decision_w < rearm {
                if cur_mv < need {
                    FitMove::Rail(grid_step(cur_mv, 1).min(need).max(cur_mv))
                } else {
                    FitMove::Clock(restore_clock(pll0, pll0_target))
                }
            } else {
                FitMove::Hold
            }
        }
        None => FitMove::Hold,
    }
}

/// No-target (and power-target) 137 W-style trip: one 26 mV step down if
/// it stays at or above the clock floor, otherwise shed domain 0.
pub(crate) fn safety_trip_decide(power_w: f64, ceiling_w: f64, cur_mv: i32, pll0: u32) -> FitMove {
    if !(power_w > ceiling_w) {
        return FitMove::Hold;
    }
    let floor = min_rail_mv_for_pll0(pll0);
    let next = grid_step(cur_mv, -1);
    if next >= floor && next < cur_mv {
        FitMove::Rail(next)
    } else if pll0 > CLOCK_SHED_MIN_MHZ {
        FitMove::Clock(shed_clock(pll0))
    } else {
        FitMove::Hold
    }
}

/// Canaan's V/F line: seed voltage at `freq_mhz`, linear between rows and
/// extended with the end slopes.
pub(crate) fn canaan_vf_mv(rows: &[CanaanRow; 3], freq_mhz: f32) -> f32 {
    let pt = |r: &CanaanRow| (r.pll_mhz as f32, r.mv as f32);
    let (a, b, c) = (pt(&rows[0]), pt(&rows[1]), pt(&rows[2]));
    let lerp = |p: (f32, f32), q: (f32, f32), f: f32| p.1 + (q.1 - p.1) * (f - p.0) / (q.0 - p.0);
    if freq_mhz <= b.0 { lerp(a, b, freq_mhz) } else { lerp(b, c, freq_mhz) }
}

/// How far this unit's working rail sits above Canaan's seed line, from a
/// point known to hash. Rows from a factory cali file give ~0; Ryan's
/// uncalibrated unit measured +540..+556 mV at all three rows.
pub(crate) fn unit_vf_offset_mv(rows: &[CanaanRow; 3], freq_mhz: f32, rail_mv: i32) -> i32 {
    (rail_mv as f32 - canaan_vf_mv(rows, freq_mhz)).round() as i32
}

/// Offset used before this unit has a measured clean point: a calibrated
/// unit trusts its rows (0); an uncalibrated one starts at the low end of
/// what Ryan's unit measured, so FIT/the tuner only ever has to climb a
/// little rather than drop the chain into a non-hashing point.
pub(crate) const UNCALIBRATED_VF_OFFSET_MV: i32 = 520;
pub(crate) const MAX_VF_OFFSET_MV: i32 = 700;

/// Rail for `freq_mhz` on the unit's V/F line, on the grid and inside the
/// rail limits.
pub(crate) fn unit_vf_mv(rows: &[CanaanRow; 3], freq_mhz: f32, offset_mv: i32) -> i32 {
    let mv = canaan_vf_mv(rows, freq_mhz).round() as i32 + offset_mv.clamp(0, MAX_VF_OFFSET_MV);
    let mut g = grid_ceil(mv);
    if g == RAIL_FORBIDDEN_MV as i32 {
        g += DCDC_STEP_MV;
    }
    g.clamp(FIT_MIN_MV, FIT_MAX_MV)
}

/// Decodes the DC-DC VOUT code (i2c-3 0x48 reg 0xF8): `3600 + n*26`, bit 7
/// set = below 3600.
pub(crate) fn decode_dcdc_code(code: u8) -> i32 {
    let n = (code & 0x7f) as i32 * DCDC_STEP_MV;
    if code & 0x80 != 0 { DCDC_VOL_REF_MV - n } else { DCDC_VOL_REF_MV + n }
}

/// Walks the rail to a requested value one grid step per
/// [`RAIL_STEP_INTERVAL`]. `cur` is the last *confirmed* applied value;
/// `poll` never advances it. A failed or un-applied write must `nack`
/// or `confirm` the readback so recorded state matches the rail.
#[derive(Clone, Debug)]
pub(crate) struct RailStepper {
    /// Last confirmed applied value.
    cur: i32,
    target: i32,
    inflight: Option<i32>,
    sent_at: Option<Instant>,
    next_at: Option<Instant>,
}

impl RailStepper {
    pub(crate) fn new(seed_mv: i32) -> Self {
        let s = grid_snap(seed_mv);
        Self {
            cur: s,
            target: s,
            inflight: None,
            sent_at: None,
            next_at: None,
        }
    }

    /// Re-learns where the rail really is (startup, after a chain re-init).
    pub(crate) fn reseed(&mut self, mv: i32) {
        self.cur = grid_snap(mv);
        self.inflight = None;
        self.sent_at = None;
        self.next_at = None;
    }

    /// Asks for `mv`; the walk starts on the next [`Self::poll`].
    pub(crate) fn request(&mut self, mv: i32) {
        let mut t = grid_snap(mv);
        if t == RAIL_FORBIDDEN_MV as i32 {
            t += if t <= self.cur { -DCDC_STEP_MV } else { DCDC_STEP_MV };
        }
        self.target = t;
    }

    pub(crate) fn current(&self) -> i32 {
        self.cur
    }

    pub(crate) fn target(&self) -> i32 {
        self.target
    }

    pub(crate) fn inflight(&self) -> Option<i32> {
        self.inflight
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.cur == self.target && self.inflight.is_none()
    }

    /// Next single-step write, if one is due and nothing is in flight.
    /// Does not advance `cur` — call [`confirm`] or [`nack`] after the write.
    pub(crate) fn poll(&mut self, now: Instant) -> Option<i32> {
        if self.inflight.is_some() || self.cur == self.target {
            return None;
        }
        if let Some(t) = self.next_at
            && now < t
        {
            return None;
        }
        let dir = (self.target - self.cur).signum();
        let mut next = grid_step(self.cur, dir);
        if (dir > 0 && next > self.target) || (dir < 0 && next < self.target) {
            next = self.target;
        }
        self.inflight = Some(next);
        self.sent_at = Some(now);
        self.next_at = Some(now + RAIL_STEP_INTERVAL);
        Some(next)
    }

    /// The write was applied (or a DC-DC readback showed this value).
    /// Syncs `cur` to the readback even if it differs from the request.
    pub(crate) fn confirm(&mut self, applied_mv: i32, now: Instant) {
        self.cur = grid_snap(applied_mv);
        self.inflight = None;
        self.sent_at = None;
        self.next_at = Some(now + RAIL_STEP_INTERVAL);
    }

    /// The write failed or was never applied; keep `cur` and retry later.
    pub(crate) fn nack(&mut self, now: Instant) {
        self.inflight = None;
        self.sent_at = None;
        self.next_at = Some(now + RAIL_STEP_INTERVAL);
    }

    pub(crate) fn inflight_timed_out(&self, now: Instant, timeout: Duration) -> bool {
        self.inflight.is_some()
            && self
                .sent_at
                .is_some_and(|sent| now.saturating_duration_since(sent) >= timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_canaan_board_cali_nano3s() {
        assert_eq!(ROW_LOW.domains(), [174, 194, 214, 234]);
        assert_eq!(ROW_MID.domains(), [302, 322, 342, 362]);
        assert_eq!(ROW_HIGH.domains(), [396, 416, 436, 456]);
        assert_eq!([ROW_LOW.mv, ROW_MID.mv, ROW_HIGH.mv], [3200, 3300, 3450]);
        assert_eq!([ROW_LOW.power_w, ROW_MID.power_w, ROW_HIGH.power_w], [62.0, 95.0, 133.0]);
        assert_eq!([ROW_LOW.temp_c, ROW_MID.temp_c, ROW_HIGH.temp_c], [80.0, 85.0, 90.0]);
        assert_eq!((VF_MIN_MHZ, VF_MAX_MHZ), (174, 432));
        assert_eq!((FIT_MIN_MV, FIT_MAX_MV), (3210, 3990));
    }

    #[test]
    fn grid_and_forbidden_point() {
        assert_eq!(grid_step(3574, 1), 3626);
        assert_eq!(grid_step(3626, -1), 3574);
        assert_eq!(grid_step(3808, 1), 3834);
        assert_eq!(grid_snap(3300), 3288);
        assert_eq!(grid_ceil(3300), 3314);
        assert_eq!(decode_dcdc_code(0x0a), 3860);
        assert_eq!(decode_dcdc_code(0x8b), 3314);
    }

    #[test]
    fn fit_pout_band_and_limits() {
        // Under target by more than 2 W: up one step.
        assert_eq!(fit_pout_step(90.0, 95.0, 3808, FIT_MIN_MV, FIT_MAX_MV), Some(3834));
        // Inside -2/+1: hold.
        assert_eq!(fit_pout_step(93.5, 95.0, 3808, FIT_MIN_MV, FIT_MAX_MV), None);
        assert_eq!(fit_pout_step(95.9, 95.0, 3808, FIT_MIN_MV, FIT_MAX_MV), None);
        // Over by more than 1 W: down.
        assert_eq!(fit_pout_step(96.5, 95.0, 3808, FIT_MIN_MV, FIT_MAX_MV), Some(3782));
        // At VOL_MAX: no further climb (High on Ryan's unit tops out at 3990).
        assert_eq!(fit_pout_step(128.0, 133.0, 3990, FIT_MIN_MV, FIT_MAX_MV), None);
        // Never across 3600.
        assert_eq!(fit_pout_step(50.0, 62.0, 3574, FIT_MIN_MV, FIT_MAX_MV), Some(3626));
        // No reading, no move.
        assert_eq!(fit_pout_step(0.0, 62.0, 3700, FIT_MIN_MV, FIT_MAX_MV), None);
    }

    /// Toy unit: board power ~ V^4.4, 130 W at 3964 mV (one 26 mV step is
    /// ~3.8 W here). Walks High (target 133) under the 130 W cap and checks
    /// it settles at or under 130 W and stops moving.
    #[test]
    fn fit_pout_settles_under_the_cap_without_hunting() {
        let power = |mv: i32| 130.0 * (mv as f64 / 3964.0).powf(4.4);
        for (start_mv, ripple) in [(3756, 0.0), (3756, 0.8), (3990, 0.8)] {
            let mut mv = start_mv;
            let mut backed_off = false;
            let mut moves = Vec::new();
            for i in 0..200 {
                // deterministic +/- ripple on the INA226 reading
                let p = power(mv) + if i % 2 == 0 { ripple } else { -ripple };
                if let Some(n) =
                    fit_pout_step_capped(p, 133.0, FACTORY_CAP_W, &mut backed_off, mv, FIT_MIN_MV, FIT_MAX_MV)
                {
                    moves.push(i);
                    mv = n;
                }
            }
            assert!(power(mv) <= FACTORY_CAP_W + 1e-9, "start {start_mv}: settled {mv} mV = {:.1} W", power(mv));
            assert!(power(mv) >= FACTORY_CAP_W * (1.0 - FIT_REARM_FRACTION) - 4.0);
            assert!(moves.iter().all(|&i| i < 40), "start {start_mv}: still moving late: {moves:?}");
        }
    }

    #[test]
    fn fit_pout_below_the_cap_keeps_canaans_band() {
        let mut b = false;
        // Mid 95 W under a 130 W cap: same as plain FIT_POUT.
        assert_eq!(fit_pout_step_capped(95.9, 95.0, FACTORY_CAP_W, &mut b, 3808, FIT_MIN_MV, FIT_MAX_MV), None);
        assert_eq!(fit_pout_step_capped(96.5, 95.0, FACTORY_CAP_W, &mut b, 3808, FIT_MIN_MV, FIT_MAX_MV), Some(3782));
        assert!(b);
        // Backed off: 7.5 % of 95 W is 7.1 W, so 88 W holds and 87 W re-raises.
        assert_eq!(fit_pout_step_capped(92.5, 95.0, FACTORY_CAP_W, &mut b, 3782, FIT_MIN_MV, FIT_MAX_MV), None);
        assert_eq!(fit_pout_step_capped(88.0, 95.0, FACTORY_CAP_W, &mut b, 3782, FIT_MIN_MV, FIT_MAX_MV), None);
        assert_eq!(fit_pout_step_capped(87.0, 95.0, FACTORY_CAP_W, &mut b, 3782, FIT_MIN_MV, FIT_MAX_MV), Some(3808));
        // At the cap there is no +1 W band.
        let mut b = false;
        assert_eq!(fit_pout_step_capped(130.6, 133.0, 130.0, &mut b, 3964, FIT_MIN_MV, FIT_MAX_MV), Some(3938));
        // An aftermarket 140 W override leaves High's 133 W goal alone.
        let mut b = false;
        assert_eq!(fit_pout_step_capped(130.6, 133.0, 140.0, &mut b, 3964, FIT_MIN_MV, FIT_MAX_MV), Some(3990));
    }

    #[test]
    fn fit_decision_uses_the_mean_unless_over_the_cap() {
        // Six samples around 126 W: a 123.9 dip must not re-arm (cap 130).
        let win = [126.0, 125.5, 129.0, 123.9, 127.0, 126.2];
        let mean = fit_mean_power(&win).unwrap();
        assert!((mean - 126.266).abs() < 0.02, "{mean}");
        let d = fit_decision_power(123.9, &win, FACTORY_CAP_W, 133.0);
        assert!((d - mean).abs() < 1e-9);
        let mut b = true;
        assert_eq!(
            fit_pout_step_capped(d, 133.0, FACTORY_CAP_W, &mut b, 3938, FIT_MIN_MV, FIT_MAX_MV),
            None,
            "123.9 W dip under a 126 W mean must not climb"
        );
        // Instantaneous 130.3 W at the cap steps down even if the mean is under.
        let win2 = [128.0, 128.5, 129.0, 128.8, 129.2, 130.3];
        let d2 = fit_decision_power(130.3, &win2, FACTORY_CAP_W, 133.0);
        assert!((d2 - 130.3).abs() < 1e-9);
        let mut b = false;
        assert_eq!(
            fit_pout_step_capped(d2, 133.0, FACTORY_CAP_W, &mut b, 3964, FIT_MIN_MV, FIT_MAX_MV),
            Some(3938)
        );
    }

    #[test]
    fn vf_line_and_unit_offset() {
        assert_eq!(canaan_vf_mv(&ROWS, 174.0), 3200.0);
        assert_eq!(canaan_vf_mv(&ROWS, 302.0), 3300.0);
        assert_eq!(canaan_vf_mv(&ROWS, 396.0), 3450.0);
        // Ryan's measured working rails sit ~+540 above the line at every row.
        assert_eq!(unit_vf_offset_mv(&ROWS, 174.0, 3756), 556);
        assert_eq!(unit_vf_offset_mv(&ROWS, 302.0, 3834), 534);
        assert_eq!(unit_vf_offset_mv(&ROWS, 396.0, 3990), 540);
        let mid = unit_vf_mv(&ROWS, 302.0, UNCALIBRATED_VF_OFFSET_MV);
        assert!((3808..=3834).contains(&mid), "{mid}");
        assert_eq!(unit_vf_mv(&ROWS, 432.0, 600), FIT_MAX_MV);
        assert_eq!(unit_vf_mv(&ROWS, 174.0, 0), FIT_MIN_MV);
    }

    #[test]
    fn rail_stepper_never_jumps_and_paces_writes() {
        let t0 = Instant::now();
        let mut r = RailStepper::new(3300);
        r.request(3808);
        let mut writes = vec![];
        let mut now = t0;
        for _ in 0..400 {
            if let Some(mv) = r.poll(now) {
                writes.push((mv, now));
                r.confirm(mv, now);
            }
            now += Duration::from_millis(200);
        }
        assert_eq!(writes.last().unwrap().0, 3808);
        let mut prev = 3288;
        for w in writes.windows(2) {
            assert!(w[1].1 - w[0].1 >= RAIL_STEP_INTERVAL);
        }
        for (mv, _) in &writes {
            assert!((mv - prev).abs() <= 52, "{prev} -> {mv}"); // 52 only when skipping 3600
            assert_ne!(*mv, 3600);
            prev = *mv;
        }
        assert!(r.is_idle());
        r.request(3600);
        assert_eq!(r.target(), 3574);
    }

    #[test]
    fn rail_stepper_does_not_write_until_confirmed() {
        let t0 = Instant::now();
        let mut r = RailStepper::new(3496);
        r.request(3834);
        let first = r.poll(t0).expect("first step");
        assert_eq!(first, 3522);
        assert_eq!(r.current(), 3496);
        assert!(r.poll(t0 + RAIL_STEP_INTERVAL).is_none(), "no second write while inflight");
        r.confirm(first, t0 + RAIL_STEP_INTERVAL);
        assert_eq!(r.current(), 3522);
        assert_eq!(r.poll(t0 + RAIL_STEP_INTERVAL * 2), Some(3548));
    }

    #[test]
    fn rail_stepper_nack_keeps_recorded_at_last_applied() {
        let t0 = Instant::now();
        let mut r = RailStepper::new(3496);
        r.request(3548);
        assert_eq!(r.poll(t0), Some(3522));
        r.nack(t0);
        assert_eq!(r.current(), 3496);
        assert_eq!(r.poll(t0 + RAIL_STEP_INTERVAL), Some(3522));
    }

    #[test]
    fn rail_stepper_confirm_syncs_to_readback() {
        let t0 = Instant::now();
        let mut r = RailStepper::new(3496);
        r.request(3678);
        assert_eq!(r.poll(t0), Some(3522));
        // Readback jumped (coalesced apply); recorded state follows it.
        r.confirm(3548, t0);
        assert_eq!(r.current(), 3548);
        assert_eq!(r.poll(t0 + RAIL_STEP_INTERVAL), Some(3574));
    }

    #[test]
    fn boot_ramp_is_single_26mv_steps() {
        let t0 = Instant::now();
        let mut r = RailStepper::new(3496);
        r.request(3834);
        let mut writes = vec![];
        let mut now = t0;
        for _ in 0..80 {
            if let Some(mv) = r.poll(now) {
                writes.push(mv);
                r.confirm(mv, now);
            }
            now += RAIL_STEP_INTERVAL;
        }
        assert_eq!(writes[0], 3522);
        assert!(!writes.windows(2).any(|w| w[1] - w[0] > 52));
        assert!(!writes.windows(2).any(|w| w == [3548, 3678] || w == [3496, 3548]));
        assert_eq!(*writes.last().unwrap(), 3834);
    }

    #[test]
    fn high_clock_has_a_3964_floor() {
        assert_eq!(min_rail_mv_for_pll0(396), HIGH_MIN_RAIL_MV);
        assert_eq!(min_rail_mv_for_pll0(390), HIGH_MIN_RAIL_MV);
        assert_eq!(min_rail_mv_for_pll0(384), HIGH_MIN_RAIL_MV);
        // Mid 302 (and Mid +50 = 352) must stay free to settle near 3834.
        assert_eq!(min_rail_mv_for_pll0(352), FIT_MIN_MV);
        assert_eq!(min_rail_mv_for_pll0(302), FIT_MIN_MV);
        assert_eq!(min_rail_mv_for_pll0(174), FIT_MIN_MV);
    }

    #[test]
    fn the_high_floor_covers_every_chip_and_manual_setpoints() {
        assert_eq!(max_chip_clock_mhz(302, &[0, 50, -20]), 352);
        assert_eq!(max_chip_clock_mhz(396, &[-12, -6]), 396);
        assert_eq!(min_rail_mv_for_chain(350, &[0, 40]), HIGH_MIN_RAIL_MV);
        assert_eq!(min_rail_mv_for_chain(302, &[0, 50]), FIT_MIN_MV);
        // SPEC-AUDIT 2.4: a manual 390 MHz at 3834 mV was accepted.
        let e = high_floor_error(390, &[0; 12], 3834).unwrap();
        assert!(e.contains("3964") && e.contains("390 MHz"), "{e}");
        assert!(high_floor_error(390, &[0; 12], 3964).is_none());
        assert!(high_floor_error(384, &[0; 12], 3990).is_none());
        assert!(high_floor_error(378, &[0; 12], 3834).is_none());
        let e = high_floor_error(350, &[0, 0, 40], 3834).unwrap();
        assert!(e.contains("chip at 390 MHz"), "{e}");
        // The per-chip tuner may not lift a chip across 384 on a low rail.
        assert_eq!(cap_offsets_for_rail(350, [0, 50, -20], 3834), [0, 33, -20]);
        assert_eq!(cap_offsets_for_rail(350, [0, 50, -20], 3964), [0, 50, -20]);
        assert_eq!(cap_offsets_for_rail(302, [0, 50, 6], 3808), [0, 50, 6]);
    }

    #[test]
    fn fit_decide_sheds_clock_instead_of_breaking_the_high_floor() {
        let mut b = false;
        // 396/3964 over the cap: shed, do not write 3938.
        assert_eq!(
            fit_decide(130.2, &[130.2], 130.0, 130.0, &mut b, 3964, 396, 396, 6),
            FitMove::Clock(390)
        );
        // Already at 3990, over cap, floor 3964: rail down to 3964 is ok.
        b = true;
        assert_eq!(
            fit_decide(130.6, &[130.6], 130.0, 130.0, &mut b, 3990, 396, 396, 6),
            FitMove::Rail(3964)
        );
        // 390/3964 over cap: 390 is still floored at 3964, so shed to 384.
        b = true;
        assert_eq!(
            fit_decide(130.3, &[130.3], 130.0, 130.0, &mut b, 3964, 390, 396, 6),
            FitMove::Clock(384)
        );
        // 384/3964 over cap: still floored; shed toward Mid, not 3938.
        b = true;
        assert_eq!(
            fit_decide(130.3, &[130.3], 130.0, 130.0, &mut b, 3964, 384, 396, 6),
            FitMove::Clock(378)
        );
        // Mid 302 will not shed clock further; the rail may still step
        // down because Mid's floor is FIT_MIN_MV, not 3964.
        b = true;
        assert_eq!(
            fit_decide(130.3, &[130.3], 130.0, 130.0, &mut b, 3964, 302, 396, 6),
            FitMove::Rail(3938)
        );
        // Under re-arm at 390/3964: raise nothing (already at floor of next clock), restore 396.
        b = true;
        assert_eq!(
            fit_decide(118.0, &[118.0], 130.0, 130.0, &mut b, 3964, 390, 396, 6),
            FitMove::Clock(396)
        );
        // At 3938/390, restore needs the rail at 3964 first.
        b = true;
        assert_eq!(
            fit_decide(118.0, &[118.0], 130.0, 130.0, &mut b, 3938, 390, 396, 6),
            FitMove::Rail(3964)
        );
    }

    #[test]
    fn mid_holdoff_prevents_average_lag_overshoot() {
        let mut b = false;
        // Just stepped; mean still looks high because of lagging samples.
        assert_eq!(
            fit_decide(94.0, &[97.0, 97.0, 97.0, 97.0, 97.0, 94.0], 95.0, 130.0, &mut b, 3860, 302, 302, 1),
            FitMove::Hold
        );
        // After 6 fresh samples, a real over-target mean may step down.
        assert_eq!(
            fit_decide(96.5, &[96.5, 96.5, 96.5, 96.5, 96.5, 96.5], 95.0, 130.0, &mut b, 3860, 302, 302, 6),
            FitMove::Rail(3834)
        );
        // Instant over-cap still steps immediately, even in hold-off.
        b = false;
        assert_eq!(
            fit_decide(130.2, &[120.0], 130.0, 130.0, &mut b, 3964, 396, 396, 1),
            FitMove::Clock(390)
        );
    }

    #[test]
    fn safety_trip_honors_the_high_floor_and_sheds() {
        // Custom High, no power target, 137 W: do not write 3938.
        assert_eq!(
            safety_trip_decide(137.2, 137.0, 3964, 396),
            FitMove::Clock(390)
        );
        assert_eq!(
            safety_trip_decide(137.2, 137.0, 3964, 390),
            FitMove::Clock(384)
        );
        // Mid is free to step down toward FIT_MIN_MV.
        assert_eq!(
            safety_trip_decide(137.2, 137.0, 3834, 302),
            FitMove::Rail(3808)
        );
        // Under the ceiling: hold.
        assert_eq!(
            safety_trip_decide(120.0, 137.0, 3964, 396),
            FitMove::Hold
        );
        // At High floor already and at Mid clock: hold (cannot shed or drop).
        assert_eq!(
            safety_trip_decide(137.2, 137.0, 3964, 302),
            FitMove::Rail(3938) // Mid floor is FIT_MIN_MV, 3964-26=3938
        );
    }
}
