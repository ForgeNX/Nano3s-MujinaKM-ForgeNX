//! Live per-chip tuning station: telemetry helpers, a 1-minute HW window,
//! and saved vs applied clock targets.
//!
//! SmartSpeed fail/pass registers (`g_ss_fail_count` / `g_ss_pass_count`)
//! are not on the `IPC_MSG_STATUS` wire, so `hw_count` / `hw_1m_count`
//! are the time-integral of the published fail rate (`spd_dh`), in
//! rate-points (one point = 1 % fail × 1 s). The rate itself and the
//! 1-minute average are exact.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// High-row thermal cap, used for headroom and the station's refusal to
/// raise clocks at or above this temperature.
pub const TEMP_LIMIT_C: f64 = 90.0;
/// Allowed absolute per-chip target (Canaan Low base .. domain3 of 520+60=580).
pub const MANUAL_MIN_MHZ: u32 = 174;
pub const MANUAL_MAX_MHZ: u32 = 520;

/// One STATUS sample for a single chip, used by the 1-minute window.
#[derive(Clone, Copy, Debug)]
pub struct ChipSample {
    pub at: Instant,
    pub fail_rate_pct: f32,
    pub nonce_data: u32,
    pub nonce_timeout: u32,
    pub ghsspd: f32,
}

/// Rolling 60 s window of fail-rate samples.
#[derive(Clone, Debug, Default)]
pub struct HwWindow {
    samples: VecDeque<ChipSample>,
    sparks: VecDeque<ChipSample>,
    /// Integral of fail_rate_pct × dt_seconds since process start.
    cum_rate_points: f64,
    last: Option<ChipSample>,
}

pub const HW_WINDOW: Duration = Duration::from_secs(60);
/// 5-minute spark history for the station graphs (STATUS is ~15 s).
pub const SPARK_WINDOW: Duration = Duration::from_secs(300);

impl HwWindow {
    pub fn push(&mut self, sample: ChipSample) {
        if let Some(prev) = self.last {
            let dt = sample.at.saturating_duration_since(prev.at).as_secs_f64();
            if dt > 0.0 && dt < 10.0 {
                // Trapezoid of fail rate over the interval, in %-seconds.
                let avg = (prev.fail_rate_pct as f64 + sample.fail_rate_pct as f64) / 2.0;
                self.cum_rate_points += avg * dt;
            }
        }
        self.samples.push_back(sample);
        self.sparks.push_back(sample);
        self.last = Some(sample);
        self.trim(sample.at);
    }

    fn trim(&mut self, now: Instant) {
        while self
            .samples
            .front()
            .is_some_and(|s| now.saturating_duration_since(s.at) > HW_WINDOW)
        {
            self.samples.pop_front();
        }
        while self
            .sparks
            .front()
            .is_some_and(|s| now.saturating_duration_since(s.at) > SPARK_WINDOW)
        {
            self.sparks.pop_front();
        }
    }

    /// Lifetime integral of fail rate, in %-seconds (rounded).
    pub fn hw_count(&self) -> u64 {
        self.cum_rate_points.round().max(0.0) as u64
    }

    /// Mean SmartSpeed fail rate over the last 60 s.
    pub fn hw_1m_rate_pct(&self) -> f32 {
        if self.samples.is_empty() {
            return self.last.map(|s| s.fail_rate_pct).unwrap_or(0.0);
        }
        let sum: f32 = self.samples.iter().map(|s| s.fail_rate_pct).sum();
        sum / self.samples.len() as f32
    }

    /// %-second integral over the last 60 s (rounded).
    pub fn hw_1m_count(&self) -> u64 {
        if self.samples.len() < 2 {
            return 0;
        }
        let mut acc = 0.0f64;
        let mut prev = self.samples[0];
        for s in self.samples.iter().skip(1) {
            let dt = s.at.saturating_duration_since(prev.at).as_secs_f64();
            if dt > 0.0 && dt < 10.0 {
                let avg = (prev.fail_rate_pct as f64 + s.fail_rate_pct as f64) / 2.0;
                acc += avg * dt;
            }
            prev = *s;
        }
        acc.round().max(0.0) as u64
    }

    /// Effective GH/s samples over the last 5 minutes (oldest first).
    pub fn hash_spark(&self) -> Vec<f32> {
        self.sparks.iter().map(|s| s.ghsspd).collect()
    }

    /// SmartSpeed fail-rate samples over the last 5 minutes (oldest first).
    pub fn fail_spark(&self) -> Vec<f32> {
        self.sparks.iter().map(|s| s.fail_rate_pct).collect()
    }
}

/// Theoretical GH/s from the official A3197S nameplate:
/// `sum(pll_cnt[k] * pll_freq[k] * 8) / 1000`.
pub fn theo_ghs(pll_cnt: [u8; 4], pll_freq: [u16; 4]) -> f32 {
    let mut acc = 0u32;
    for k in 0..4 {
        acc += pll_cnt[k] as u32 * pll_freq[k] as u32 * 8;
    }
    acc as f32 / 1000.0
}

pub fn nonce_ratio_pct(nonce_data: u32, nonce_timeout: u32) -> Option<f32> {
    let den = nonce_data.saturating_add(nonce_timeout);
    (den > 0).then_some((nonce_data as f32 / den as f32) * 100.0)
}

pub fn temp_headroom_c(temp_c: f32) -> f32 {
    (TEMP_LIMIT_C as f32) - temp_c
}

/// Saved vs live-applied per-chip clocks (absolute MHz).
#[derive(Clone, Debug)]
pub struct ChipTargetState {
    pub base_mhz: u32,
    pub saved_mhz: [u32; 12],
    pub applied_mhz: [u32; 12],
}

impl ChipTargetState {
    pub fn from_base_and_offsets(base_mhz: u32, offsets: [i16; 12]) -> Self {
        let mhz = abs_from_offsets(base_mhz, offsets);
        Self {
            base_mhz,
            saved_mhz: mhz,
            applied_mhz: mhz,
        }
    }

    pub fn set_base(&mut self, base_mhz: u32) {
        // Offsets stay the same; absolute clocks move with the board base.
        let saved_off = offsets_from_abs(self.base_mhz, self.saved_mhz);
        let applied_off = offsets_from_abs(self.base_mhz, self.applied_mhz);
        self.base_mhz = base_mhz;
        self.saved_mhz = abs_from_offsets(base_mhz, saved_off);
        self.applied_mhz = abs_from_offsets(base_mhz, applied_off);
    }

    pub fn dirty(&self) -> bool {
        self.saved_mhz != self.applied_mhz
    }

    pub fn dirty_flags(&self) -> [bool; 12] {
        let mut out = [false; 12];
        for i in 0..12 {
            out[i] = self.saved_mhz[i] != self.applied_mhz[i];
        }
        out
    }

    pub fn apply_targets(&mut self, targets: [u32; 12]) {
        self.applied_mhz = targets;
    }

    pub fn save(&mut self) {
        self.saved_mhz = self.applied_mhz;
    }

    pub fn revert(&mut self) -> [u32; 12] {
        self.applied_mhz = self.saved_mhz;
        self.applied_mhz
    }

    pub fn applied_offsets(&self) -> [i16; 12] {
        offsets_from_abs(self.base_mhz, self.applied_mhz)
    }

    pub fn saved_offsets(&self) -> [i16; 12] {
        offsets_from_abs(self.base_mhz, self.saved_mhz)
    }
}

pub fn abs_from_offsets(base_mhz: u32, offsets: [i16; 12]) -> [u32; 12] {
    let mut out = [0u32; 12];
    for i in 0..12 {
        out[i] = (base_mhz as i32 + offsets[i] as i32).max(0) as u32;
    }
    out
}

pub fn offsets_from_abs(base_mhz: u32, abs: [u32; 12]) -> [i16; 12] {
    let mut out = [0i16; 12];
    for i in 0..12 {
        out[i] = (abs[i] as i32 - base_mhz as i32).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    }
    out
}

/// Request body for `PATCH /boards/{name}/chip-targets`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct ChipTargetsRequest {
    /// Absolute target frequency per chip, MHz. Length must be 12.
    pub targets_mhz: Vec<u32>,
}

/// One chip row in `GET /boards/{name}/chip-targets`.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ChipTargetRow {
    pub index: u8,
    pub addr: String,
    pub series_stage: u8,
    pub volt_mv: f32,
    pub temp_c: f32,
    pub temp_headroom_c: f32,
    pub pll_cnt: [u8; 4],
    pub pll_freq: [u16; 4],
    pub theo_ghs: f32,
    pub eff_ghs: f32,
    pub eff_pct: Option<f32>,
    pub nonce_data: u32,
    pub nonce_timeout: u32,
    pub nonce_heartbeat: u32,
    pub nonce_ratio_pct: Option<f32>,
    pub hw_rate_pct: f32,
    /// Time-integral of fail rate (see module docs). Not a raw ss_fail register.
    pub hw_count: u64,
    pub hw_1m_rate_pct: f32,
    pub hw_1m_count: u64,
    pub active_mhz: u32,
    pub target_mhz: u32,
    pub saved_mhz: u32,
    pub applied_mhz: u32,
    pub dirty: bool,
    /// Effective GH/s over the last ~5 minutes (oldest first). Empty until two samples exist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hash_spark: Vec<f32>,
    /// SmartSpeed fail rate (%) over the last ~5 minutes (oldest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fail_spark: Vec<f32>,
}

/// Response body for `GET /boards/{name}/chip-targets`.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ChipTargetsResponse {
    pub temp_limit_c: f64,
    pub base_mhz: u32,
    pub pll_freq_commanded: [u32; 4],
    pub voltage_mv_commanded: u32,
    pub dirty: bool,
    /// INA226 board input power, W (same meter FIT_POUT uses).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_w: Option<f64>,
    /// J/TH from board power / effective TH/s, when both are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efficiency_jth: Option<f64>,
    pub temp_avg_c: f32,
    pub temp_max_c: f32,
    pub hw_rate_pct: f32,
    pub hw_count: u64,
    pub nonces: u32,
    pub chips: Vec<ChipTargetRow>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theo_matches_official_nameplate() {
        // 152 cores on one 396 MHz domain: 152 * 396 * 8 / 1000 = 481.536 GH/s
        assert!((theo_ghs([152, 0, 0, 0], [396, 0, 0, 0]) - 481.536).abs() < 0.001);
        // 38 cores on each of 322/342/362/382: 38 * 1408 * 8 / 1000 = 428.032
        assert!((theo_ghs([38, 38, 38, 38], [322, 342, 362, 382]) - 428.032).abs() < 0.001);
    }

    #[test]
    fn window_integrates_rate_and_trims() {
        let mut w = HwWindow::default();
        let t0 = Instant::now();
        w.push(ChipSample {
            at: t0,
            fail_rate_pct: 2.0,
            nonce_data: 100,
            nonce_timeout: 2,
            ghsspd: 400.0,
        });
        w.push(ChipSample {
            at: t0 + Duration::from_secs(2),
            fail_rate_pct: 2.0,
            nonce_data: 110,
            nonce_timeout: 2,
            ghsspd: 400.0,
        });
        assert_eq!(w.hw_count(), 4); // 2 % × 2 s
        assert!((w.hw_1m_rate_pct() - 2.0).abs() < 0.01);
        assert_eq!(w.hw_1m_count(), 4);

        w.push(ChipSample {
            at: t0 + Duration::from_secs(70),
            fail_rate_pct: 10.0,
            nonce_data: 200,
            nonce_timeout: 4,
            ghsspd: 100.0,
        });
        // First two samples are older than 60 s relative to the latest.
        assert_eq!(w.samples.len(), 1);
        assert!((w.hw_1m_rate_pct() - 10.0).abs() < 0.01);
        assert_eq!(w.hw_1m_count(), 0);
        // Spark history is a separate 5-minute window, so all three points stay.
        assert_eq!(w.hash_spark(), vec![400.0, 400.0, 100.0]);
        assert_eq!(w.fail_spark(), vec![2.0, 2.0, 10.0]);
    }

    #[test]
    fn spark_window_trims_after_five_minutes() {
        let mut w = HwWindow::default();
        let t0 = Instant::now();
        w.push(ChipSample {
            at: t0,
            fail_rate_pct: 1.0,
            nonce_data: 10,
            nonce_timeout: 0,
            ghsspd: 200.0,
        });
        w.push(ChipSample {
            at: t0 + Duration::from_secs(15),
            fail_rate_pct: 2.0,
            nonce_data: 20,
            nonce_timeout: 0,
            ghsspd: 210.0,
        });
        w.push(ChipSample {
            at: t0 + Duration::from_secs(301),
            fail_rate_pct: 3.0,
            nonce_data: 30,
            nonce_timeout: 0,
            ghsspd: 220.0,
        });
        assert_eq!(w.hash_spark(), vec![210.0, 220.0]);
        assert_eq!(w.fail_spark(), vec![2.0, 3.0]);
        // 60 s HW window still only keeps the latest sample.
        assert_eq!(w.samples.len(), 1);
    }

    #[test]
    fn apply_save_revert_and_dirty() {
        let mut st = ChipTargetState::from_base_and_offsets(322, [0; 12]);
        assert!(!st.dirty());
        let mut t = [322u32; 12];
        t[4] = 347;
        st.apply_targets(t);
        assert!(st.dirty());
        assert!(st.dirty_flags()[4]);
        assert_eq!(st.applied_offsets()[4], 25);
        st.save();
        assert!(!st.dirty());
        t[4] = 322;
        st.apply_targets(t);
        assert!(st.dirty());
        let reverted = st.revert();
        assert_eq!(reverted[4], 347);
        assert!(!st.dirty());
    }

    #[test]
    fn base_change_keeps_offsets() {
        let mut st = ChipTargetState::from_base_and_offsets(322, [0; 12]);
        let mut t = [322u32; 12];
        t[1] = 347;
        st.apply_targets(t);
        st.save();
        st.set_base(302);
        assert_eq!(st.saved_mhz[1], 327);
        assert_eq!(st.applied_offsets()[1], 25);
    }

    #[test]
    fn nonce_ratio_and_headroom() {
        assert!((nonce_ratio_pct(98, 2).unwrap() - 98.0).abs() < 0.01);
        assert!(nonce_ratio_pct(0, 0).is_none());
        assert!((temp_headroom_c(65.0) - 25.0).abs() < 0.01);
    }
}
