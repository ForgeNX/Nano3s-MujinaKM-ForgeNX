//! Nano 3S adapter for AutoTune.
//!
//! Everything here is pure (no IPC, no files) so it tests on the host without
//! the `nano3s` feature. `nano3s.rs::run_worker` owns the hardware side: it
//! builds [`Metrics`] with [`metrics_from_readings`], ticks [`AutoTune`], and
//! executes the returned [`AutoTuneCmd`]s over IPC.
#![allow(dead_code)]

use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::nano3s_canaan::{self as canaan, CanaanRow};
use super::nano3s_tuner_core::{
    AutoTuner, CapLimits, Metrics, SearchMemory, TuneAction, TuneEnvelope, TunePhase, TuneProfile, TuneSetpoint,
    TuneTarget,
};

/// How often the autotuner is evaluated. The status block of `run_worker`
/// runs on every IPC status refresh (~15 s per the existing comments); the
/// adapter gates on wall clock so a faster refresh cannot shorten a settle.
pub(crate) const AUTO_TUNE_TICK: Duration = Duration::from_secs(15);

/// Settle = 28 ticks x 15 s = 420 s. The hashrate is SmartSpeed's measured
/// pass count (`ghsspd`), one ~131 s window at a time; the first 9 ticks
/// (135 s) after a change are dropped (`AUTO_TUNE_JUDGE_SKIP_CYCLES`) so the
/// mean only holds windows measured entirely at the new point (~2.2 fresh
/// windows per judgement). IxTech's 20-tick settle reset at tick 5 (75 s)
/// and mixed in a window straddling the change: 3-5 % noise against a 3 %
/// improvement margin.
pub(crate) const AUTO_TUNE_SETTLE_CYCLES: u32 = 28;
pub(crate) const AUTO_TUNE_JUDGE_SKIP_CYCLES: u32 = 9;
/// One tick (15 s) between thermal back-off steps (spec: ~12-15 s).
pub(crate) const AUTO_TUNE_SAFETY_SETTLE_CYCLES: u32 = 1;
/// 4 ticks (60 s) between power-cap back-off steps. At one tick, warming
/// chips (leakage) kept power over Efficient's 95 W cap while the clock was
/// cut 348 -> 258 MHz in 4 min, landing 11 W under the cap (2026-10-24).
pub(crate) const AUTO_TUNE_POWER_SETTLE_CYCLES: u32 = 4;

/// Margin (W) the tuner's own power cap sits below `effective_safety_w`, so
/// the tuner backs the clock off before aadhi's 137 W / PD safety trip fires
/// (on the factory supply the 130 W cap is lower still).
pub(crate) const AUTO_TUNE_POWER_MARGIN_W: f32 = 3.0;

/// The four PLL domains sit 20 MHz apart (210/230/250/270 ... 420/440/460/480).
pub(crate) const DOMAIN_SPACING_MHZ: u32 = 20;
/// Per-domain ceiling for tuner-commanded clocks: base 520 + 3*20 = 580.
/// Raised from 520 on 2026-11-13 (Grant) so a 140 W power target can be
/// reached; rtos_core's PLL table covers up to 699 MHz. The manual
/// `patch_board_tuning` validator keeps its own, lower limit.
pub(crate) const MAX_DOMAIN_MHZ: u32 = 580;
/// Voltage grid anchor: the DC/DC quantizes as 3600 +/- n*26 mV
/// (POWER_TARGET_STEP_MV's comment in nano3s.rs).
const VOLT_GRID_ANCHOR_MV: i32 = 3600;
const VOLT_STEP_MV: i32 = 26;
/// Hard backstop: a chip at or above this temperature gets an immediate
/// emergency clock drop regardless of profile. Same number as
/// AUTOTUNE_TEMP_CEILING_C in nano3s.rs (97 C), which previously only
/// guarded the hashrate autotune.
pub(crate) const BACKSTOP_TEMP_C: f64 = 97.0;
pub(crate) const BACKSTOP_STEP_MHZ: u32 = 30;
pub(crate) const BACKSTOP_FLOOR_MHZ: u32 = 100;

/// Nano 3S envelope, from Canaan's V/F data (`nano3s_canaan`), not the
/// BM1370-derived limits it started from:
/// - frequency: Low's pll_start 174 MHz up to High's 396 plus Canaan's aging
///   range (6 x 6 MHz) = 432 base (456/476/496 domains stay under 580).
/// - voltage: Canaan VOL_MIN..VOL_MAX on the DC-DC grid, 3210..3990 mV,
///   3600 forbidden. Inside that, [`AutoTune`] keeps every point within
///   +/-4 grid steps of this unit's V/F line (Canaan's rows plus a learned
///   offset), so a continuous trim can't walk the rail off the line (it
///   walked 3834 -> 3574 at 320-380 MHz on the v5.2 build).
/// - caps: Canaan's rows (Low 62 W / 80 C, Mid 95 W / 85 C, High 133 W /
///   90 C) mapped the way IxTech's `envelope_from_cali` maps a cali file:
///   Quiet = Low, Efficient = (Mid W, Low C), Balanced = (Mid W, High C),
///   MaxHash = High, except that MaxHash and the hashrate target stop at
///   our 130 W `FACTORY_CAP_W` instead of 133 W. Every cap is further clamped
///   at runtime by `auto_tune_power_ceiling(effective_safety_w)`.
/// - max_fail_rate_pct 4: clean points on this unit measure 0.7-2.9 %
///   (SmartSpeed spd_dh); IxTech's 10 % let trims settle on dirty points.
pub(crate) const NANO3S_ENVELOPE: TuneEnvelope = TuneEnvelope {
    min_freq_mhz: canaan::VF_MIN_MHZ as f32,
    max_freq_mhz: canaan::VF_MAX_MHZ as f32,
    freq_step_mhz: 6.0,
    min_voltage_mv: canaan::FIT_MIN_MV as u16,
    max_voltage_mv: canaan::FIT_MAX_MV as u16,
    voltage_step_mv: 26,
    forbidden_voltages_mv: &[3600],
    settle_cycles: AUTO_TUNE_SETTLE_CYCLES,
    safety_settle_cycles: AUTO_TUNE_SAFETY_SETTLE_CYCLES,
    power_settle_cycles: AUTO_TUNE_POWER_SETTLE_CYCLES,
    quiet: CapLimits { temp_c: canaan::ROW_LOW.temp_c, power_w: canaan::ROW_LOW.power_w },
    efficient: CapLimits { temp_c: canaan::ROW_LOW.temp_c, power_w: canaan::ROW_MID.power_w },
    balanced: CapLimits { temp_c: canaan::ROW_HIGH.temp_c, power_w: canaan::ROW_MID.power_w },
    max_hash: CapLimits { temp_c: canaan::ROW_HIGH.temp_c, power_w: canaan::FACTORY_CAP_W as f32 },
    target_temp_c: canaan::ROW_HIGH.temp_c,
    target_hashrate_power_w: canaan::FACTORY_CAP_W as f32,
    target_power_headroom: 1.05,
    max_fail_rate_pct: Some(4.0),
    average_judgement: true,
    // 3 W below the cap: a point inside it counts as "at cap" and is never
    // recorded as known-good (the 308<->318 MHz oscillation of run 1).
    best_point_margin_w: 3.0,
    // Run 2: one 26 mV step moves J/TH < 1 %, below the acceptance margin.
    trim_steps_per_judgement: 3,
    judge_skip_cycles: AUTO_TUNE_JUDGE_SKIP_CYCLES,
};

/// Canaan's rows as calibration modes, for a unit without a cali file.
pub(crate) fn canaan_cali_modes() -> [CaliMode; 3] {
    canaan::ROWS.map(|r| CaliMode {
        power_w: r.power_w,
        temp_c: r.temp_c,
        mv: r.mv,
        mhz: r.pll_mhz,
        spacing_mhz: r.interval_mhz,
    })
}

/// Where the device's factory calibration lives.
pub(crate) const CALI_PATH: &str = "/data/factory/hashrate_cali.ini";

/// One calibrated operating mode: `cali_param0 = P-T-MV-MHZ-SPACING`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CaliMode {
    pub power_w: f32,
    pub temp_c: f32,
    pub mv: u16,
    pub mhz: u32,
    pub spacing_mhz: u32,
}

/// Parses `hashrate_cali.ini` text (sections `[mode0]`..`[mode2]`, key
/// `cali_param0`). `None` if any mode is missing or malformed, or a value is
/// outside what this board can run (voltage must stay under the 3800 mV hard
/// limit, temperature under the 97 C backstop).
pub(crate) fn parse_cali(text: &str) -> Option<[CaliMode; 3]> {
    let mut modes: [Option<CaliMode>; 3] = [None; 3];
    let mut cur: Option<usize> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            cur = sec
                .trim()
                .to_ascii_lowercase()
                .strip_prefix("mode")
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| *n < 3);
            continue;
        }
        let (Some(i), Some((k, v))) = (cur, line.split_once('=')) else { continue };
        if k.trim() != "cali_param0" {
            continue;
        }
        let f: Vec<&str> = v.trim().split('-').map(str::trim).collect();
        if f.len() != 5 {
            return None;
        }
        let mode = CaliMode {
            power_w: f[0].parse().ok()?,
            temp_c: f[1].parse().ok()?,
            mv: f[2].parse().ok()?,
            mhz: f[3].parse().ok()?,
            spacing_mhz: f[4].parse().ok()?,
        };
        let ok = mode.power_w > 0.0
            && mode.power_w <= 300.0
            && mode.temp_c >= 30.0
            && mode.temp_c < BACKSTOP_TEMP_C as f32
            && (3000..=NANO3S_ENVELOPE.max_voltage_mv).contains(&mode.mv)
            && (100..=MAX_DOMAIN_MHZ).contains(&mode.mhz);
        if !ok {
            return None;
        }
        modes[i] = Some(mode);
    }
    let [Some(a), Some(b), Some(c)] = modes else { return None };
    // Calibration points must rise with power; anything else is a bad file.
    (a.power_w < b.power_w && b.power_w < c.power_w).then_some([a, b, c])
}

/// Builds the autotuner envelope from the device calibration: voltage floor
/// = mode0, Quiet = mode0 (P, T), Efficient = (mode1 P, mode0 T), Balanced =
/// (mode1 P, mode2 T), MaxHash = mode2 (P, T). mode1 is Canaan's Medium:
/// Balanced gets stock Medium's power budget and a cap high enough for its
/// fan target (cap - 5) to match stock Medium's ~85 C chips. Frequency
/// range, voltage ceiling (3800), step and forbidden voltage stay the
/// constants; the PSU ceiling is applied on top at runtime. MaxHash and the
/// hashrate target stop at `FACTORY_CAP_W` (130 W) even if mode2 says more.
pub(crate) fn envelope_from_cali(c: &[CaliMode; 3]) -> TuneEnvelope {
    let top_w = c[2].power_w.min(canaan::FACTORY_CAP_W as f32);
    TuneEnvelope {
        // A cali row voltage is a seed; the V/F window in `AutoTune` does
        // the real bounding, so the floor stays Canaan's VOL_MIN.
        min_voltage_mv: c[0].mv.max(NANO3S_ENVELOPE.min_voltage_mv),
        quiet: CapLimits { temp_c: c[0].temp_c, power_w: c[0].power_w },
        efficient: CapLimits { temp_c: c[0].temp_c, power_w: c[1].power_w },
        balanced: CapLimits { temp_c: c[2].temp_c, power_w: c[1].power_w },
        max_hash: CapLimits { temp_c: c[2].temp_c, power_w: top_w },
        target_temp_c: c[2].temp_c,
        target_hashrate_power_w: top_w,
        ..NANO3S_ENVELOPE
    }
}

/// Envelope for this device: from `path` when it parses, else the constants.
/// The bool is true when the file was used.
pub(crate) fn load_envelope(path: &str) -> (TuneEnvelope, bool) {
    let (env, _, ok) = load_envelope_with_cali(path);
    (env, ok)
}

/// The bool is true when the file was used; without one (Ryan's unit has
/// none) Canaan's own rows stand in, so recovery points and caps still come
/// from official data rather than nothing.
pub(crate) fn load_envelope_with_cali(path: &str) -> (TuneEnvelope, Option<[CaliMode; 3]>, bool) {
    match std::fs::read_to_string(path).ok().as_deref().and_then(parse_cali) {
        Some(c) => (envelope_from_cali(&c), Some(c), true),
        None => {
            let c = canaan_cali_modes();
            (envelope_from_cali(&c), Some(c), false)
        }
    }
}

/// The cali modes as Canaan rows (V/F line and profile seeds).
pub(crate) fn rows_from_cali(c: &[CaliMode; 3]) -> [CanaanRow; 3] {
    let names = ["low", "mid", "high"];
    let mut out = canaan::ROWS;
    for (i, m) in c.iter().enumerate() {
        out[i] = CanaanRow {
            name: names[i],
            power_w: m.power_w,
            temp_c: m.temp_c,
            mv: m.mv,
            pll_mhz: m.mhz,
            interval_mhz: m.spacing_mhz,
        };
    }
    out
}

/// Canaan row a profile starts from: Quiet = Low, Efficient / Balanced =
/// Mid, MaxHash = High.
pub(crate) fn profile_row(rows: &[CanaanRow; 3], p: TuneProfile) -> CanaanRow {
    match p {
        TuneProfile::Quiet => rows[0],
        TuneProfile::Efficient | TuneProfile::Balanced => rows[1],
        TuneProfile::MaxHash => rows[2],
    }
}

/// Grid steps either side of the unit's V/F line the tuner may use.
pub(crate) const VF_WINDOW_STEPS: i32 = 4;

/// `[lo, hi]` rail window at `freq_mhz` around the unit's V/F line. At
/// High clocks (pll0 >= 384 MHz) the window never starts below the 3964 mV
/// floor FIT_POUT uses: chips dropped at 3938 mV / 390 MHz on .4, and at
/// 396 MHz the bare V/F window reached down to about 3866 mV.
pub(crate) fn vf_window(rows: &[CanaanRow; 3], freq_mhz: f32, offset_mv: i32) -> (i32, i32) {
    let mid = canaan::unit_vf_mv(rows, freq_mhz, offset_mv);
    let w = VF_WINDOW_STEPS * VOLT_STEP_MV;
    let floor = canaan::min_rail_mv_for_pll0(freq_mhz.max(0.0) as u32);
    let lo = (mid - w).max(NANO3S_ENVELOPE.min_voltage_mv as i32).max(floor);
    let hi = (mid + w).min(NANO3S_ENVELOPE.max_voltage_mv as i32).max(lo);
    (snap_voltage_mv(lo as i64) as i32, snap_voltage_mv(hi as i64) as i32)
}

/// Keeps tuner commands on the unit's V/F line: a voltage is clamped into
/// the window at the current clock; a clock change whose window starts
/// above the current rail raises the rail first (Canaan vf_step_toward).
/// Returns the commands plus the voltage the rail ends at, if it moved.
pub(crate) fn constrain_to_vf(
    cmds: Vec<AutoTuneCmd>,
    rows: &[CanaanRow; 3],
    offset_mv: i32,
    cur_freq_mhz: f32,
    cur_mv: i32,
) -> (Vec<AutoTuneCmd>, Option<i32>) {
    let mut out = Vec::with_capacity(cmds.len() + 1);
    let mut rail = cur_mv;
    let mut moved = None;
    for c in cmds {
        match c {
            AutoTuneCmd::SetVoltage(mv) => {
                let (lo, hi) = vf_window(rows, cur_freq_mhz, offset_mv);
                let v = mv.clamp(lo, hi);
                if v != rail {
                    out.push(AutoTuneCmd::SetVoltage(v));
                    rail = v;
                    moved = Some(v);
                } else if v != mv {
                    // Clamped back onto the current rail: nothing to send,
                    // but the tuner must learn its trim didn't happen.
                    moved = Some(v);
                }
            }
            AutoTuneCmd::SetMode(f) => {
                let (lo, hi) = vf_window(rows, f[0] as f32, offset_mv);
                if rail < lo {
                    out.push(AutoTuneCmd::SetVoltage(lo));
                    rail = lo;
                    moved = Some(lo);
                    out.push(AutoTuneCmd::SetMode(f));
                } else if rail > hi {
                    out.push(AutoTuneCmd::SetMode(f));
                    out.push(AutoTuneCmd::SetVoltage(hi));
                    rail = hi;
                    moved = Some(hi);
                } else {
                    out.push(AutoTuneCmd::SetMode(f));
                }
            }
            other => out.push(other),
        }
    }
    (out, moved)
}

pub(crate) fn cali_recovery_point(
    choice: TuneChoice,
    env: &TuneEnvelope,
    cali: Option<&[CaliMode; 3]>,
) -> Option<TuneSetpoint> {
    let modes = cali?;
    let mode = match choice {
        TuneChoice::Profile(TuneProfile::Quiet) => modes[0],
        TuneChoice::Profile(TuneProfile::Efficient | TuneProfile::Balanced) => modes[1],
        TuneChoice::Profile(TuneProfile::MaxHash) | TuneChoice::Target(_) => modes[2],
    };
    let mv = (snap_voltage_mv(mode.mv as i64) as u16).clamp(env.min_voltage_mv, env.max_voltage_mv);
    let mhz = (mode.mhz as f32).clamp(env.min_freq_mhz, env.max_freq_mhz);
    Some(TuneSetpoint { frequency_mhz: mhz, core_voltage_mv: mv })
}

// --- API types -------------------------------------------------------------

/// Body of `PATCH /api/v0/boards/{name}/auto-tune`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct AutoTuneRequest {
    /// `quiet`, `efficient`, `balanced` or `max_hash`; `null` turns AutoTune
    /// off. Absent (with `chip_temp_target_c` present) leaves the
    /// profile unchanged; `{}` still means off.
    #[serde(default, deserialize_with = "present_or_null")]
    #[schema(value_type = Option<TuneProfile>)]
    pub profile: Option<Option<TuneProfile>>,
    /// Hottest-chip temperature (60..88 C) the fan loop holds while AutoTune
    /// is on. Default: the profile's temp cap minus 5 C. Persisted.
    #[serde(default)]
    pub chip_temp_target_c: Option<f32>,
    /// Per-chip clock tuner on/off while the autotuner is on (it runs only
    /// once the autotuner has locked). Defaults to false when switching
    /// profile/target (`profile` / `target` present); absent without a switch
    /// leaves it unchanged. Persisted.
    #[serde(default)]
    pub per_chip: Option<bool>,
    /// Continuous dynamic tuning: continuously probes upward when thermal/cooling headroom opens up.
    #[serde(default)]
    pub continuous: Option<bool>,
    /// A power (whole-board W) or hashrate (TH/s) setpoint instead of a
    /// profile, e.g. `{"axis":"power","value":115}`. Takes priority over
    /// `profile`. The PSU ceiling and the 97 C backstop still apply.
    #[serde(default)]
    pub target: Option<TuneTarget>,
}

fn present_or_null<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<TuneProfile>>, D::Error> {
    Option::<TuneProfile>::deserialize(d).map(Some)
}

/// Fan-target range accepted by the API.
pub(crate) const FAN_TARGET_RANGE_C: std::ops::RangeInclusive<f32> = 60.0..=92.0;

impl AutoTuneRequest {
    /// `Err` (-> 400) when `chip_temp_target_c` is outside 60..88 or a
    /// target is outside [`valid_target`]'s range.
    pub(crate) fn validate(&self) -> Result<(), ()> {
        if self.target.is_some_and(|t| !valid_target(t)) {
            return Err(());
        }
        match self.chip_temp_target_c {
            Some(c) if !FAN_TARGET_RANGE_C.contains(&c) => Err(()),
            _ => Ok(()),
        }
    }

    /// The change to queue: `Some(None)` = off, `None` = keep. A target wins
    /// over a profile.
    pub(crate) fn profile_change(&self) -> Option<Option<TuneChoice>> {
        if let Some(t) = self.target {
            return Some(Some(TuneChoice::Target(t)));
        }
        match (
            self.profile,
            self.chip_temp_target_c.is_some() || self.per_chip.is_some() || self.continuous.is_some(),
        ) {
            (None, true) => None,
            (None, false) => Some(None),
            (p, _) => p.map(|p| p.map(TuneChoice::Profile)),
        }
    }
}

/// Averaging window progress for the status block.
#[derive(Clone, Copy, Debug, Default, Serialize, ToSchema)]
pub struct AveragingProgress {
    pub ticks: u32,
    pub needed: u32,
}

/// Body of `GET /api/v0/boards/{name}/auto-tune`.
#[derive(Clone, Debug, Default, Serialize, ToSchema)]
pub struct AutoTuneStatus {
    pub enabled: bool,
    pub profile: Option<TuneProfile>,
    /// Set in target mode (then `profile` is `None`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<TuneTarget>,
    pub phase: Option<TunePhase>,
    pub last_event: Option<String>,
    pub setpoint: Option<TuneSetpoint>,
    /// Duty the chip-temp fan loop last commanded (None until it has).
    pub fan_duty_percent: Option<u8>,
    /// Hottest-chip temperature the fan loop is holding.
    pub fan_target_c: Option<f32>,
    pub averaging_progress: Option<AveragingProgress>,
    /// Whole-board watts the tuner may draw continuously (PSU-derived).
    pub continuous_ceiling_w: Option<f32>,
    /// Continuous dynamic tuning enabled.
    pub continuous: bool,
    /// Last 20 tuner log entries, newest last.
    pub events: Vec<AutoTuneEvent>,
    /// Best measured point, if any.
    pub best: Option<AutoTuneBest>,
    /// Per-chip tuner state; `None` while it is off.
    pub per_chip: Option<ChipTuneStatus>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ChipTuneStatus {
    /// `baseline`, `trial` or `converged`; `waiting` until the autotuner locks.
    pub phase: String,
    pub last_event: String,
    pub offsets_mhz: Vec<i16>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct AutoTuneEvent {
    /// Approximate age (15 s per tuner tick).
    pub t_secs_ago: u64,
    pub message: String,
    pub freq_mhz: f32,
    pub voltage_mv: u16,
    pub power_w: f32,
    pub hashrate_ths: f32,
}

#[derive(Clone, Copy, Debug, Serialize, ToSchema)]
pub struct AutoTuneBest {
    pub freq_mhz: f32,
    pub voltage_mv: u16,
    pub j_th: f32,
}

static AUTO_TUNE_STATUS: Mutex<Option<AutoTuneStatus>> = Mutex::new(None);

pub(crate) fn publish_status(s: AutoTuneStatus) {
    *AUTO_TUNE_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
}

pub(crate) fn read_status() -> AutoTuneStatus {
    AUTO_TUNE_STATUS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// Control-file body for a profile (`None` = off).
pub(crate) fn directive_for(profile: Option<TuneProfile>) -> String {
    let name = match profile {
        None => "off",
        Some(TuneProfile::Quiet) => "quiet",
        Some(TuneProfile::Efficient) => "efficient",
        Some(TuneProfile::Balanced) => "balanced",
        Some(TuneProfile::MaxHash) => "max_hash",
    };
    format!("auto_tune:{name}")
}

/// Parses the part after `auto_tune:`.
pub(crate) fn parse_directive(v: &str) -> Result<Option<TuneProfile>, ()> {
    match v.trim() {
        "off" => Ok(None),
        "quiet" => Ok(Some(TuneProfile::Quiet)),
        "efficient" => Ok(Some(TuneProfile::Efficient)),
        "balanced" => Ok(Some(TuneProfile::Balanced)),
        "max_hash" => Ok(Some(TuneProfile::MaxHash)),
        _ => Err(()),
    }
}

/// What the owner tuner runs: a cap-based profile or a power/hashrate target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TuneChoice {
    Profile(TuneProfile),
    Target(TuneTarget),
}

/// Accepted targets: whole-board watts and board TH/s. 140 W is the board's
/// hard maximum (the PSU override and safety trip are clamped there, even on
/// a bigger external supply such as a 200 W Mean Well); the live PSU ceiling
/// still applies on top.
pub(crate) const TARGET_POWER_RANGE_W: std::ops::RangeInclusive<f32> = 20.0..=140.0;
pub(crate) const TARGET_HASHRATE_RANGE_THS: std::ops::RangeInclusive<f32> = 0.5..=12.0;

pub(crate) fn valid_target(t: TuneTarget) -> bool {
    match t {
        TuneTarget::Power(w) => TARGET_POWER_RANGE_W.contains(&w),
        TuneTarget::Hashrate(h) => TARGET_HASHRATE_RANGE_THS.contains(&h),
    }
}

/// Text form used by the control directive and `tuning.conf`:
/// `off`, a profile name, `power:<W>` or `hashrate:<TH/s>`.
pub(crate) fn choice_text(c: Option<TuneChoice>) -> String {
    match c {
        Some(TuneChoice::Target(TuneTarget::Power(w))) => format!("power:{w}"),
        Some(TuneChoice::Target(TuneTarget::Hashrate(h))) => format!("hashrate:{h}"),
        Some(TuneChoice::Profile(p)) => directive_for(Some(p)).trim_start_matches("auto_tune:").to_string(),
        None => "off".to_string(),
    }
}

/// Parses [`choice_text`]'s output. `Err` for anything unknown or a target
/// outside [`valid_target`].
pub(crate) fn parse_choice(v: &str) -> Result<Option<TuneChoice>, ()> {
    let v = v.trim();
    let target = if let Some(w) = v.strip_prefix("power:") {
        TuneTarget::Power(w.trim().parse().map_err(|_| ())?)
    } else if let Some(h) = v.strip_prefix("hashrate:") {
        TuneTarget::Hashrate(h.trim().parse().map_err(|_| ())?)
    } else {
        return parse_directive(v).map(|p| p.map(TuneChoice::Profile));
    };
    valid_target(target).then_some(Some(TuneChoice::Target(target))).ok_or(())
}

/// Parsed `auto_tune:` control line: `<choice|off|keep>[;fan=<C>]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct AutoTuneDirective {
    /// `Some(None)` = off, `None` = keep (`keep`).
    pub profile: Option<Option<TuneChoice>>,
    pub fan_target_c: Option<f32>,
    /// `chip=on|off`: per-chip tuner switch; `None` = unchanged.
    pub chip_tune: Option<bool>,
    /// `continuous=on|off`: continuous dynamic tuning switch; `None` = unchanged.
    pub continuous: Option<bool>,
}

pub(crate) fn directive_for_request(profile: Option<Option<TuneChoice>>, fan_target_c: Option<f32>) -> String {
    let head = match profile {
        None => "auto_tune:keep".to_string(),
        Some(c) => format!("auto_tune:{}", choice_text(c)),
    };
    match fan_target_c {
        Some(c) => format!("{head};fan={c}"),
        None => head,
    }
}

pub(crate) fn parse_auto_tune_directive(v: &str) -> Result<AutoTuneDirective, ()> {
    let mut parts = v.split(';');
    let head = parts.next().unwrap_or("").trim();
    let profile = if head == "keep" { None } else { Some(parse_choice(head)?) };
    let mut fan_target_c = None;
    let mut chip_tune = None;
    let mut continuous = None;
    for extra in parts {
        let extra = extra.trim();
        if let Some(v) = extra.strip_prefix("chip=") {
            chip_tune = Some(match v.trim() {
                "on" => true,
                "off" => false,
                _ => return Err(()),
            });
            continue;
        }
        if let Some(v) = extra.strip_prefix("continuous=") {
            continuous = Some(match v.trim() {
                "on" => true,
                "off" => false,
                _ => return Err(()),
            });
            continue;
        }
        let c: f32 = extra.strip_prefix("fan=").ok_or(())?.trim().parse().map_err(|_| ())?;
        if !FAN_TARGET_RANGE_C.contains(&c) {
            return Err(());
        }
        fan_target_c = Some(c);
    }
    Ok(AutoTuneDirective { profile, fan_target_c, chip_tune, continuous })
}

// --- chip-temp fan loop ------------------------------------------------------

pub(crate) const FAN_DUTY_MIN: f32 = 20.0;
/// Duty change (%) per degree C of error, per 15 s tick.
pub(crate) const FAN_KP: f32 = 2.0;
/// Derivative gain (% duty per degree C of rise per tick) to damp thermal
/// momentum before the die overshoots `cap`.
pub(crate) const FAN_KD: f32 = 1.5;
/// Only write the harness when the duty moved by at least this much (or hits 100).
pub(crate) const FAN_MIN_WRITE_DELTA: u8 = 3;
/// A forced-full episode ends only once the die is this far under the cap.
pub(crate) const FAN_RELEASE_C: f32 = 5.0;
/// Degrees C above `cap` before `fan_step` and `AutoTune::evaluate` latch
/// an immediate 100 % emergency fan blast (`hold_full` / `SetFanFull`).
/// Between `cap` and `cap + FAN_FULL_OVER_CAP_C` (e.g. 90.0..93.0 C on
/// Balanced), the fan steps up proportionally (+5 % min per tick) instead
/// of jumping straight from ~28 % to 100 %.
pub(crate) const FAN_FULL_OVER_CAP_C: f32 = 3.0;
/// Default target = profile temp cap minus this.
pub(crate) const FAN_TARGET_BELOW_CAP_C: f32 = 5.0;
const TEMP_PLAUSIBLE_MAX_C: f32 = 150.0;

/// Default chip-temp fan target: Efficient 68 C, Quiet 65 C (cooler is the
/// point of those profiles), Balanced/MaxHash cap - 5 C.
pub(crate) fn default_fan_target_c(profile: Option<TuneProfile>, cap: f32) -> f32 {
    match profile {
        Some(TuneProfile::Efficient) => 68.0,
        Some(TuneProfile::Quiet) => 65.0,
        _ => 90.0f32.min(cap - 2.0),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FanState {
    duty: f32,
    /// Last duty written to the harness; `None` = nothing sent (fan not ours).
    pub sent: Option<u8>,
    /// Forced to 100 % until the die is `FAN_RELEASE_C` under the cap.
    hold_full: bool,
    /// Previous plausible temperature reading for dT/dt derivative damping.
    prev_temp: Option<f32>,
    /// Duty immediately prior to entering `hold_full`, so releasing from a
    /// brief 100 % spike resumes near equilibrium (+8 %) instead of unwinding
    /// slowly from 100 % and chilling the die by 20 C.
    pre_full_duty: Option<f32>,
}

impl Default for FanState {
    fn default() -> Self {
        // Start from 100 %: a fan we have just taken over from auto ramps down.
        Self { duty: 100.0, sent: None, hold_full: false, prev_temp: None, pre_full_duty: None }
    }
}

impl FanState {
    /// Tuner `RestoreFanAuto`: back to PI control, but only once the die is
    /// really under the release band (this loop owns that decision).
    pub(crate) fn restore(&mut self, temp: Option<f32>, cap: f32) {
        if let Some(t) = plausible(temp)
            && t < cap - FAN_RELEASE_C
        {
            self.hold_full = false;
            if let Some(pre) = self.pre_full_duty.take() {
                self.duty = (pre + 8.0).clamp(35.0, 80.0);
            }
        }
    }

    pub(crate) fn duty_percent(&self) -> u8 {
        self.duty.round() as u8
    }

    /// Fan state for a takeover from `current` duty (the fan's measured
    /// percent), so the loop doesn't start at 100 % and chill the chips.
    /// Unknown duty keeps the safe 100 % start.
    fn starting_at(current: Option<u8>) -> Self {
        let duty = current.map_or(100.0, |d| (d as f32).clamp(FAN_DUTY_MIN, 100.0));
        Self { duty, ..Self::default() }
    }
}

fn plausible(temp: Option<f32>) -> Option<f32> {
    temp.filter(|t| t.is_finite() && *t > 0.0 && *t <= TEMP_PLAUSIBLE_MAX_C)
}

/// One fan-loop step (one per 15 s tick). Returns the `fan:manual` duty to
/// write, or `None` to leave the harness alone.
///
/// Safety rules, in priority order:
/// - temp missing or implausible (<= 0, > 150, NaN): 100 %.
/// - `force_full` (tuner SetFanFull) or temp >= `cap + FAN_FULL_OVER_CAP_C`:
///   100 % and held there until temp < `cap` - 5 C, then resumes at
///   `pre_full_duty + 8 %` (clamped 35..80 %) to avoid over-cooling the die by 20 C.
/// - otherwise PD/I control with dT/dt damping:
///   - Between `cap` and `cap + FAN_FULL_OVER_CAP_C`, boosts proportionally
///     (minimum +5 % per tick, capped +20 %/tick) rather than jumping to 100 %.
///   - When temperature is rising (`dt > 0.25 C/tick`) within 6 C of target,
///     inhibits downward fan steps and adds proactive pre-ramp boost.
///   - Within `4.5 C` below target, caps downward step rate to `-3 %` per tick
///     and holds a `28 %` floor (when target >= 80 C) so the fan settles at
///     equilibrium instead of dumping to 20 % and bouncing over cap.
pub(crate) fn fan_step(st: &mut FanState, temp: Option<f32>, cap: f32, target: f32, force_full: bool) -> Option<u8> {
    let t = plausible(temp);
    if force_full && !st.hold_full {
        if st.sent.is_some() && st.duty < 95.0 {
            st.pre_full_duty = Some(st.duty);
        }
        st.hold_full = true;
    }
    match t {
        None => {
            st.duty = 100.0;
            st.prev_temp = None;
        }
        Some(t) => {
            let dt = st.prev_temp.map_or(0.0, |prev| t - prev);
            st.prev_temp = Some(t);

            if t >= cap + FAN_FULL_OVER_CAP_C {
                if !st.hold_full && st.sent.is_some() && st.duty < 95.0 {
                    st.pre_full_duty = Some(st.duty);
                }
                st.hold_full = true;
            } else if st.hold_full && !force_full && t < cap - FAN_RELEASE_C {
                st.hold_full = false;
                if let Some(pre) = st.pre_full_duty.take() {
                    st.duty = (pre + 8.0).clamp(35.0, 80.0);
                }
            }
            if st.hold_full {
                st.duty = 100.0;
            } else if t >= cap - 2.0 {
                // Pre-emptive boost: within 2 C of thermal cap (and up to
                // cap + FAN_FULL_OVER_CAP_C), ramp fan duty proportionally plus
                // derivative rate-of-rise damping instead of slamming 100 %.
                let d_boost = if dt > 0.0 { FAN_KD * dt } else { 0.0 };
                let raw_boost = FAN_KP * 2.5 * (t - target).max(0.0) + d_boost;
                let step = if t >= cap {
                    raw_boost.clamp(5.0, 20.0)
                } else {
                    raw_boost.min(15.0)
                };
                st.duty = (st.duty + step).clamp(FAN_DUTY_MIN, 100.0);
            } else if t >= target {
                let d_boost = if dt > 0.0 { FAN_KD * dt } else { 0.0 };
                st.duty = (st.duty + FAN_KP * (t - target) + d_boost).clamp(FAN_DUTY_MIN, 100.0);
            } else if dt > 0.25 && t >= target - 6.0 {
                // Temperature is below target but actively rising toward it: pre-ramp
                // proportionally to dT/dt so the fan catches the thermal wave before
                // overshooting target.
                let step = if dt > 0.5 { FAN_KD * dt } else { (FAN_KD * dt).max(1.5) };
                st.duty = (st.duty + step).clamp(FAN_DUTY_MIN, 100.0);
            } else if dt > 0.05 {
                // Slowly rising (or rebounding far below target): hold duty (never
                // cut airflow into a positive dT/dt wave); pre-ramp if rebounding fast.
                if dt > 1.5 {
                    st.duty = (st.duty + 0.5 * FAN_KD * dt).clamp(FAN_DUTY_MIN, 100.0);
                }
            } else {
                // Cooling or flat below target: cap step-down rate near target
                // so the fan settles at steady-state equilibrium instead of crashing to 20 %.
                // Maintain a 28 % floor when within 4.5 C of a high target (>= 80 C).
                let raw_step = FAN_KP * (t - target);
                let step = if t >= target - 4.5 {
                    raw_step.max(-3.0)
                } else if t > target - 8.0 {
                    raw_step.max(-6.0)
                } else {
                    raw_step
                };
                let floor = if target >= 80.0 && t >= target - 4.5 {
                    28.0_f32.min(st.duty)
                } else {
                    FAN_DUTY_MIN
                };
                st.duty = (st.duty + step).clamp(floor, 100.0);
            }
        }
    }
    let d = st.duty_percent();
    let send = match st.sent {
        None => true,
        Some(s) => (d == 100 && s != 100) || d.abs_diff(s) >= FAN_MIN_WRITE_DELTA,
    };
    send.then(|| {
        st.sent = Some(d);
        d
    })
}

/// Parses a `/tmp/harness_control` fan command to determine whether manual
/// fan override state changed:
/// - `Some(Some(duty))` when `fan:manual,<duty>` sets manual fan mode (`0..=100`)
/// - `Some(None)` when `fan:auto,` or `fan_chip_temp_target:<C>` returns fan ownership to automatic
/// - `None` for any other command or malformed input
pub(crate) fn parse_fan_control_override(cmd: &str) -> Option<Option<u8>> {
    let cmd = cmd.trim();
    if let Some(rest) = cmd.strip_prefix("fan:") {
        let (mode, duty) = rest.split_once(',')?;
        match mode.trim() {
            "manual" => {
                let pct: u8 = duty.trim().parse().ok()?;
                (pct <= 100).then_some(Some(pct))
            }
            "auto" => Some(None),
            _ => None,
        }
    } else if cmd.starts_with("fan_chip_temp_target:") {
        Some(None)
    } else {
        None
    }
}

// --- pure helpers ----------------------------------------------------------

/// Snaps a requested core voltage to the DC/DC's 26 mV grid (anchored at
/// 3600), never returns 3600 (steps one grid step down), then clamps to the
/// highest/lowest on-grid values inside the envelope (3782 / 3392 mV).
pub(crate) fn snap_voltage_mv(mv: i64) -> u16 {
    let rel = mv - VOLT_GRID_ANCHOR_MV as i64;
    let step = VOLT_STEP_MV as i64;
    let n = if rel >= 0 { (rel + step / 2) / step } else { -((-rel + step / 2) / step) };
    let mut snapped = VOLT_GRID_ANCHOR_MV as i64 + n * step;
    if snapped == VOLT_GRID_ANCHOR_MV as i64 {
        snapped -= step;
    }
    // Clamp to the highest/lowest values ON the grid inside the envelope:
    // 3800 itself isn't a value the DC/DC can represent (3600 + k*26), so
    // commanding it would rely on the shim rounding.
    let lo = VOLT_GRID_ANCHOR_MV as i64
        - (VOLT_GRID_ANCHOR_MV as i64 - NANO3S_ENVELOPE.min_voltage_mv as i64) / step * step;
    let hi = VOLT_GRID_ANCHOR_MV as i64
        + (NANO3S_ENVELOPE.max_voltage_mv as i64 - VOLT_GRID_ANCHOR_MV as i64) / step * step;
    snapped.clamp(lo, hi) as u16
}

/// Clamps a requested base clock to the envelope and spreads it over the four
/// PLL domains 20 MHz apart.
pub(crate) fn domain_freqs(base_mhz: f32) -> [u32; 4] {
    let b = base_mhz.round().clamp(NANO3S_ENVELOPE.min_freq_mhz, NANO3S_ENVELOPE.max_freq_mhz) as u32;
    let mut out = [0u32; 4];
    for (i, f) in out.iter_mut().enumerate() {
        *f = (b + DOMAIN_SPACING_MHZ * i as u32).min(MAX_DOMAIN_MHZ);
    }
    out
}

/// PSU-derived power cap handed to the tuner each tick.
///
/// Continuous ceiling = min(PD allowance, 130 W, safety trip - 3 W). The PD
/// allowance is 130 W (`FACTORY_CAP_W`) on the 140 W EPR contract, which is
/// a spec-exact 5 A pairing, and 80 % of the contract on the smaller SPR
/// tiers, whose current is only assumed. IxTech applied 80 % to EPR too (112
/// W). An undetected contract is `INFINITY` and gets the 130 W cap.
pub(crate) fn auto_tune_power_ceiling(pd_contract_w: f64, effective_safety_w: f64) -> f32 {
    let by_pd = if pd_contract_w >= canaan::EPR_CONTRACT_W {
        canaan::FACTORY_CAP_W
    } else {
        pd_contract_w * PD_CONTINUOUS_FRACTION
    };
    (by_pd.min(canaan::FACTORY_CAP_W) as f32)
        .min((effective_safety_w as f32) - AUTO_TUNE_POWER_MARGIN_W)
        .max(0.0)
}

/// Fraction of an SPR PD contract the tuner may draw continuously.
pub(crate) const PD_CONTINUOUS_FRACTION: f64 = 0.8;

/// Emergency clock drop at/above the 97 C backstop.
pub(crate) fn backstop_freqs(cur: [u32; 4]) -> [u32; 4] {
    let mut out = cur;
    for f in out.iter_mut() {
        *f = f.saturating_sub(BACKSTOP_STEP_MHZ).max(BACKSTOP_FLOOR_MHZ);
    }
    out
}

/// Builds tuner [`Metrics`] from the worker's readings. Returns `None` when
/// power is absent (`<= 0`), or when hashing (`ghsspd_gh > 0`) without a valid
/// temperature (`<= 0`). When the chain is stalled (`ghsspd_gh == 0`, e.g.
/// UART brown-out reporting `0.0 C`) with valid power, emits `0.0 TH/s`
/// metrics so `AutoTuner` can count stall ticks and recover instead of
/// freezing at `AVG 0/20`. `ghsspd_gh` is GH/s; `fail_rate_pct` is `spd_dh`
/// passed through.
pub(crate) fn metrics_from_readings(
    temp_max_c: f32,
    power_w: f64,
    ghsspd_gh: u32,
    freq0_mhz: u32,
    voltage_mv: u32,
    fail_rate_pct: f32,
) -> Option<Metrics> {
    if !(power_w > 0.0) {
        return None;
    }
    let asic_temp_c = if ghsspd_gh > 0 {
        if !(temp_max_c > 0.0) {
            return None;
        }
        temp_max_c
    } else {
        if !temp_max_c.is_finite() {
            return None;
        }
        temp_max_c.max(0.0)
    };
    Some(Metrics {
        asic_temp_c,
        power_w: power_w as f32,
        hashrate_ths: ghsspd_gh as f32 / 1000.0,
        frequency_mhz: freq0_mhz as f32,
        core_voltage_mv: voltage_mv.min(u16::MAX as u32) as u16,
        // Harness has no min-fan or auto/manual readback: None keeps the
        // tuner on the "force 100 % then restore auto" fan path.
        fan_min_percent: None,
        fan_auto: None,
        fail_rate_pct: Some(fail_rate_pct).filter(|f| f.is_finite() && *f >= 0.0),
    })
}

/// A hardware command the worker must perform for a tuner action.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AutoTuneCmd {
    /// `nano3s_ipc_set_mode(freqs)`.
    SetMode([u32; 4]),
    /// `nano3s_ipc_set_voltage_raw(mv)`.
    SetVoltage(i32),
    /// Text for `/tmp/harness_control`.
    Fan(&'static str),
    /// `fan:manual,<duty>` from the chip-temp fan loop.
    FanManual(u8),
    /// Power-cycle and re-enumerate the hash chain after a persistent stall.
    ReinitChain,
    /// Escalate to a rate-limited hardware reboot after unrecoverable stall.
    RebootRecovery,
}

/// Maps a tuner action to hardware commands. Fan actions map to nothing here:
/// `AutoTune::evaluate` hands them to the fan loop.
pub(crate) fn action_to_cmds(action: TuneAction) -> Vec<AutoTuneCmd> {
    match action {
        TuneAction::SetFrequency(base) => vec![AutoTuneCmd::SetMode(domain_freqs(base))],
        TuneAction::SetVoltage(mv) => vec![AutoTuneCmd::SetVoltage(snap_voltage_mv(mv as i64) as i32)],
        TuneAction::ReinitChain => vec![AutoTuneCmd::ReinitChain],
        TuneAction::RebootRecovery => vec![AutoTuneCmd::RebootRecovery],
        // Fan actions are routed through the fan loop (`AutoTune`), which
        // owns the fan while the autotuner is on.
        TuneAction::SetFanFull | TuneAction::RestoreFanAuto | TuneAction::SetFanMinPercent(_) => vec![],
    }
}

/// Exclusivity: enabling the autotuner clears aadhi's three loops.
/// Returns true if any was actually set.
pub(crate) fn clear_other_loops(
    power_target_w: &mut Option<f64>,
    temp_target_c: &mut Option<f64>,
    autotune_hashrate_ths: &mut Option<f64>,
) -> bool {
    let any = power_target_w.is_some() || temp_target_c.is_some() || autotune_hashrate_ths.is_some();
    *power_target_w = None;
    *temp_target_c = None;
    *autotune_hashrate_ths = None;
    any
}

/// At startup, the autotuner wins over any persisted/env loop.
/// True when two [`TuneTarget`] values represent the same target (within
/// float formatting/parsing epsilon).
pub(crate) fn targets_match(a: TuneTarget, b: TuneTarget) -> bool {
    match (a, b) {
        (TuneTarget::Power(w1), TuneTarget::Power(w2)) => (w1 - w2).abs() < 0.01,
        (TuneTarget::Hashrate(h1), TuneTarget::Hashrate(h2)) => (h1 - h2).abs() < 0.01,
        _ => false,
    }
}

/// Parses `target_memory=<choice>,<freq>,<mv>,<ths>,<jth>,<floor_mv>,<ceil_mhz>`.
pub(crate) fn parse_target_memory(s: &str) -> Option<(TuneTarget, SearchMemory)> {
    let f: Vec<&str> = s.split(',').map(str::trim).collect();
    let [choice_str, freq, mv, ths, jth, floor, ceil] = f.as_slice() else {
        return None;
    };
    let Some(TuneChoice::Target(target)) = parse_choice(choice_str).ok().flatten() else {
        return None;
    };
    Some((
        target,
        SearchMemory {
            best: TuneSetpoint {
                frequency_mhz: freq.parse().ok()?,
                core_voltage_mv: mv.parse().ok()?,
            },
            best_hashrate_ths: ths.parse().ok()?,
            best_j_th: jth.parse().ok()?,
            probe_floor_mv: floor.parse().ok()?,
            probe_ceiling_mhz: ceil.parse().ok()?,
        },
    ))
}

pub(crate) fn format_target_memory((t, m): &(TuneTarget, SearchMemory)) -> String {
    format!(
        "{},{},{},{},{},{},{}",
        choice_text(Some(TuneChoice::Target(*t))),
        m.best.frequency_mhz,
        m.best.core_voltage_mv,
        m.best_hashrate_ths,
        m.best_j_th,
        m.probe_floor_mv,
        m.probe_ceiling_mhz
    )
}

/// Resolves startup PLL frequencies, voltage, and optional target [`SearchMemory`]
/// on boot. When `choice` is a [`TuneChoice::Target`] matching `target_mem`,
/// restores `startup_pll_freq` and `voltage_mv` from the remembered good
/// setpoint even if `tuning.conf`'s `pll_freq_mhz` was absent or stale.
pub(crate) fn resolve_target_startup(
    choice: Option<TuneChoice>,
    target_mem: Option<(TuneTarget, SearchMemory)>,
    persisted_pll: Option<[u32; 4]>,
    persisted_mv: Option<u32>,
    default_pll: [u32; 4],
) -> ([u32; 4], Option<u32>, Option<SearchMemory>) {
    if let Some(TuneChoice::Target(t)) = choice
        && let Some((mt, mem)) = target_mem
        && targets_match(t, mt)
    {
        return (
            domain_freqs(mem.best.frequency_mhz),
            Some(mem.best.core_voltage_mv as u32),
            Some(mem),
        );
    }
    (persisted_pll.unwrap_or(default_pll), persisted_mv, None)
}

pub(crate) fn startup_loop_allowed(auto_tune_profile: Option<TuneChoice>, autotune_hashrate: Option<f64>) -> bool {
    auto_tune_profile.is_none() && autotune_hashrate.is_none()
}

// --- stateful wrapper ------------------------------------------------------

pub(crate) struct AutoTune {
    tuner: AutoTuner,
    envelope: TuneEnvelope,
    cali_modes: Option<[CaliMode; 3]>,
    /// What is running: a profile or a power/hashrate target. `None` = off.
    choice: Option<TuneChoice>,
    next_tick: Option<std::time::Instant>,
    continuous_ceiling_w: Option<f32>,
    fan: FanState,
    fan_target_override: Option<f32>,
    fan_force_pending: bool,
    fan_restore_pending: bool,
    manual_fan_duty: Option<u8>,
    chip_status: Option<ChipTuneStatus>,
    /// Canaan rows (the cali file's, else the official table): profile
    /// seeds and the V/F line the search is kept on.
    rows: [CanaanRow; 3],
    /// True when the rows came from this unit's own cali file.
    calibrated: bool,
    /// This unit's offset above the rows' V/F line, learned from a clean
    /// hashing point (`None` until one is seen).
    vf_offset_mv: Option<i32>,
}

impl AutoTune {
    pub(crate) fn new() -> Self {
        Self::with_envelope(NANO3S_ENVELOPE)
    }

    pub(crate) fn with_envelope(envelope: TuneEnvelope) -> Self {
        Self::with_envelope_and_cali(envelope, None)
    }

    pub(crate) fn with_envelope_and_cali(envelope: TuneEnvelope, cali_modes: Option<[CaliMode; 3]>) -> Self {
        let mut tuner = AutoTuner::default();
        tuner.set_envelope(envelope);
        Self {
            tuner,
            envelope,
            cali_modes,
            choice: None,
            next_tick: None,
            continuous_ceiling_w: None,
            fan: FanState::default(),
            fan_target_override: None,
            fan_force_pending: false,
            fan_restore_pending: false,
            manual_fan_duty: None,
            chip_status: None,
            rows: cali_modes.as_ref().map(rows_from_cali).unwrap_or(canaan::ROWS),
            calibrated: false,
            vf_offset_mv: None,
        }
    }

    /// Whether the rows are this unit's calibration (offset starts at 0)
    /// or Canaan's generic table (offset starts at
    /// `canaan::UNCALIBRATED_VF_OFFSET_MV` until measured).
    pub(crate) fn set_calibrated(&mut self, calibrated: bool) {
        self.calibrated = calibrated;
    }

    pub(crate) fn vf_offset_mv(&self) -> i32 {
        self.vf_offset_mv.unwrap_or(if self.calibrated { 0 } else { canaan::UNCALIBRATED_VF_OFFSET_MV })
    }

    /// Where a profile starts: its Canaan row's clock at this unit's V/F
    /// rail. `None` for targets (they keep their own memory/start).
    pub(crate) fn seed_point(&self, choice: TuneChoice) -> Option<([u32; 4], i32)> {
        let TuneChoice::Profile(p) = choice else { return None };
        let row = profile_row(&self.rows, p);
        let base = (row.pll_mhz as f32).clamp(self.envelope.min_freq_mhz, self.envelope.max_freq_mhz);
        let mv = canaan::unit_vf_mv(&self.rows, base, self.vf_offset_mv())
            .max(canaan::min_rail_mv_for_pll0(base as u32));
        Some((domain_freqs(base), mv))
    }

    /// Learns the unit's V/F offset from a clean, hashing point.
    fn learn_vf_offset(&mut self, m: &Metrics) {
        let clean = m.hashrate_ths > 0.0
            && m.frequency_mhz > 0.0
            && m.fail_rate_pct.is_some_and(|f| f <= self.envelope.max_fail_rate_pct.unwrap_or(4.0));
        if !clean {
            return;
        }
        if self.vf_offset_mv.is_none() || self.tuner.phase() == TunePhase::Locked {
            let o = canaan::unit_vf_offset_mv(&self.rows, m.frequency_mhz, m.core_voltage_mv as i32)
                .clamp(0, canaan::MAX_VF_OFFSET_MV);
            self.vf_offset_mv = Some(o);
        }
    }

    /// True once the search (profile or target) has locked onto a point.
    pub(crate) fn is_locked(&self) -> bool {
        self.choice.is_some() && self.tuner.phase() == TunePhase::Locked
    }

    /// Power cap (W) of the running profile, PSU ceiling included.
    pub(crate) fn power_cap_w(&self) -> f32 {
        self.tuner.power_cap_w()
    }

    /// Set continuous dynamic tuning mode.
    pub(crate) fn set_continuous(&mut self, c: bool) {
        self.tuner.set_continuous(c);
    }

    /// Whether continuous dynamic tuning mode is enabled.
    pub(crate) fn continuous(&self) -> bool {
        self.tuner.continuous()
    }

    /// Shown in the published status as `per_chip`.
    pub(crate) fn set_chip_status(&mut self, s: Option<ChipTuneStatus>) {
        self.chip_status = s;
    }

    /// Sets or clears a manual fan duty override (`PATCH /boards/{name}/fan`).
    /// While `Some(duty)` is active, the auto-tuner's chip-temp fan loop is
    /// paused below the thermal cap so it never overwrites the user's manual
    /// fan setting on `/tmp/harness_control`, except when a thermal breach
    /// (`>= cap` or `SetFanFull`) forces 100 % fan until the die cools below
    /// `cap - 5 C` (and then restores `duty`).
    ///
    /// Returns `Some(AutoTuneCmd::FanManual(_))` when setting a manual duty so
    /// the worker re-asserts `/tmp/harness_control` even if a concurrent
    /// `fan_tick` raced with the API write.
    pub(crate) fn set_manual_fan(&mut self, duty: Option<u8>) -> Option<AutoTuneCmd> {
        match duty {
            Some(d) => {
                let d = d.min(100);
                self.manual_fan_duty = Some(d);
                self.fan.pre_full_duty = None;
                self.fan_restore_pending = false;
                if self.fan.hold_full || self.fan_force_pending {
                    self.fan.hold_full = true;
                    self.fan_force_pending = false;
                    self.fan.duty = 100.0;
                    self.fan.sent = Some(100);
                    Some(AutoTuneCmd::FanManual(100))
                } else {
                    self.fan.duty = d as f32;
                    self.fan.sent = Some(d);
                    Some(AutoTuneCmd::FanManual(d))
                }
            }
            None => {
                if self.manual_fan_duty.take().is_some() {
                    self.fan.sent = None;
                }
                None
            }
        }
    }

    pub(crate) fn manual_fan(&self) -> Option<u8> {
        self.manual_fan_duty
    }

    /// `None` restores the default (profile temp cap - 5 C).
    pub(crate) fn set_fan_target(&mut self, c: Option<f32>) {
        let valid = c.filter(|c| FAN_TARGET_RANGE_C.contains(c));
        if valid.is_some() && self.manual_fan_duty.take().is_some() {
            self.fan.sent = None;
        }
        self.fan_target_override = valid;
    }

    /// Effective fan target: the override (never within 2 C of the cap) or
    /// cap - 5 C.
    pub(crate) fn fan_target_c(&self) -> f32 {
        let cap = self.tuner.temp_cap_c();
        match self.fan_target_override {
            Some(c) => c.min(cap - 2.0),
            None => default_fan_target_c(self.profile(), cap).min(cap - 2.0),
        }
    }

    /// Invalidates the cached fan duty so the next fan_tick is guaranteed to
    /// write to the harness (e.g. after recovering from emergency fan overrides).
    pub(crate) fn invalidate_fan_cache(&mut self) {
        self.fan.sent = None;
    }

    /// One fan-loop step; at most one harness write per tick. `temp_max_c`
    /// is the raw hottest-chip reading (`None`/<=0 = missing -> 100 %).
    pub(crate) fn fan_tick(&mut self, temp_max_c: Option<f32>) -> Option<AutoTuneCmd> {
        if self.choice.is_none() {
            return None;
        }
        let cap = self.tuner.temp_cap_c();
        if std::mem::take(&mut self.fan_restore_pending) {
            self.fan.restore(temp_max_c, cap);
        }
        let force = std::mem::take(&mut self.fan_force_pending);
        if let Some(d) = self.manual_fan_duty {
            let t = plausible(temp_max_c);
            self.fan.prev_temp = t;
            if force || t.is_none_or(|t| t >= cap) {
                self.fan.hold_full = true;
            } else if self.fan.hold_full && t.is_some_and(|t| t < cap - FAN_RELEASE_C) {
                self.fan.hold_full = false;
            }
            let target_duty = if self.fan.hold_full { 100 } else { d };
            self.fan.duty = target_duty as f32;
            if self.fan.sent != Some(target_duty) {
                self.fan.sent = Some(target_duty);
                return Some(AutoTuneCmd::FanManual(target_duty));
            }
            return None;
        }
        let target = self.fan_target_c();
        fan_step(&mut self.fan, temp_max_c, cap, target, force).map(AutoTuneCmd::FanManual)
    }

    /// The running choice's search memory (see [`SearchMemory`]).
    pub(crate) fn memory(&self) -> Option<SearchMemory> {
        self.choice?;
        self.tuner.memory()
    }

    /// Restores a saved search for the running choice (profile or target).
    /// Call right after [`Self::enable_choice`] on a boot-time or re-enable resume.
    pub(crate) fn restore_memory(&mut self, mem: SearchMemory) {
        if self.choice.is_some() {
            self.tuner.restore_memory(mem);
        }
    }

    /// Starts the fan loop from the fan's current duty instead of 100 %.
    /// Call right after [`Self::enable`].
    pub(crate) fn seed_fan_duty(&mut self, current: Option<u8>) {
        if self.choice.is_some() && self.manual_fan_duty.is_none() && self.fan.sent.is_none() {
            let hold_full = self.fan.hold_full;
            self.fan = FanState::starting_at(current);
            self.fan.hold_full = hold_full;
        }
    }

    /// The running profile; `None` when off or in target mode.
    pub(crate) fn profile(&self) -> Option<TuneProfile> {
        match self.choice {
            Some(TuneChoice::Profile(p)) => Some(p),
            _ => None,
        }
    }

    /// The running target; `None` when off or in profile mode.
    pub(crate) fn target(&self) -> Option<TuneTarget> {
        match self.choice {
            Some(TuneChoice::Target(t)) => Some(t),
            _ => None,
        }
    }

    pub(crate) fn choice(&self) -> Option<TuneChoice> {
        self.choice
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.choice.is_some()
    }

    /// A profile picked from the API/UI: a fresh search (no remembered best)
    /// and the profile's default fan target unless this request set one.
    pub(crate) fn pick_profile(&mut self, profile: TuneProfile, fan_target_c: Option<f32>) {
        self.pick(TuneChoice::Profile(profile), fan_target_c);
    }

    /// A profile or target picked from the API/UI (see [`Self::pick_profile`]).
    pub(crate) fn pick(&mut self, choice: TuneChoice, fan_target_c: Option<f32>) {
        self.enable_choice(choice);
        self.set_fan_target(fan_target_c);
    }

    pub(crate) fn enable(&mut self, profile: TuneProfile) {
        self.enable_choice(TuneChoice::Profile(profile));
    }

    pub(crate) fn enable_choice(&mut self, choice: TuneChoice) {
        match choice {
            TuneChoice::Profile(p) => self.tuner.enable_profile(p),
            TuneChoice::Target(t) => self.tuner.enable_target(t),
        }
        self.tuner.set_recovery_point(cali_recovery_point(
            choice,
            &self.envelope,
            self.cali_modes.as_ref(),
        ));
        self.choice = Some(choice);
        self.next_tick = None;
        self.fan = match self.manual_fan_duty {
            Some(d) => FanState { duty: d as f32, sent: Some(d), ..FanState::default() },
            None => FanState::default(),
        };
        self.fan_force_pending = false;
        self.fan_restore_pending = false;
    }

    /// Disables the tuner. Returns the harness command that hands the fan
    /// back to auto if this tuner ever took it over.
    pub(crate) fn disable(&mut self) -> Option<AutoTuneCmd> {
        let restore = (self.manual_fan_duty.is_none()
            && (self.fan.sent.is_some() || self.tuner.fan_forced()))
            .then_some(AutoTuneCmd::Fan("fan:auto,"));
        self.fan = match self.manual_fan_duty {
            Some(d) => FanState { duty: d as f32, sent: Some(d), ..FanState::default() },
            None => FanState::default(),
        };
        self.fan_force_pending = false;
        self.fan_restore_pending = false;
        self.tuner.disable();
        self.choice = None;
        self.next_tick = None;
        restore
    }

    /// True when a tick is due (and arms the next one).
    pub(crate) fn tick_due(&mut self, now: std::time::Instant) -> bool {
        if self.choice.is_none() {
            return false;
        }
        match self.next_tick {
            Some(t) if now < t => false,
            _ => {
                self.next_tick = Some(now + AUTO_TUNE_TICK);
                true
            }
        }
    }

    pub(crate) fn note_external_voltage(&mut self, mv: u16) {
        self.tuner.note_external_voltage(mv);
    }

    pub(crate) fn set_power_ceiling(&mut self, w: f32) {
        self.continuous_ceiling_w = Some(w);
        self.tuner.set_power_ceiling(Some(w));
    }

    pub(crate) fn set_power_safety(&mut self, watts: Option<f32>) {
        self.tuner.set_power_safety(watts);
    }

    pub(crate) fn evaluate(&mut self, m: &Metrics) -> Vec<AutoTuneCmd> {
        let mut adjusted = *m;
        if self.manual_fan_duty.is_none()
            && m.asic_temp_c < self.tuner.temp_cap_c() + FAN_FULL_OVER_CAP_C
        {
            adjusted.fan_auto = Some(true);
            adjusted.fan_min_percent = Some(self.fan.duty_percent());
        }
        self.learn_vf_offset(m);
        let action = self.tuner.evaluate(&adjusted);
        match action {
            Some(TuneAction::SetFanMinPercent(pct)) => {
                self.fan.duty = self.fan.duty.max(pct as f32);
            }
            Some(TuneAction::SetFanFull) => self.fan_force_pending = true,
            Some(TuneAction::RestoreFanAuto) => self.fan_restore_pending = true,
            _ => {}
        }
        let cmds = action.map(action_to_cmds).unwrap_or_default();
        // Safety back-offs (thermal / power / backstop) only ever lower the
        // clock or rail; never hold those back. Everything else stays on the
        // unit's V/F line.
        if self.tuner.phase() == TunePhase::BackedOff {
            return cmds;
        }
        let (cmds, moved) = constrain_to_vf(
            cmds,
            &self.rows,
            self.vf_offset_mv(),
            m.frequency_mhz,
            m.core_voltage_mv as i32,
        );
        if let Some(v) = moved {
            self.tuner.note_external_voltage(v as u16);
        }
        cmds
    }

    fn events(&self) -> Vec<AutoTuneEvent> {
        let now = self.tuner.cycle();
        let all: Vec<_> = self.tuner.events().collect();
        all[all.len().saturating_sub(20)..]
            .iter()
            .map(|e| AutoTuneEvent {
                t_secs_ago: now.saturating_sub(e.cycle) * AUTO_TUNE_TICK.as_secs(),
                message: e.message.clone(),
                freq_mhz: e.frequency_mhz,
                voltage_mv: e.core_voltage_mv,
                power_w: e.power_w,
                hashrate_ths: e.hashrate_ths,
            })
            .collect()
    }

    pub(crate) fn publish(&self, setpoint: Option<TuneSetpoint>) {
        publish_status(AutoTuneStatus {
            enabled: self.choice.is_some(),
            profile: self.profile(),
            target: self.target(),
            phase: Some(self.tuner.phase()),
            last_event: self.tuner.last_event().map(str::to_owned),
            setpoint,
            fan_duty_percent: self.choice.and(self.fan.sent),
            fan_target_c: self.choice.map(|_| self.fan_target_c()),
            averaging_progress: self.choice.map(|_| {
                let (ticks, needed) = self.tuner.averaging_progress();
                AveragingProgress { ticks, needed }
            }),
            continuous_ceiling_w: self.choice.and(self.continuous_ceiling_w),
            continuous: self.tuner.continuous(),
            events: self.events(),
            best: self.tuner.best_point().map(|(sp, j)| AutoTuneBest {
                freq_mhz: sp.frequency_mhz,
                voltage_mv: sp.core_voltage_mv,
                j_th: j,
            }),
            per_chip: self.chip_status.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_seed_from_canaan_rows_on_the_unit_vf_line() {
        let mut o = AutoTune::with_envelope_and_cali(NANO3S_ENVELOPE, Some(canaan_cali_modes()));
        // Uncalibrated, nothing measured yet: rows + 520 mV.
        let (f, mv) = o.seed_point(TuneChoice::Profile(TuneProfile::Efficient)).unwrap();
        assert_eq!(f, [302, 322, 342, 362]);
        assert_eq!(mv, 3834);
        let (f, _) = o.seed_point(TuneChoice::Profile(TuneProfile::Quiet)).unwrap();
        assert_eq!(f, [174, 194, 214, 234]);
        let (f, mv) = o.seed_point(TuneChoice::Profile(TuneProfile::MaxHash)).unwrap();
        assert_eq!((f[0], mv), (396, 3990));
        assert_eq!(o.seed_point(TuneChoice::Target(TuneTarget::Power(100.0))), None);
        // A clean point measured at 302 @ 3808 teaches +508.
        o.enable(TuneProfile::Efficient);
        let m = metrics_from_readings(60.0, 92.0, 4800, 302, 3808, 1.5).unwrap();
        let _ = o.evaluate(&m);
        assert_eq!(o.vf_offset_mv(), 508);
        // A dirty point doesn't.
        let mut o2 = AutoTune::with_envelope_and_cali(NANO3S_ENVELOPE, Some(canaan_cali_modes()));
        o2.enable(TuneProfile::Efficient);
        let _ = o2.evaluate(&metrics_from_readings(60.0, 65.0, 300, 302, 3314, 70.0).unwrap());
        assert_eq!(o2.vf_offset_mv(), canaan::UNCALIBRATED_VF_OFFSET_MV);
        // A calibrated unit trusts its own rows.
        o2.set_calibrated(true);
        assert_eq!(o2.vf_offset_mv(), 0);
    }

    #[test]
    fn tuner_commands_stay_on_the_vf_line() {
        let rows = canaan::ROWS;
        // The v5.2 failure: continuous trim walking 320 MHz down to 3574 mV.
        let (cmds, moved) = constrain_to_vf(vec![AutoTuneCmd::SetVoltage(3574)], &rows, 520, 320.0, 3834);
        let (lo, _) = vf_window(&rows, 320.0, 520);
        assert_eq!(cmds, vec![AutoTuneCmd::SetVoltage(lo)]);
        assert_eq!(moved, Some(lo));
        assert!(lo > 3574);
        // Clock up across the line: rail first, then clock.
        let (cmds, _) = constrain_to_vf(vec![AutoTuneCmd::SetMode([396, 416, 436, 456])], &rows, 520, 302.0, 3808);
        let (lo396, _) = vf_window(&rows, 396.0, 520);
        assert_eq!(cmds, vec![AutoTuneCmd::SetVoltage(lo396), AutoTuneCmd::SetMode([396, 416, 436, 456])]);
        // Clock down below the window: clock first, then rail.
        let (cmds, _) = constrain_to_vf(vec![AutoTuneCmd::SetMode([174, 194, 214, 234])], &rows, 520, 396.0, 3990);
        let (_, hi174) = vf_window(&rows, 174.0, 520);
        assert_eq!(cmds, vec![AutoTuneCmd::SetMode([174, 194, 214, 234]), AutoTuneCmd::SetVoltage(hi174)]);
        // Inside the window: untouched.
        let (cmds, moved) = constrain_to_vf(vec![AutoTuneCmd::SetVoltage(3808)], &rows, 520, 302.0, 3834);
        assert_eq!((cmds, moved), (vec![AutoTuneCmd::SetVoltage(3808)], Some(3808)));
        // Never 3600, always on the grid.
        for f in [174.0, 250.0, 302.0, 350.0, 396.0, 432.0] {
            let (lo, hi) = vf_window(&rows, f, 520);
            assert!(lo <= hi && lo != 3600 && hi != 3600);
            assert_eq!(snap_voltage_mv(lo as i64) as i32, lo);
        }
    }

    #[test]
    fn tuner_window_keeps_the_high_floor() {
        let rows = canaan::ROWS;
        for f in [384.0, 390.0, 396.0, 420.0] {
            let (lo, hi) = vf_window(&rows, f, 520);
            assert!(lo >= canaan::HIGH_MIN_RAIL_MV, "{f} MHz window starts at {lo}");
            assert!(hi >= lo);
        }
        // A trim at 396 MHz cannot settle below 3964 mV.
        let (cmds, _) = constrain_to_vf(vec![AutoTuneCmd::SetVoltage(3886)], &rows, 520, 396.0, 3990);
        assert_eq!(cmds, vec![AutoTuneCmd::SetVoltage(canaan::HIGH_MIN_RAIL_MV)]);
        // Clock up to High from Mid raises the rail to the floor first.
        let (cmds, _) = constrain_to_vf(vec![AutoTuneCmd::SetMode([390, 410, 430, 450])], &rows, 520, 302.0, 3834);
        assert_eq!(cmds[0], AutoTuneCmd::SetVoltage(vf_window(&rows, 390.0, 520).0));
        assert!(vf_window(&rows, 390.0, 520).0 >= canaan::HIGH_MIN_RAIL_MV);
        // Mid keeps its own window.
        assert!(vf_window(&rows, 302.0, 520).0 < canaan::HIGH_MIN_RAIL_MV);
    }

    #[test]
    fn voltage_snaps_to_the_grid_and_skips_3600() {
        assert_eq!(snap_voltage_mv(3392), 3392);
        assert_eq!(snap_voltage_mv(3496), 3496);
        assert_eq!(snap_voltage_mv(3704), 3704);
        assert_eq!(snap_voltage_mv(3600), 3574);
        assert_eq!(snap_voltage_mv(3605), 3574); // rounds to 3600, then steps down
        assert_eq!(snap_voltage_mv(3614), 3626);
        assert_eq!(snap_voltage_mv(3500), 3496);
    }

    #[test]
    fn voltage_clamps_to_the_envelope() {
        // Canaan VOL_MIN..VOL_MAX on the grid.
        assert_eq!(snap_voltage_mv(1000), 3210);
        assert_eq!(snap_voltage_mv(3380), 3392);
        assert_eq!(snap_voltage_mv(3790), 3782);
        assert_eq!(snap_voltage_mv(3805), 3808);
        assert_eq!(snap_voltage_mv(9000), 3990);
    }

    #[test]
    fn domain_freqs_are_clamped_and_spaced() {
        assert_eq!(domain_freqs(210.0), [210, 230, 250, 270]);
        assert_eq!(domain_freqs(338.0), [338, 358, 378, 398]);
        // Canaan V/F range: Low pll_start 174 .. High 396 + aging 36 = 432.
        assert_eq!(domain_freqs(396.0), [396, 416, 436, 456]);
        assert_eq!(domain_freqs(440.0), [432, 452, 472, 492]);
        assert_eq!(domain_freqs(100.0), [174, 194, 214, 234]);
        assert_eq!(domain_freqs(900.0), [432, 452, 472, 492]);
    }

    #[test]
    fn metrics_map_units_and_reject_idle_chain() {
        let m = metrics_from_readings(68.5, 95.8, 4880, 338, 3704, 3.2).unwrap();
        assert_eq!(m.asic_temp_c, 68.5);
        assert_eq!(m.power_w, 95.8_f64 as f32);
        assert!((m.hashrate_ths - 4.88).abs() < 1e-6);
        assert_eq!(m.frequency_mhz, 338.0);
        assert_eq!(m.core_voltage_mv, 3704);
        assert_eq!(m.fail_rate_pct, Some(3.2));
        assert_eq!(m.fan_auto, None);
        assert!(metrics_from_readings(0.0, 95.0, 4000, 338, 3704, 3.0).is_none());
        assert!(metrics_from_readings(60.0, 0.0, 4000, 338, 3704, 3.0).is_none());
        assert_eq!(
            metrics_from_readings(60.0, 50.0, 4000, 338, 3704, f32::NAN).unwrap().fail_rate_pct,
            None
        );
    }

    #[test]
    fn actions_map_to_commands() {
        assert_eq!(
            action_to_cmds(TuneAction::SetFrequency(300.0)),
            vec![AutoTuneCmd::SetMode([300, 320, 340, 360])]
        );
        assert_eq!(action_to_cmds(TuneAction::SetVoltage(3600)), vec![AutoTuneCmd::SetVoltage(3574)]);
        assert!(action_to_cmds(TuneAction::SetFanFull).is_empty());
        assert!(action_to_cmds(TuneAction::RestoreFanAuto).is_empty());
        assert!(action_to_cmds(TuneAction::SetFanMinPercent(40)).is_empty());
    }

    #[test]
    fn enabling_clears_the_other_loops() {
        let (mut p, mut t, mut a) = (Some(90.0), Some(80.0), Some(4.0));
        assert!(clear_other_loops(&mut p, &mut t, &mut a));
        assert_eq!((p, t, a), (None, None, None));
        assert!(!clear_other_loops(&mut p, &mut t, &mut a));
    }

    #[test]
    fn startup_exclusivity_prefers_auto_tune_and_autotune_hashrate() {
        assert!(startup_loop_allowed(None, None));
        assert!(!startup_loop_allowed(Some(TuneChoice::Profile(TuneProfile::Efficient)), None));
        assert!(!startup_loop_allowed(None, Some(4.0)));
    }

    #[test]
    fn directive_round_trips() {
        for p in [
            None,
            Some(TuneProfile::Quiet),
            Some(TuneProfile::Efficient),
            Some(TuneProfile::Balanced),
            Some(TuneProfile::MaxHash),
        ] {
            let d = directive_for(p);
            assert_eq!(parse_directive(d.strip_prefix("auto_tune:").unwrap()), Ok(p));
        }
        assert!(parse_directive("turbo").is_err());
    }

    #[test]
    fn request_accepts_null_and_names() {
        let r: AutoTuneRequest = serde_json::from_str(r#"{"profile":null}"#).unwrap();
        assert_eq!(r.profile, Some(None));
        assert_eq!(r.profile_change(), Some(None));
        let r: AutoTuneRequest = serde_json::from_str(r#"{"profile":"max_hash"}"#).unwrap();
        assert_eq!(r.profile, Some(Some(TuneProfile::MaxHash)));
        // `{}` is still "off"; a bare fan target leaves the profile alone.
        let r: AutoTuneRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(r.profile_change(), Some(None));
        let r: AutoTuneRequest = serde_json::from_str(r#"{"chip_temp_target_c":75}"#).unwrap();
        assert_eq!(r.profile_change(), None);
        assert!(r.validate().is_ok());
        for bad in ["59.9", "92.1", "0", "200"] {
            let r: AutoTuneRequest =
                serde_json::from_str(&format!(r#"{{"chip_temp_target_c":{bad}}}"#)).unwrap();
            assert!(r.validate().is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<AutoTuneRequest>(r#"{"profile":"nope"}"#).is_err());
    }

    #[test]
    fn power_ceiling_and_backstop() {
        // 140 W EPR supply: our 130 W cap beats safety trip 137 - 3.
        assert_eq!(auto_tune_power_ceiling(140.0, 137.0), 130.0);
        // 100 W SPR contract: 80 W, safety trip (100 - margin) is higher.
        assert_eq!(auto_tune_power_ceiling(100.0, 97.0), 80.0);
        // Override/contract looser than the trip: the trip - 3 W wins.
        assert_eq!(auto_tune_power_ceiling(200.0, 137.0), 130.0);
        // No PD reading (INFINITY): trip - 3 W.
        assert_eq!(auto_tune_power_ceiling(f64::INFINITY, 137.0), 130.0);
        // A low trip still wins over the cap.
        assert_eq!(auto_tune_power_ceiling(140.0, 120.0), 117.0);
        assert_eq!(auto_tune_power_ceiling(1.0, 1.0), 0.0);
        assert_eq!(backstop_freqs([338, 358, 378, 398]), [308, 328, 348, 368]);
        assert_eq!(backstop_freqs([110, 120, 130, 140]), [100, 100, 100, 110]);
    }

    #[test]
    fn voltage_clamps_stay_on_the_grid() {
        assert_eq!(snap_voltage_mv(3800), 3808);
        assert_eq!(snap_voltage_mv(9999), 3990);
        assert_eq!(snap_voltage_mv(3392), 3392);
        assert_eq!(snap_voltage_mv(1000), 3210);
        assert_eq!(snap_voltage_mv(3600), 3574);
        assert_eq!(snap_voltage_mv(3704), 3704);
    }

    #[test]
    fn envelope_is_nano_shaped() {
        let e = NANO3S_ENVELOPE;
        assert_eq!(e.settle_cycles as u64 * AUTO_TUNE_TICK.as_secs(), 420);
        // Averaging starts past one ~131 s SmartSpeed window.
        assert!(e.judge_skip_cycles as u64 * AUTO_TUNE_TICK.as_secs() >= 132);
        assert_eq!((e.min_freq_mhz, e.max_freq_mhz), (174.0, 432.0));
        assert_eq!((e.min_voltage_mv, e.max_voltage_mv), (3210, 3990));
        assert_eq!(e.power_settle_cycles as u64 * AUTO_TUNE_TICK.as_secs(), 60);
        assert!(e.average_judgement);
        assert_eq!(e.best_point_margin_w, 3.0);
        assert_eq!(e.voltage_step_mv, 26);
        assert!(e.forbidden_voltages_mv.contains(&3600));
        assert_eq!(e.max_fail_rate_pct, Some(4.0));
    }

    #[test]
    fn wrapper_ticks_on_wall_clock_and_power_ceiling_wins() {
        let mut o = AutoTune::new();
        let t0 = std::time::Instant::now();
        assert!(!o.tick_due(t0)); // disabled
        o.enable(TuneProfile::MaxHash);
        assert!(o.tick_due(t0));
        assert!(!o.tick_due(t0 + Duration::from_secs(5)));
        assert!(o.tick_due(t0 + AUTO_TUNE_TICK));
        // A PSU ceiling of 80 W makes 90 W a breach: the clock must come down.
        o.set_power_ceiling(80.0);
        let m = Metrics {
            asic_temp_c: 60.0,
            power_w: 90.0,
            hashrate_ths: 4.0,
            frequency_mhz: 338.0,
            core_voltage_mv: 3704,
            fan_min_percent: None,
            fan_auto: None,
            fail_rate_pct: Some(2.0),
        };
        let mut cmds = vec![];
        for _ in 0..AUTO_TUNE_SETTLE_CYCLES {
            cmds = o.evaluate(&m);
            if !cmds.is_empty() {
                break;
            }
        }
        assert!(matches!(cmds.first(), Some(AutoTuneCmd::SetMode(f)) if f[0] < 338));
        assert_eq!(o.disable(), None);
        assert!(!o.is_enabled());
    }

    const SAMPLE_CALI: &str = "[mode0]\ncali_param0 = 62-80-3392-210-20\ncali_param1 = x\n\n[mode1]\ncali_param0 = 95-85-3496-338-20\n[mode2]\n# comment\ncali_param0 = 133-90-3704-420-20\n";

    #[test]
    fn cali_parses_the_sample_file() {
        let c = parse_cali(SAMPLE_CALI).unwrap();
        assert_eq!(c[0], CaliMode { power_w: 62.0, temp_c: 80.0, mv: 3392, mhz: 210, spacing_mhz: 20 });
        assert_eq!(c[1].mv, 3496);
        assert_eq!(c[2].mhz, 420);
    }

    #[test]
    fn cali_rejects_malformed_or_missing() {
        assert_eq!(parse_cali(""), None);
        assert_eq!(parse_cali("[mode0]\ncali_param0 = 62-80-3392-210-20\n"), None); // modes missing
        assert_eq!(parse_cali(&SAMPLE_CALI.replace("62-80-3392-210-20", "62-80-3392-210")), None); // 4 fields
        assert_eq!(parse_cali(&SAMPLE_CALI.replace("62-80-3392-210-20", "x-80-3392-210-20")), None);
        assert_eq!(parse_cali(&SAMPLE_CALI.replace("133-90-3704-420-20", "133-90-4100-420-20")), None); // > 3990 mV
        assert_eq!(parse_cali(&SAMPLE_CALI.replace("133-90-3704-420-20", "133-98-3704-420-20")), None); // >= backstop
        assert_eq!(parse_cali(&SAMPLE_CALI.replace("133-90", "50-90")), None); // power not rising
        // No file: Canaan's rows stand in (and say so).
        let (env, cali, from_file) = load_envelope_with_cali("/nonexistent/hashrate_cali.ini");
        assert!(!from_file);
        assert_eq!(cali, Some(canaan_cali_modes()));
        assert_eq!(env, envelope_from_cali(&canaan_cali_modes()));
    }

    #[test]
    fn envelope_from_the_sample_cali() {
        let e = envelope_from_cali(&parse_cali(SAMPLE_CALI).unwrap());
        assert_eq!(e.min_voltage_mv, 3392);
        assert_eq!((e.quiet.temp_c, e.quiet.power_w), (80.0, 62.0));
        assert_eq!((e.efficient.temp_c, e.efficient.power_w), (80.0, 95.0));
        assert_eq!((e.balanced.temp_c, e.balanced.power_w), (90.0, 95.0));
        assert_eq!((e.max_hash.temp_c, e.max_hash.power_w), (90.0, 130.0));
        // Hard limits and tuner behavior come from the constants.
        assert_eq!(e.max_voltage_mv, 3990);
        assert_eq!(e.forbidden_voltages_mv, &[3600]);
        assert!(e.average_judgement);
        assert_eq!(e.best_point_margin_w, 3.0);
        assert!(e.max_hash.temp_c < BACKSTOP_TEMP_C as f32);
    }

    // --- fan loop ------------------------------------------------------------

    fn st_at(duty: f32) -> FanState {
        FanState { duty, sent: Some(duty.round() as u8), hold_full: false, prev_temp: None, pre_full_duty: None }
    }

    #[test]
    fn fan_step_response_and_write_threshold() {
        // 3 C over target, Kp 2: +6 %.
        let mut st = st_at(50.0);
        assert_eq!(fan_step(&mut st, Some(78.0), 85.0, 75.0, false), Some(56));
        // 1 C under target: -2 %, below the 3 % write threshold -> no write,
        // but the internal duty still moved.
        assert_eq!(fan_step(&mut st, Some(74.0), 85.0, 75.0, false), None);
        assert_eq!(st.duty_percent(), 54);
        // Another -2 % accumulates past the threshold -> write.
        assert_eq!(fan_step(&mut st, Some(74.0), 85.0, 75.0, false), Some(52));
    }

    #[test]
    fn fan_step_clamps_to_20_and_100() {
        let mut st = st_at(30.0);
        assert_eq!(fan_step(&mut st, Some(60.0), 85.0, 75.0, false), Some(20)); // -30 -> clamp
        assert_eq!(fan_step(&mut st, Some(60.0), 85.0, 75.0, false), None);
        assert_eq!(st.duty_percent(), 20);
        let mut st = st_at(95.0);
        assert_eq!(fan_step(&mut st, Some(82.0), 85.0, 75.0, false), Some(100));
        assert_eq!(fan_step(&mut st, Some(82.0), 85.0, 75.0, false), None); // already 100
    }

    #[test]
    fn auto_tune_directive_parses_the_chip_switch() {
        let d = parse_auto_tune_directive("keep;chip=on").unwrap();
        assert_eq!((d.profile, d.chip_tune, d.fan_target_c), (None, Some(true), None));
        let d = parse_auto_tune_directive("balanced;fan=80;chip=off").unwrap();
        assert_eq!(d.chip_tune, Some(false));
        assert_eq!(d.fan_target_c, Some(80.0));
        assert!(parse_auto_tune_directive("keep;chip=maybe").is_err());
        // A per-chip switch alone keeps the profile.
        let r = AutoTuneRequest { per_chip: Some(true), ..Default::default() };
        assert_eq!(r.profile_change(), None);
    }

    #[test]
    fn auto_tune_directive_parses_the_continuous_switch() {
        let d = parse_auto_tune_directive("keep;continuous=on").unwrap();
        assert_eq!((d.profile, d.continuous, d.fan_target_c), (None, Some(true), None));
        let d = parse_auto_tune_directive("balanced;continuous=off").unwrap();
        assert_eq!(d.continuous, Some(false));
        assert!(parse_auto_tune_directive("keep;continuous=maybe").is_err());
        // A continuous switch alone keeps the profile.
        let r = AutoTuneRequest { continuous: Some(true), ..Default::default() };
        assert_eq!(r.profile_change(), None);
    }

    #[test]
    fn fan_takeover_starts_from_current_duty() {
        let mut st = FanState::starting_at(Some(30));
        // At target: first write is the current duty, not 100 %.
        assert_eq!(fan_step(&mut st, Some(75.0), 85.0, 75.0, false), Some(30));
        assert_eq!(FanState::starting_at(Some(5)).duty_percent(), 20);
        assert_eq!(FanState::starting_at(None).duty_percent(), 100);
    }

    #[test]
    fn fan_step_first_write_and_small_moves() {
        let mut st = FanState::default();
        // Nothing sent yet: the first step always writes.
        assert_eq!(fan_step(&mut st, Some(75.0), 85.0, 75.0, false), Some(100));
        assert_eq!(fan_step(&mut st, Some(75.0), 85.0, 75.0, false), None);
    }

    #[test]
    fn fan_hot_sample_goes_to_100_and_holds_until_cap_minus_5() {
        let mut st = st_at(40.0);
        // Mild over-cap (85.5 < 85 + 3): steps up proportionally (+20 capped) instead of jumping to 100 %.
        assert_eq!(fan_step(&mut st, Some(85.5), 85.0, 80.0, false), Some(60));
        // Severe over-cap (>= cap + 3.0 = 88.0): saves pre_full_duty=60 and latches 100 %.
        assert_eq!(fan_step(&mut st, Some(88.0), 85.0, 80.0, false), Some(100));
        // Cooled to 82 (< cap but not < cap-5): still held at 100.
        assert_eq!(fan_step(&mut st, Some(82.0), 85.0, 80.0, false), None);
        assert_eq!(st.duty_percent(), 100);
        // 79.0 < 80: released, resumes from pre_full_duty (60 + 8 = 68) - 2 = 66 instead of staying at 98!
        assert_eq!(fan_step(&mut st, Some(79.0), 85.0, 80.0, false), Some(66));
        assert_eq!(st.duty_percent(), 66);
        // Further cooling to 75 (5 C below target, inside 8 C band) steps down by -6 % (capped) to 60 %.
        assert_eq!(fan_step(&mut st, Some(75.0), 85.0, 80.0, false), Some(60));
        // Rising temperature (75 -> 78, +3 C/tick inside 6 C below target) pre-boosts by +4.5 % to 65 %!
        assert_eq!(fan_step(&mut st, Some(78.0), 85.0, 80.0, false), Some(65));
    }

    #[test]
    fn fan_missing_or_implausible_temp_forces_100() {
        for bad in [None, Some(0.0), Some(-5.0), Some(150.1), Some(f32::NAN), Some(f32::INFINITY)] {
            let mut st = st_at(30.0);
            assert_eq!(fan_step(&mut st, bad, 85.0, 80.0, false), Some(100), "{bad:?}");
        }
        // Back to PI once a plausible reading returns (no latch for a glitch).
        let mut st = st_at(30.0);
        fan_step(&mut st, None, 85.0, 80.0, false);
        assert_eq!(fan_step(&mut st, Some(70.0), 85.0, 80.0, false), Some(80));
    }

    #[test]
    fn fan_tuner_full_is_forced_and_restore_goes_back_to_pi() {
        let mut st = st_at(40.0);
        assert_eq!(fan_step(&mut st, Some(60.0), 85.0, 80.0, true), Some(100));
        // Cool, but the latch stays until temp < cap - 5.
        assert_eq!(fan_step(&mut st, Some(83.0), 85.0, 80.0, false), None);
        assert_eq!(st.duty_percent(), 100);
        st.restore(Some(83.0), 85.0); // too warm: ignored
        assert!(st.hold_full);
        st.restore(Some(70.0), 85.0);
        assert!(!st.hold_full);
        // Restore with a missing reading does not release.
        st.hold_full = true;
        st.restore(None, 85.0);
        assert!(st.hold_full);
    }

    fn fan_metrics(temp: f32) -> Metrics {
        Metrics {
            asic_temp_c: temp,
            power_w: 80.0,
            hashrate_ths: 4.0,
            frequency_mhz: 338.0,
            core_voltage_mv: 3704,
            fan_min_percent: None,
            fan_auto: None,
            fail_rate_pct: Some(2.0),
        }
    }

    #[test]
    fn auto_tune_fan_loop_target_default_override_and_disable_restores_auto() {
        let mut o = AutoTune::new();
        assert_eq!(o.fan_tick(Some(70.0)), None); // disabled: never touches the fan
        o.enable(TuneProfile::Efficient); // NANO3S_ENVELOPE efficient temp cap 80
        assert_eq!(o.fan_target_c(), 68.0); // Efficient default
        o.set_fan_target(Some(70.0));
        assert_eq!(o.fan_target_c(), 70.0);
        o.set_fan_target(Some(87.0)); // never closer than 2 C to the cap
        assert_eq!(o.fan_target_c(), 78.0);
        o.set_fan_target(Some(30.0)); // out of range: ignored
        assert_eq!(o.fan_target_c(), 68.0);
        for (p, want) in [
            (TuneProfile::Quiet, 65.0),
            (TuneProfile::Balanced, 88.0), // cap 90.0 - 2.0 = 88.0 (optimal 90C clamped by Balanced cap)
            (TuneProfile::MaxHash, 88.0),  // Canaan High temp 90 C - 2 = 88.0
        ] {
            let mut o = AutoTune::new();
            o.enable(p);
            let expect = default_fan_target_c(Some(p), o.tuner.temp_cap_c());
            assert_eq!(o.fan_target_c(), expect);
            assert_eq!(expect, want, "{p:?}");
        }
        assert_eq!(o.fan_tick(Some(75.0)), Some(AutoTuneCmd::FanManual(100)));
        assert_eq!(o.fan_tick(Some(75.0)), None);
        assert_eq!(o.disable(), Some(AutoTuneCmd::Fan("fan:auto,")));
        assert_eq!(o.fan_tick(Some(90.0)), None);
        // Never took the fan -> nothing to hand back.
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Efficient);
        assert_eq!(o.disable(), None);
    }

    #[test]
    fn tuner_temp_breach_routes_through_the_fan_loop() {
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Efficient); // temp cap 80, full latch >= 83
        o.fan_tick(Some(70.0));
        o.fan.duty = 40.0;
        o.fan.sent = Some(40);
        // Mild over-cap (81 C < 83 C): core asks for SetFanMinPercent(45),
        // fan_tick ramps smoothly (< 100) instead of slamming 100 %.
        assert!(o.evaluate(&fan_metrics(81.0)).is_empty());
        assert!(matches!(
            o.fan_tick(Some(81.0)),
            Some(AutoTuneCmd::FanManual(d)) if d >= 45 && d < 100
        ));
        // Severe over-cap (83.5 C >= 83 C): forces 100 % and holds until < 75 C.
        assert!(o.evaluate(&fan_metrics(83.5)).is_empty());
        assert_eq!(o.fan_tick(Some(83.5)), Some(AutoTuneCmd::FanManual(100)));
        // 76 C: under the cap but inside the release band -> stays 100.
        assert_eq!(o.fan_tick(Some(76.0)), None);
        assert_eq!(o.fan.duty_percent(), 100);
        // 60 C: released, PI ramps down from 100 (target 68).
        o.fan_tick(Some(60.0));
        assert!(o.fan.duty_percent() < 100);
    }

    #[test]
    fn fan_step_gradually_ramps_on_rising_temp_and_mild_cap_overshoot_without_100_jump() {
        // Reproduces .37 Balanced (target 88.0 C, cap 90.0 C): a small cool dip
        // must not dump duty below 28 %, rising temps below target must ramp up
        // proactively, and 90.1 C must step up smoothly instead of hitting 100 %.
        let mut st = st_at(30.0);
        assert_eq!(fan_step(&mut st, Some(85.1), 90.0, 88.0, false), None);
        assert_eq!(st.duty_percent(), 28);

        assert_eq!(fan_step(&mut st, Some(85.8), 90.0, 88.0, false), None); // +1.05 -> 29.05
        assert_eq!(fan_step(&mut st, Some(86.2), 90.0, 88.0, false), None); // +1.5  -> 30.55
        assert_eq!(fan_step(&mut st, Some(86.6), 90.0, 88.0, false), None); // +1.5  -> 32.05
        assert_eq!(fan_step(&mut st, Some(87.0), 90.0, 88.0, false), Some(34));
        assert_eq!(fan_step(&mut st, Some(88.4), 90.0, 88.0, false), Some(38));

        let at_90_1 = fan_step(&mut st, Some(90.1), 90.0, 88.0, false);
        assert!(matches!(at_90_1, Some(d) if (45..80).contains(&d)), "got {at_90_1:?}");
        assert_eq!(fan_step(&mut st, Some(93.0), 90.0, 88.0, false), Some(100));
    }

    #[test]
    fn manual_fan_override_pauses_auto_tune_fan_loop_and_auto_resumes() {
        assert_eq!(parse_fan_control_override("fan:manual,100"), Some(Some(100)));
        assert_eq!(parse_fan_control_override("fan:manual,0"), Some(Some(0)));
        assert_eq!(parse_fan_control_override("fan:manual,101"), None);
        assert_eq!(parse_fan_control_override("fan:auto,"), Some(None));
        assert_eq!(parse_fan_control_override("fan_chip_temp_target:80"), Some(None));
        assert_eq!(parse_fan_control_override("pause"), None);

        let mut o = AutoTune::new();
        o.enable(TuneProfile::Balanced);
        assert!(matches!(o.fan_tick(Some(75.0)), Some(AutoTuneCmd::FanManual(d)) if d < 100));

        // Manual override pauses the auto-tune fan loop across cool ticks
        // and returns FanManual(100) to re-assert the harness file.
        assert_eq!(o.set_manual_fan(Some(100)), Some(AutoTuneCmd::FanManual(100)));
        assert_eq!(o.manual_fan(), Some(100));
        for _ in 0..5 {
            assert_eq!(o.fan_tick(Some(60.0)), None);
        }
        assert_eq!(o.fan.duty_percent(), 100);

        // Selecting auto clears the manual override and lets AutoTune reclaim fan control.
        assert_eq!(o.disable(), None);
        o.enable(TuneProfile::Balanced);
        assert_eq!(o.fan_tick(Some(60.0)), None);
        assert_eq!(o.set_manual_fan(None), None);
        assert_eq!(o.manual_fan(), None);
        assert!(matches!(o.fan_tick(Some(60.0)), Some(AutoTuneCmd::FanManual(_))));
        assert_eq!(o.disable(), Some(AutoTuneCmd::Fan("fan:auto,")));

        // Setting a chip-temp fan target also clears manual mode.
        o.enable(TuneProfile::Balanced);
        assert_eq!(o.set_manual_fan(Some(80)), Some(AutoTuneCmd::FanManual(80)));
        o.set_fan_target(Some(75.0));
        assert_eq!(o.manual_fan(), None);
        assert!(matches!(o.fan_tick(Some(60.0)), Some(AutoTuneCmd::FanManual(_))));
    }

    #[test]
    fn manual_fan_override_resends_duty_after_race_with_fan_tick() {
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Balanced);
        // Simulate fan_tick overwriting /tmp/harness_control in the same worker
        // iteration after write_fan_control_command wrote fan:manual,100.
        assert!(matches!(
            o.fan_tick(Some(75.0)),
            Some(AutoTuneCmd::FanManual(d)) if d < 100
        ));
        // When run_worker syncs MANUAL_FAN_DUTY on the next check, set_manual_fan
        // must emit FanManual(100) so /tmp/harness_control is re-asserted rather
        // than leaving the harness stuck at the stale auto-tuner duty.
        assert_eq!(o.set_manual_fan(Some(100)), Some(AutoTuneCmd::FanManual(100)));
        assert_eq!(o.fan.sent, Some(100));
        assert_eq!(o.fan_tick(Some(75.0)), None);
    }

    #[test]
    fn invalidate_fan_cache_forces_resend_on_next_tick() {
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Balanced);
        assert_eq!(o.set_manual_fan(Some(50)), Some(AutoTuneCmd::FanManual(50)));
        assert_eq!(o.fan.sent, Some(50));
        // Same manual duty: fan_tick emits nothing.
        assert_eq!(o.fan_tick(Some(75.0)), None);
        // After emergency 100% override, invalidating the cache forces fan_tick to re-assert.
        o.invalidate_fan_cache();
        assert_eq!(o.fan.sent, None);
        assert_eq!(o.fan_tick(Some(75.0)), Some(AutoTuneCmd::FanManual(50)));
        assert_eq!(o.fan.sent, Some(50));
        assert_eq!(o.fan_tick(Some(75.0)), None);
    }

    #[test]
    fn manual_fan_override_forces_full_fan_on_thermal_breach_and_restores_manual_duty() {
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Efficient); // temp cap 80 C, release < 75 C
        assert_eq!(o.set_manual_fan(Some(0)), Some(AutoTuneCmd::FanManual(0)));
        assert_eq!(o.fan_tick(Some(65.0)), None);
        assert_eq!(o.fan.duty_percent(), 0);

        // Breach (> 80 C): evaluate records SetFanFull and fan_tick forces 100 %
        // even though manual fan override is active.
        assert!(o.evaluate(&fan_metrics(81.0)).is_empty());
        assert_eq!(o.fan_tick(Some(81.0)), Some(AutoTuneCmd::FanManual(100)));
        assert_eq!(o.fan.duty_percent(), 100);

        // Inside release band (76 C >= 75 C): hold 100 %, even if user updates
        // manual duty mid-breach.
        assert_eq!(o.fan_tick(Some(76.0)), None);
        assert_eq!(o.set_manual_fan(Some(20)), Some(AutoTuneCmd::FanManual(100)));
        assert_eq!(o.fan.duty_percent(), 100);

        // Cooled below release threshold (70 C < 75 C): restore the user's manual
        // duty (20 %), never fan:auto, and stay paused on subsequent cool ticks.
        let _ = o.evaluate(&fan_metrics(70.0));
        assert_eq!(o.fan_tick(Some(70.0)), Some(AutoTuneCmd::FanManual(20)));
        assert_eq!(o.fan.duty_percent(), 20);
        assert_eq!(o.fan_tick(Some(65.0)), None);
    }

    #[test]
    fn auto_tune_directive_round_trips_with_fan_target() {
        let d = parse_auto_tune_directive("efficient;fan=72.5").unwrap();
        assert_eq!(d, AutoTuneDirective { profile: Some(Some(TuneChoice::Profile(TuneProfile::Efficient))), fan_target_c: Some(72.5), chip_tune: None, continuous: None });
        let d = parse_auto_tune_directive("keep;fan=75").unwrap();
        assert_eq!(d, AutoTuneDirective { profile: None, fan_target_c: Some(75.0), chip_tune: None, continuous: None });
        assert_eq!(parse_auto_tune_directive("off").unwrap().profile, Some(None));
        assert!(parse_auto_tune_directive("off;fan=95").is_err());
        assert!(parse_auto_tune_directive("off;bogus=1").is_err());
        for (p, f) in [(None, Some(70.0)), (Some(None), None), (Some(Some(TuneChoice::Profile(TuneProfile::Quiet))), Some(65.0))] {
            let line = directive_for_request(p, f);
            let d = parse_auto_tune_directive(line.strip_prefix("auto_tune:").unwrap()).unwrap();
            assert_eq!((d.profile, d.fan_target_c), (p, f));
        }
    }

    #[test]
    fn status_exposes_events_best_and_ceiling() {
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Efficient);
        o.set_power_ceiling(112.0);
        for _ in 0..AUTO_TUNE_SETTLE_CYCLES {
            o.evaluate(&fan_metrics(60.0));
        }
        o.publish(None);
        let s = read_status();
        assert_eq!(s.continuous_ceiling_w, Some(112.0));
        assert!(!s.continuous);
        assert!(s.events.len() <= 20 && !s.events.is_empty());
        assert!(s.events.iter().all(|e| e.power_w == 80.0 && e.hashrate_ths == 4.0));
        assert!(s.best.is_some_and(|b| (b.j_th - 20.0).abs() < 1e-3));

        o.set_continuous(true);
        o.publish(None);
        assert!(read_status().continuous);
    }

    #[test]
    fn profile_pick_resets_fan_override_and_memory() {
        let env = envelope_from_cali(&parse_cali(SAMPLE_CALI).unwrap());
        let mut o = AutoTune::with_envelope(env);
        o.set_fan_target(Some(80.0));
        o.enable(TuneProfile::Balanced);
        o.restore_memory(SearchMemory {
            best: TuneSetpoint { frequency_mhz: 308.0, core_voltage_mv: 3756 },
            best_hashrate_ths: 5.26,
            best_j_th: 20.21,
            probe_floor_mv: 0,
            probe_ceiling_mhz: 450.0,
        });
        assert!(o.memory().is_some());

        // pick_profile with None resets fan target to Balanced default (88.0) and clears memory
        o.pick_profile(TuneProfile::Balanced, None);
        assert_eq!(o.fan_target_c(), 88.0);
        assert!(o.memory().is_none());

        // pick_profile with Some(78.0) sets fan target to 78.0
        o.pick_profile(TuneProfile::Balanced, Some(78.0));
        assert_eq!(o.fan_target_c(), 78.0);
    }

    #[test]
    fn pick_profile_cross_profile_switch_adopts_new_profile_default_fan_target() {
        let env = envelope_from_cali(&parse_cali(SAMPLE_CALI).unwrap());
        let mut o = AutoTune::with_envelope(env);
        // Start on Efficient (default target 68.0 C)
        o.pick_profile(TuneProfile::Efficient, None);
        assert_eq!(o.fan_target_c(), 68.0);

        // Switch Efficient -> Balanced with None fan target: must land on Balanced's default (88.0 C),
        // not keep the old profile's 68.0 C
        o.pick_profile(TuneProfile::Balanced, None);
        assert_eq!(o.fan_target_c(), 88.0);
    }

    #[test]
    fn fan_step_holds_on_rising_temp_and_maintains_28_floor_near_high_target() {
        let mut st = st_at(34.0);
        // Cooling slightly at 84.5 C (within 2.5 C of 86.0 C target): steps down to 31 %, then clamps at 28 % floor.
        assert_eq!(fan_step(&mut st, Some(84.5), 90.0, 86.0, false), Some(31));
        assert_eq!(fan_step(&mut st, Some(84.5), 90.0, 86.0, false), Some(28));
        assert_eq!(fan_step(&mut st, Some(84.5), 90.0, 86.0, false), None);
        assert_eq!(st.duty_percent(), 28);
        // Slowly rising temperature (84.5 -> 84.7 C, dt = +0.2): holds duty instead of stepping down.
        assert_eq!(fan_step(&mut st, Some(84.7), 90.0, 86.0, false), None);
        assert_eq!(st.duty_percent(), 28);
    }

    // --- target mode -------------------------------------------------------

    #[test]
    fn request_target_wins_and_is_validated() {
        let r: AutoTuneRequest =
            serde_json::from_str(r#"{"profile":"balanced","target":{"axis":"power","value":115}}"#).unwrap();
        assert!(r.validate().is_ok());
        assert_eq!(r.profile_change(), Some(Some(TuneChoice::Target(TuneTarget::Power(115.0)))));
        let r: AutoTuneRequest = serde_json::from_str(r#"{"target":{"axis":"hashrate","value":6.0}}"#).unwrap();
        assert_eq!(r.profile_change(), Some(Some(TuneChoice::Target(TuneTarget::Hashrate(6.0)))));
        for bad in [
            r#"{"axis":"power","value":5}"#,
            r#"{"axis":"power","value":141}"#,
            r#"{"axis":"hashrate","value":0}"#,
            r#"{"axis":"hashrate","value":40}"#,
        ] {
            let r: AutoTuneRequest = serde_json::from_str(&format!(r#"{{"target":{bad}}}"#)).unwrap();
            assert!(r.validate().is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<AutoTuneRequest>(r#"{"target":{"axis":"volts","value":1}}"#).is_err());
    }

    #[test]
    fn target_choice_round_trips_through_directive_and_conf_text() {
        for c in [
            None,
            Some(TuneChoice::Profile(TuneProfile::MaxHash)),
            Some(TuneChoice::Target(TuneTarget::Power(115.0))),
            Some(TuneChoice::Target(TuneTarget::Hashrate(6.25))),
        ] {
            assert_eq!(parse_choice(&choice_text(c)), Ok(c));
            let line = directive_for_request(Some(c), Some(80.0));
            let d = parse_auto_tune_directive(line.strip_prefix("auto_tune:").unwrap()).unwrap();
            assert_eq!((d.profile, d.fan_target_c), (Some(c), Some(80.0)));
        }
        // Out of range or malformed targets are rejected, not clamped.
        for bad in ["power:5", "power:nan", "hashrate:", "hashrate:99", "power:abc"] {
            assert!(parse_choice(bad).is_err(), "{bad}");
        }
        // Older firmware reading the new text: not a profile -> treated as off.
        assert!(parse_directive("power:115").is_err());
    }

    #[test]
    fn wrapper_runs_a_target_without_profile_memory() {
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Balanced);
        assert_eq!(o.profile(), Some(TuneProfile::Balanced));
        o.pick(TuneChoice::Target(TuneTarget::Power(115.0)), None);
        assert!(o.is_enabled());
        assert_eq!(o.profile(), None);
        assert_eq!(o.target(), Some(TuneTarget::Power(115.0)));
        // Target mode drives the fan loop like a profile does.
        assert!(o.fan_tick(Some(70.0)).is_some());
        // A target search is never saved as profile memory.
        for _ in 0..AUTO_TUNE_SETTLE_CYCLES {
            o.evaluate(&fan_metrics(60.0));
        }
        assert_eq!(o.memory(), None);
        assert!(o.disable().is_some());
        assert!(!o.is_enabled());
        assert_eq!(o.target(), None);
    }

    #[test]
    fn startup_exclusivity_includes_targets() {
        assert!(!startup_loop_allowed(Some(TuneChoice::Target(TuneTarget::Hashrate(6.0))), None));
    }

    #[test]
    fn target_memory_roundtrip_and_startup_restore() {
        let mem = SearchMemory {
            best: TuneSetpoint { frequency_mhz: 480.0, core_voltage_mv: 3828 },
            best_hashrate_ths: 6.12,
            best_j_th: 22.7,
            probe_floor_mv: 3780,
            probe_ceiling_mhz: 500.0,
        };
        let target = TuneTarget::Power(140.0);
        let formatted = format_target_memory(&(target, mem));
        assert!(formatted.starts_with("power:140,"));
        let (parsed_t, parsed_m) = parse_target_memory(&formatted).expect("parse target_memory");
        assert!(targets_match(target, parsed_t));
        assert_eq!(parsed_m, mem);
        assert!(targets_match(TuneTarget::Power(140.0), TuneTarget::Power(140.004)));
        assert!(!targets_match(TuneTarget::Power(140.0), TuneTarget::Power(130.0)));

        // Even if persisted_pll is stale (e.g. 210 MHz from fallback/manual),
        // boot restore for matching power:140 picks up the remembered setpoint.
        let (pll, mv, restored) = resolve_target_startup(
            Some(TuneChoice::Target(TuneTarget::Power(140.0))),
            Some((parsed_t, parsed_m)),
            Some([210, 210, 210, 210]),
            Some(3678),
            [350, 350, 350, 350],
        );
        assert_eq!(pll, domain_freqs(480.0));
        assert_eq!(mv, Some(3828));
        assert_eq!(restored, Some(mem));

        let mut o = AutoTune::new();
        o.enable_choice(TuneChoice::Target(TuneTarget::Power(140.0)));
        o.restore_memory(restored.unwrap());
        assert_eq!(o.memory(), Some(mem));

        // Different target falls back to persisted pll/mv and restores no memory.
        let (pll2, mv2, restored2) = resolve_target_startup(
            Some(TuneChoice::Target(TuneTarget::Power(120.0))),
            Some((parsed_t, parsed_m)),
            Some([210, 210, 210, 210]),
            Some(3678),
            [350, 350, 350, 350],
        );
        assert_eq!(pll2, [210, 210, 210, 210]);
        assert_eq!(mv2, Some(3678));
        assert_eq!(restored2, None);
    }

    #[test]
    fn reinit_chain_cmd_and_cali_recovery_point_selection() {
        assert_eq!(action_to_cmds(TuneAction::ReinitChain), vec![AutoTuneCmd::ReinitChain]);
        assert_eq!(action_to_cmds(TuneAction::RebootRecovery), vec![AutoTuneCmd::RebootRecovery]);

        let cali = parse_cali(SAMPLE_CALI).unwrap();
        let env = envelope_from_cali(&cali);

        let q = cali_recovery_point(TuneChoice::Profile(TuneProfile::Quiet), &env, Some(&cali)).unwrap();
        assert_eq!(q.frequency_mhz, cali[0].mhz as f32);

        let b = cali_recovery_point(TuneChoice::Profile(TuneProfile::Balanced), &env, Some(&cali)).unwrap();
        assert_eq!(b.frequency_mhz, cali[1].mhz as f32);
        assert_eq!(b.core_voltage_mv, snap_voltage_mv(cali[1].mv as i64) as u16);

        let t = cali_recovery_point(TuneChoice::Target(TuneTarget::Power(140.0)), &env, Some(&cali)).unwrap();
        assert_eq!(t.frequency_mhz, cali[2].mhz as f32);
    }

    #[test]
    fn metrics_allow_stalled_chain_zero_temp_and_recover_from_undervolt_collapse() {
        // Stalled chain (0 GH/s) with 0.0 C (UART brown-out) and valid power
        // still builds 0.0 TH/s metrics so the tuner can advance AVG ticks.
        let stalled = metrics_from_readings(0.0, 55.0, 0, 338, 3522, 0.0).unwrap();
        assert_eq!(stalled.hashrate_ths, 0.0);
        assert_eq!(stalled.asic_temp_c, 0.0);
        assert_eq!(stalled.power_w, 55.0);

        // Hashing (ghsspd_gh > 0) without a valid temp, or non-finite temp, stays None.
        assert!(metrics_from_readings(0.0, 55.0, 4000, 338, 3522, 0.0).is_none());
        assert!(metrics_from_readings(f32::NAN, 55.0, 0, 338, 3522, 0.0).is_none());

        // Establish `best` at 338 MHz @ 3626 mV under Efficient, triggering a trim step down.
        let mut o = AutoTune::new();
        o.enable(TuneProfile::Efficient);
        let good = metrics_from_readings(60.0, 80.0, 4500, 338, 3626, 2.0).unwrap();
        let mut trim_mv = None;
        for _ in 0..AUTO_TUNE_SETTLE_CYCLES {
            for cmd in o.evaluate(&good) {
                if let AutoTuneCmd::SetVoltage(mv) = cmd {
                    trim_mv = Some(mv as u32);
                }
            }
        }
        let trim_mv = trim_mv.expect("Efficient should trim voltage after recording best");
        assert!(trim_mv < 3626);

        // Undervolt collapse drops UART telemetry (temp_max_c = 0.0, ghsspd_gh = 0):
        // averaging_progress must advance rather than freeze at 0/20, and revert
        // to best (3626 mV) after one settle window.
        let collapse = metrics_from_readings(0.0, 55.0, 0, 338, trim_mv, 0.0).unwrap();
        let mut reverted = None;
        for tick in 1..=AUTO_TUNE_SETTLE_CYCLES {
            for cmd in o.evaluate(&collapse) {
                if let AutoTuneCmd::SetVoltage(mv) = cmd {
                    reverted = Some(mv);
                }
            }
            if tick < AUTO_TUNE_SETTLE_CYCLES {
                o.publish(None);
                let prog = read_status().averaging_progress.unwrap();
                assert_eq!(prog.ticks, tick);
                assert_eq!(prog.needed, AUTO_TUNE_SETTLE_CYCLES);
            }
        }
        assert_eq!(reverted, Some(3626));
    }
}
