//! Avalon Nano3s board driver.
//!
//! Bridges the mujina-miner scheduler/stratum stack to `rtos_core.elf`
//! (the RTOS/big-core side that owns UART3 to the A3197S chain) over the
//! IPCM protocol, via a C shim (`rtos_core/tools/nano3s_ipc_shim.c`,
//! linked in by `build.rs` when the `nano3s` feature is enabled).
//!
//! Modeled as a SINGLE [`HashThread`] for the whole 12-chip chain, not
//! twelve -- there is one UART and one IPC channel, and `rtos_core.elf`
//! does its own per-chip addressing internally (`toast_chip_select`).
//!
//! # Known limitation: extranonce2 width
//!
//! The pool advertises `extranonce2_size=8`; the A3197S chip has exactly
//! one 32-bit `nonce2` slot (`struct ipc_job.nonce2_start`, a `uint32_t`).
//! The lower 32 bits of the scheduler's 8-byte extranonce2 go into the
//! chip's nonce2 register; the fixed upper 32 bits (`en2_high`) are
//! spliced into the coinbase right after it, so the coinbase length and
//! merkle root match what the pool expects.
//!
//! # Byte-order notes
//!
//! - `prev_blockhash` goes into the header buffer via
//!   `BlockHash::to_byte_array()` unchanged -- no word-reversal, no
//!   byte-swap.
//! - Merkle branches (`MerkleRootTemplate::merkle_branches`) are used
//!   raw, no reversal, matching
//!   `MerkleRootTemplate::compute_merkle_root()`'s climb algorithm.
//! - The 4-byte nonce2 is written into the coinbase in little-endian byte
//!   order (`nonce2.to_le_bytes()`), matching `miner_gen_nonce2_work()`'s
//!   raw `memcpy` of nonce2's native in-memory bytes.
//! - version/ntime/nbits are stored as plain native (little-endian on
//!   this riscv64 target) `u32` words, no swap.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bitcoin::hashes::Hash;
use bitcoin::hashes::sha256d;
use tokio::sync::{mpsc, watch};

use super::nano3s_auto_tune::{self as auto_tune, AutoTune, AutoTuneCmd, TuneChoice};
use super::nano3s_chip_tuner::{ChipGoal, ChipMetrics, ChipPhase, ChipTuner, ChipTunerConfig};
use super::nano3s_auto_tune::ChipTuneStatus;
use super::nano3s_canaan::{self as canaan, RailStepper};
use super::nano3s_psu as psu;
use super::nano3s_tuner_core::{SearchMemory, TuneProfile, TuneSetpoint, TuneTarget};
use super::{BackplaneConnector, BoardInfo, VirtualBoardDescriptor};
use crate::api_client::types::{
    BoardTelemetry, Fan, PowerMeasurement, TemperatureSensor, ThreadTelemetry,
};
use crate::asic::hash_thread::{
    HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus, Share,
};
use crate::job_source::{Extranonce, GeneralPurposeBits, MerkleRootKind, MerkleRootTemplate};
use crate::types::{Difficulty, HashRate, Temperature};

// ---------------------------------------------------------------------------
// FFI: rtos_core/tools/nano3s_ipc_shim.{h,c}
// ---------------------------------------------------------------------------

/// Mirrors `nano3s_nonce_t` (nano3s_ipc_shim.h) field-for-field.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Nano3sNonce {
    job_id: u32,
    nonce2: u32,
    nonce: u32,
    asic_id: u16,
    miner_id: u8,
    ntime: u8,
    mid_id: u8,
}

const NANO3S_STATUS_MAX_CHIPS: usize = 12;

/// Mirrors `nano3s_chip_status_t` (nano3s_ipc_shim.h) field-for-field.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Nano3sChipStatus {
    temp_c: f32,
    volt_mv: f32,
    pll_cnt: [u8; 4],
    pll_freq: [u16; 4],
    nonce_timeout: u32,
    nonce_heartbeat: u32,
    nonce_data: u32,
    ghsspd: f32,
    spd_dh: f32,
}

/// Mirrors `nano3s_status_t` (nano3s_ipc_shim.h) field-for-field. Carries a
/// per-chip breakdown plus measured hashrate/fail-rate and chain-wide
/// error counters.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Nano3sStatus {
    asics_total: u32,
    ghsmm: u32,
    ghsspd: u32,
    spd_dh: f32,
    temp_avg: f32,
    temp_max: f32,
    pll_freq: [u32; 4],
    err_crc: u32,
    voltage_mv: u32,
    paused: u8,
    nonce_read_err: u32,
    nonce_bad_len: u32,
    nonce_overflow: u32,
    regread_err: u32,
    chip_count: u8,
    chips: [Nano3sChipStatus; NANO3S_STATUS_MAX_CHIPS],
}

/// Per-chip detail for the dashboard's Info page -- JSON-friendly
/// reshaping of `Nano3sChipStatus` (wire types stay as-is, no unit
/// conversion here; the page does that).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct Nano3sChipDetail {
    pub chip: u8,
    pub temp_c: f32,
    pub volt_mv: f32,
    pub pll_cnt: [u8; 4],
    pub pll_freq: [u16; 4],
    pub nonce_timeout: u32,
    pub nonce_heartbeat: u32,
    pub nonce_data: u32,
    pub ghsspd: f32,
    pub spd_dh: f32,
    #[serde(default)]
    pub theo_ghs: f32,
    #[serde(default)]
    pub hw_count: u64,
    #[serde(default)]
    pub hw_1m_rate_pct: f32,
    #[serde(default)]
    pub hw_1m_count: u64,
    #[serde(default)]
    pub saved_mhz: u32,
    #[serde(default)]
    pub applied_mhz: u32,
    #[serde(default)]
    pub dirty: bool,
}

/// Full chain + per-chip detail snapshot -- everything the dashboard's
/// Info page shows, sourced from the `IPC_MSG_STATUS` wire struct plus
/// the INA226 power read and pool accept/reject counters. Built once per
/// status poll (~200ms) in `run_worker()`, stored in `NANO3S_DETAIL`,
/// read by `dashboard.rs`'s `/nano3s-detail` route. Kept separate from
/// the generic multi-board `BoardTelemetry` (api_client/types.rs), which
/// has no per-chip fields.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct Nano3sDetail {
    pub ipc_connected: bool,
    pub paused: bool,
    pub asics_total: u32,
    /// Theoretical nameplate hashrate (PLL config * core count), GH/s.
    pub ghsmm: u32,
    /// Measured hashrate (SmartSpeed pass-count based), GH/s.
    pub ghsspd: u32,
    /// Internal SmartSpeed fail rate, percent.
    pub spd_dh: f32,
    pub temp_avg: f32,
    pub temp_max: f32,
    /// Last commanded (not read back) PLL frequency per domain, MHz.
    pub pll_freq_commanded: [u32; 4],
    /// Last commanded (not read back) core voltage, mV.
    pub voltage_mv_commanded: u32,
    /// Last commanded per-chip clock offsets, MHz (all zero = uniform).
    pub chip_offset_mhz: [i16; CHIP_COUNT],
    pub err_crc: u32,
    pub nonce_read_err: u32,
    pub nonce_bad_len: u32,
    pub nonce_overflow: u32,
    /// Chain-wide only; no per-chip breakdown exists.
    pub regread_err: u32,
    pub chips: Vec<Nano3sChipDetail>,
    /// USB-C PD input rail (INA226), not the ASIC core rail. ~27V typical.
    pub ina_bus_v: f64,
    pub ina_current_a: f64,
    pub ina_power_w: f64,
    pub shares_found: u32,
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub difficulty: f64,
    pub job_id: Option<u32>,
    /// Highest difficulty achieved by any nonce this process has seen
    /// (session-scoped, resets on restart), regardless of whether it
    /// cleared the pool's share target. See [`BEST_SHARE_DIFF`].
    pub best_share_diff: f64,
    /// Dead-chip watch and automatic recovery (see `nano3s_dead_chip`).
    pub dead_chip: crate::board::nano3s_dead_chip::DeadChipStatus,
    /// Whole-chain stall watch and recovery (see `nano3s_chain_stall`).
    pub chain_stall: crate::board::nano3s_chain_stall::ChainStallStatus,
}

static NANO3S_DETAIL: std::sync::Mutex<Option<Nano3sDetail>> = std::sync::Mutex::new(None);

/// Running max of every nonce's achieved difficulty, updated in
/// `verify_and_build_share()`. Same overflow guard as the hashrate
/// estimator (`NANO3S_MAX_SANE_DIFFICULTY`) -- a corrupted/garbled nonce
/// can otherwise report a spurious near-infinite difficulty that would
/// dominate this forever.
static BEST_SHARE_DIFF: std::sync::Mutex<f64> = std::sync::Mutex::new(0.0);

/// Latest full detail snapshot, or `None` if no STATUS has arrived yet
/// (e.g. IPC not connected). Called from `dashboard.rs`'s `/nano3s-detail`
/// route.
pub(crate) fn get_dead_chip_status() -> Option<crate::board::nano3s_dead_chip::DeadChipStatus> {
    DEAD_CHIP_STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Clears the dead-chip "gave up" flag and re-arms automatic recovery.
pub(crate) fn write_dead_chip_reset() -> std::io::Result<()> {
    queue_control("dead_chip_reset")
}

static DEAD_CHIP_STATUS: std::sync::Mutex<Option<crate::board::nano3s_dead_chip::DeadChipStatus>> =
    std::sync::Mutex::new(None);

static CHAIN_STALL_STATUS: std::sync::Mutex<Option<crate::board::nano3s_chain_stall::ChainStallStatus>> =
    std::sync::Mutex::new(None);

/// Whole-chain stall watch state for `GET /api/v0/boards/{name}/chain-stall`.
pub(crate) fn get_chain_stall_status() -> Option<crate::board::nano3s_chain_stall::ChainStallStatus> {
    CHAIN_STALL_STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn load_chain_stall_state() -> crate::board::nano3s_chain_stall::Persisted {
    std::fs::read_to_string(crate::board::nano3s_chain_stall::STATE_PATH)
        .map(|t| crate::board::nano3s_chain_stall::Persisted::from_text(&t))
        .unwrap_or_default()
}

fn save_chain_stall_state(p: &crate::board::nano3s_chain_stall::Persisted) {
    let path = crate::board::nano3s_chain_stall::STATE_PATH;
    let tmp = format!("{path}.tmp");
    if let Err(e) = std::fs::write(&tmp, p.to_text()).and_then(|_| std::fs::rename(&tmp, path)) {
        eprintln!("[nano3s] chain-stall: could not save {path}: {e}");
    }
}

fn load_dead_chip_state() -> crate::board::nano3s_dead_chip::Persisted {
    std::fs::read_to_string(crate::board::nano3s_dead_chip::STATE_PATH)
        .map(|t| crate::board::nano3s_dead_chip::Persisted::from_text(&t))
        .unwrap_or_default()
}

fn save_dead_chip_state(p: &crate::board::nano3s_dead_chip::Persisted) {
    let path = crate::board::nano3s_dead_chip::STATE_PATH;
    let tmp = format!("{path}.tmp");
    if let Err(e) = std::fs::write(&tmp, p.to_text()).and_then(|_| std::fs::rename(&tmp, path)) {
        eprintln!("[nano3s] dead-chip: could not save {path}: {e}");
    }
}

pub(crate) fn get_detail_snapshot() -> Option<Nano3sDetail> {
    NANO3S_DETAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

unsafe extern "C" {
    fn nano3s_ipc_open() -> i32;
    #[allow(clippy::too_many_arguments)]
    fn nano3s_ipc_send_job(
        job_id: u32,
        nonce2_start: u32,
        nonce2_offset: i32,
        nonce2_size: i32,
        coinbase: *const u8,
        coinbase_len: u32,
        merkle_offset: i32,
        merkles: *const u8,
        nmerkles: i32,
        header: *const u8,
        target: *const u8,
        work_restart: u8,
        vmask: *const u32,
    ) -> i32;
    fn nano3s_ipc_poll_nonce(out: *mut Nano3sNonce) -> i32;
    fn nano3s_ipc_get_status(out: *mut Nano3sStatus) -> i32;
    fn nano3s_ipc_has_received_status() -> i32;
    fn nano3s_ipc_status_age_ms() -> u64;
    fn nano3s_ipc_pause() -> i32;
    fn nano3s_ipc_resume() -> i32;
    fn nano3s_ipc_set_mode(pll_freq: *const u32, work_mode: u8) -> i32;
    /// Triggers rtos_core's IPC_MSG_SET_VOLTAGE round trip at runtime with
    /// an externally-supplied target. Used by the dashboard/API tuning
    /// endpoint (`write_tuning_command()` below) to change core voltage
    /// live, no reboot required.
    fn nano3s_ipc_set_voltage_raw(target_mv: i32) -> i32;
    /// Per-chip clock offsets (MHz) on top of the SET_MODE base. See
    /// [`CHIP_OFFSET_RANGE_MHZ`] and `nano3s_ipc_shim.h`.
    fn nano3s_ipc_set_chip_pll_offset(offset_mhz: *const i16) -> i32;
    fn nano3s_ipc_close();
}

/// Chips on the Nano 3S chain (and slots in the per-chip offset message).
pub(crate) const CHIP_COUNT: usize = 12;
/// Allowed per-chip clock offset, MHz (rtos_core also clamps the result
/// at 100 MHz).
pub(crate) const CHIP_OFFSET_RANGE_MHZ: std::ops::RangeInclusive<i16> = -150..=50;

/// Parses `a,b,...` (exactly [`CHIP_COUNT`] in-range offsets).
fn parse_chip_offsets(s: &str) -> Option<[i16; CHIP_COUNT]> {
    let v: Vec<i16> = s.split(',').map(|f| f.trim().parse().ok()).collect::<Option<_>>()?;
    let arr: [i16; CHIP_COUNT] = v.try_into().ok()?;
    arr.iter().all(|o| CHIP_OFFSET_RANGE_MHZ.contains(o)).then_some(arr)
}

fn join_chip_offsets(o: &[i16; CHIP_COUNT]) -> String {
    o.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")
}

/// PLL ramp target sent once at board startup via IPC_MSG_SET_MODE.
/// `[0]` is the ramp target rtos_core ramps toward; the rest step by
/// `[1]-[0]` per domain (see main.c's stage6_worker()).
///
/// Values are the factory calibration for work_mode=0 (LOW), from
/// `/data/factory/hashrate_cali.ini` (`[mode0] cali_param0 =
/// 62-80-3392-210-20`), parsed per `cali_param_t`:
/// `max_pout(W)-temp(C)-volt(mV)-pll_start(MHz)-pll_interval(MHz)`.
/// `pll_start`=210MHz, `pll_interval`=20MHz -> ramp target
/// [210,230,250,270], kept under a 280MHz safety ceiling.
/// Canaan's Low row (`board_cali_nano3s.h`: pll_start 174, interval 20)
/// replaced the 210/230/250/270 guess.
const NANO3S_PLL_FREQ_TARGET: [u32; 4] = canaan::ROW_LOW.domains_const();
/// Placeholder pre-STATUS hashrate estimate, used only until real STATUS
/// telemetry (cal_ghsmm() in rtos_core/src/toast.c) arrives.
const NANO3S_EXPECTED_HASHRATE_GHS: f64 = 100.0;

/// Ceiling on a single nonce's recorded difficulty for the fleet-level
/// hashrate estimator. `verify_and_build_share()` records every reported
/// nonce's achieved difficulty; `Difficulty::from_hash()` returns
/// `Difficulty::MAX` if the computed hash is exactly zero (e.g. from a
/// corrupted/garbled nonce), which would otherwise dominate the
/// estimator's sliding window. Values above this ceiling are clamped
/// before being fed into the estimator.
const NANO3S_MAX_SANE_DIFFICULTY: u64 = 100_000_000_000;

/// Power-target voltage loop: given a target power in watts
/// (set from the dashboard/API and persisted in tuning.conf; unset = off), steps core
/// voltage up when measured power is below target and down when above,
/// based on `ina_power_w` feedback (see `read_power_estimate()`), via the
/// same live-tuning IPC path the dashboard/API use.
///
/// Step size matches the DC/DC controller's voltage quantization
/// (`mV = 3600 +/- magnitude*26`), so every step lands on a value the
/// hardware can represent exactly.
const POWER_TARGET_STEP_MV: i32 = 26;
/// Dead-band around the target -- avoids stepping on every check for
/// sample-to-sample noise in `ina_power_w`.
const POWER_TARGET_DEADBAND_W: f64 = 5.0;
/// Allowed voltage range for MED's frequency table (338-398MHz). Steps
/// never go outside this range regardless of how far off-target power
/// reads.
const POWER_TARGET_MIN_MV: i32 = 3496;
const POWER_TARGET_MAX_MV: i32 = 3860;
/// Voltage value to avoid landing on exactly (causes core-domain
/// migration collapse). A step that would land here takes one further
/// step in the same direction instead.
const POWER_TARGET_AVOID_MV: i32 = 3600;
/// Hard safety trip, independent of the configured target: step down
/// immediately, ignoring hysteresis/interval, if power ever reads above
/// this. Raised from the original 120W (itself under a documented 133W
/// device ceiling) to 137W on 2026-09-16 at explicit user request, after
/// confirming this device's connected PSU (28V EPR, verified via
/// pd_ceiling_w_for_voltage -- see that function's doc comment) can
/// actually supply up to 140W, and after flagging that this overrides
/// the previously-established 133W limit.
const POWER_TARGET_SAFETY_W: f64 = 137.0;
/// How often this loop is allowed to change voltage -- gated past the
/// SmartSpeed accumulation window (~131.1s, see toast.c's
/// read_asic_spdlog()) so each step gets a chance to settle before being
/// judged. The condition is still evaluated on every ~15s STATUS refresh,
/// just not acted on that often.
///
/// Superseded for the power-target loop by Canaan's FIT_POUT cadence
/// (`nano3s_canaan::FIT_INTERVAL`, 5 s, band -2/+1 W, rail 3210..3990);
/// kept for the PSU-ceiling docs below.
#[allow(dead_code)]
const POWER_TARGET_CHECK_INTERVAL: Duration = Duration::from_secs(150);

/// How often the PSU-ceiling frequency floor-extension is allowed to
/// step (either direction) -- unlike voltage, frequency changes power
/// draw near-instantly, so with no gate at all the measurement one tick
/// later just reflects the step just taken, and the loop chases its own
/// tail: live-verified 2026-09-16 a full down-to-floor-then-back-up
/// sawtooth completing in well under 30s with no gate. Shorter than
/// POWER_TARGET_CHECK_INTERVAL since frequency (unlike voltage's
/// SmartSpeed accumulation window) has no comparable settling
/// requirement of its own -- this exists purely to break the
/// self-referential loop above.
const PSU_FREQ_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Temperature-target PLL frequency auto-throttle: given a target chip
/// temperature (`temp_target_c` local var below, unset = feature off),
/// steps PLL frequency down when the hottest chip (`temp_max`) reads
/// above target and back up when comfortably under, recovering only up
/// to the last dashboard-commanded frequency. Mirrors the vendor's own
/// stock dashboard's "PLL Temperature-Target Control" (P-controller on
/// TMax, dead-band, per-tick step, emergency step near the thermal
/// ceiling -- see NANO3S_DOCS.md SS19/20). Runs on every ~15s STATUS
/// refresh, same cadence the emergency case needs to react promptly.
///
/// Distinct from the Fan Control card's `target_temp_c`
/// (`PATCH /boards/{name}/fan`): that adjusts fan duty via the C
/// harness's PID and never touches PLL frequency. This loop is the
/// reverse -- it never touches the fan, only clock speed -- for when fan
/// alone can't hold the chain at target.
const TEMP_TARGET_DEADBAND_C: f64 = 2.0;
const TEMP_TARGET_STEP_MHZ: i32 = 10;
/// Immediate step (bypassing the dead-band) once `temp_max` reaches this,
/// regardless of the configured target -- matches the vendor's own
/// emergency threshold.
const TEMP_TARGET_EMERGENCY_C: f64 = 92.0;
const TEMP_TARGET_EMERGENCY_STEP_MHZ: i32 = 30;
/// Never throttle below this -- keeps the chain hashing something even
/// under sustained thermal pressure rather than stepping to a stall.
/// Matches the frequency floor `patch_board_tuning` already validates.
const TEMP_TARGET_MIN_MHZ: u32 = 100;

/// Minimum dwell time between consecutive thermal auto-throttle frequency steps.
/// Thermal mass of the heatsink and heatpipes has a ~10-15s response latency.
/// Stepping on every telemetry update (~1.2s) without pacing causes high slew-rate
/// frequency cascades (e.g. 13 consecutive steps in 20s) that desynchronize the
/// Canaan A3197S analog PLL clock trees and freeze the daisy chain.
const TEMP_TARGET_CHECK_INTERVAL: Duration = Duration::from_secs(15);

/// Hashrate-mode autotune: given a target TH/s (`autotune_hashrate_target_ths`
/// local var below, unset = feature off), searches for the lowest-power
/// frequency/voltage combination that reliably sustains it, taking over
/// both frequency and voltage (power-target/temp-target go idle while
/// this runs -- see the `autotune_hashrate:` match arm).
///
/// The search is a single scalar "level" in `[0.0, 1.0]`
/// (0.0=LOW/0.5=MED/1.0=HIGH), linearly interpolated between the three
/// real calibrated anchor points from `hashrate_cali.ini` (see
/// `AUTOTUNE_ANCHORS`) rather than independently searching frequency
/// and voltage -- every point the search can land on is a blend of
/// already-validated operating points, never a wild, untested
/// combination. `level_to_freq_voltage_limit()` does the interpolation,
/// including skipping `POWER_TARGET_AVOID_MV` (straight-line
/// interpolation between MED's 3496mV and HIGH's 3704mV would otherwise
/// cross exactly through it) and quantizing to the real 26mV step grid.
///
/// Step size/cadence trade gradualness for speed -- the settling
/// rationale from POWER_TARGET_CHECK_INTERVAL/PSU_FREQ_CHECK_INTERVAL
/// (a tick judged against the effect of the step just taken chases its
/// own tail) still applies, but hashrate is a direct nonce count rather
/// than the SmartSpeed-accumulated stat those two are gated around, so
/// there's more room to move: step size raised from an initial 0.05 to
/// 0.15 and the interval trimmed from 150s to 90s at explicit user
/// request ("make it climb faster") once the original conservative
/// values were live-verified to converge safely with no oscillation.
/// Lowered from an initial 0.15 at explicit user request ("why is pll
/// going up too fast") -- live-verified 2026-09-17 that 0.15 could
/// overshoot the 137W ceiling by a real amount (140W measured briefly)
/// between a step and the safety check catching it, since power/temp
/// lag a frequency/voltage change by more than one tick (SmartSpeed
/// accumulation, thermal mass). A smaller step directly bounds how
/// large that per-step overshoot can be, independent of the check
/// interval. Still faster than the original 0.05 this session started
/// with.
const AUTOTUNE_LEVEL_STEP: f64 = 0.08;
/// How far past HIGH (level=1.0) the search is allowed to extrapolate,
/// at explicit user request ("go above HIGH as long as power stays
/// under 137W") -- a generous backstop against unbounded growth, not
/// the real limiting factor: `level_to_freq_voltage_limit`'s own
/// per-field clamps (500MHz/domain, 3800mV) saturate the useful range
/// well before this at roughly level~=1.12-1.15, and the power/temp
/// hard safety checks apply at every level regardless of range.
const AUTOTUNE_LEVEL_MAX: f64 = 2.0;
const AUTOTUNE_CHECK_INTERVAL: Duration = Duration::from_secs(90);
/// Minimum gap between forced-down safety steps -- live-verified
/// 2026-09-16 that with no gate at all, a genuine 91.2C reading (a real
/// trip, correctly overriding the search direction) got judged on every
/// loop iteration while `nano3s_ipc_get_status()` kept returning that
/// exact same cached value faster than the sensor itself refreshes,
/// cascading ~48 consecutive steps straight to the floor instead of the
/// one or two steps actually needed to clear it. Not a safety problem
/// (dropping to LOW is always the safe direction), but it threw away
/// all search progress on a single stale-read burst.
///
/// Raised from an initial 5s at explicit user request ("power dropped
/// too fast to 92W") after a genuine (non-stale) over-limit condition
/// still produced six back-to-back steps in ~30s -- each individually
/// justified, but each fired before the previous step's real cooling
/// effect had time to show up in a fresh reading. Still short enough
/// to react to a real emergency far faster than the normal
/// AUTOTUNE_CHECK_INTERVAL search cadence, and less load-bearing now
/// that AUTOTUNE_TEMP_CEILING_C is a rare last-resort rather than
/// routine control (see that constant's doc comment).
const AUTOTUNE_FORCED_STEP_COOLDOWN: Duration = Duration::from_secs(15);
/// Below-target dead-band -- steps up promptly, since under-target is
/// the "not doing the job" direction.
const AUTOTUNE_HASHRATE_DEADBAND_THS: f64 = 0.15;
/// Above-target dead-band before a down-step is even considered --
/// deliberately wider than the up dead-band. Hashrate is noisy
/// (pool-difficulty/share-timing driven, not a smooth signal like power
/// or temperature), so a symmetric band here would walk the level up
/// and down forever chasing noise.
const AUTOTUNE_HASHRATE_DEADBAND_ABOVE_THS: f64 = 0.30;
/// Consecutive over-target ticks required before actually stepping
/// down, on top of the wider dead-band above -- the second half of the
/// same anti-oscillation guard.
const AUTOTUNE_HASHRATE_DOWN_CONFIRM_TICKS: u32 = 3;
/// Autotune's own hard temp ceiling -- deliberately decoupled from
/// AUTOTUNE_ANCHORS' 90C HIGH-mode limit (used elsewhere for
/// interpolation) at explicit user request ("use fans to control
/// temps then voltage for power"). Routine temperature regulation is
/// now the fan PID's job (mujina_test_harness.c, targeting 90C with
/// its own 100C emergency) -- live-verified 2026-09-17 that autotune's
/// level backing off at the same 90C the fan already handles caused a
/// jarring, fast power/hashrate drop (six consecutive forced-down
/// steps in ~30s) on top of what the fan was already doing. This stays
/// as a genuine last-resort backstop for if the fan can't keep pace at
/// all, not a routine control input -- kept a real margin under the
/// fan's own 100C emergency so it's never the first thing to trip.
const AUTOTUNE_TEMP_CEILING_C: f64 = 97.0;

/// RETIRED in ixcanaan.13: these are IX Tech's reverse-engineered points,
/// not Canaan's rows (174/302/396 MHz with FIT_POUT), and an earlier build
/// undervolted to 351 MHz / 3536 mV with 39 % fails on them. The API
/// refuses to start the search and a saved target is ignored; the code is
/// kept only until the search is rebuilt on the Canaan rows.
///
/// `(level, pll_freq_mhz, voltage_mv, temp_limit_c)` calibration anchors
/// from `/data/factory/hashrate_cali.ini` -- LOW/MED/HIGH, the same
/// three real validated operating points every other feature in this
/// file (temp-target's recovery ceiling, the power-target voltage
/// range) is ultimately anchored to.
const AUTOTUNE_ANCHORS: [(f64, [u32; 4], u32, f64); 3] = [
    (0.0, [210, 230, 250, 270], 3392, 80.0),
    (0.5, [338, 358, 378, 398], 3496, 85.0),
    (1.0, [420, 440, 460, 480], 3704, 90.0),
];

/// Interpolates `(pll_freq_mhz, voltage_mv, temp_limit_c)` for a given
/// autotune level -- see `AUTOTUNE_LEVEL_STEP`'s doc comment for why
/// this is the whole search space rather than two independent axes.
///
/// `level > 1.0` (past HIGH) is allowed, at explicit user request
/// ("go above HIGH as long as power stays under 137W") -- continues the
/// same MED->HIGH slope rather than refusing to extrapolate, but every
/// output field is still hard-clamped to this project's own absolute
/// validated bounds: 500MHz/domain (`patch_board_tuning`'s own
/// validator) and `POWER_TARGET_MAX_MV` (3800mV) for frequency/voltage.
/// `temp_limit_c` is NOT interpolated at all -- fixed at the highest
/// limit across `AUTOTUNE_ANCHORS` (HIGH's 90C) regardless of level, at
/// explicit user request. Power itself is bounded separately by
/// `effective_safety_w` in the autotune block, regardless of level.
fn level_to_freq_voltage_limit(level: f64) -> ([u32; 4], u32, f64) {
    let level = level.max(0.0);
    let (lo, hi) = if level <= 0.5 {
        (AUTOTUNE_ANCHORS[0], AUTOTUNE_ANCHORS[1])
    } else {
        (AUTOTUNE_ANCHORS[1], AUTOTUNE_ANCHORS[2])
    };
    let (lo_level, lo_freq, lo_volt, _lo_limit) = lo;
    let (hi_level, hi_freq, hi_volt, _hi_limit) = hi;
    let span = hi_level - lo_level;
    // frac can exceed 1.0 when level > 1.0 -- deliberate extrapolation,
    // bounded by the per-field clamps below rather than by frac itself.
    let frac = if span > 0.0 { (level - lo_level) / span } else { 0.0 };

    // Interpolate/extrapolate the base domain only, then rebuild the
    // other three with the fixed +20MHz-per-domain spacing every
    // calibration anchor shares -- keeps every generated point
    // non-decreasing across domains, which `patch_board_tuning`'s own
    // validator requires, rather than risking independent per-domain
    // rounding drift. Clamped to 440 so domain3 (base+60) never exceeds
    // the 500MHz/domain absolute ceiling.
    let base = (lo_freq[0] as f64 + frac * (hi_freq[0] as f64 - lo_freq[0] as f64)).round() as i32;
    let base = base.clamp(TEMP_TARGET_MIN_MHZ as i32, 460);
    let freq = [base as u32, (base + 20) as u32, (base + 40) as u32, (base + 60) as u32];

    let volt_f = lo_volt as f64 + frac * (hi_volt as f64 - lo_volt as f64);
    let steps = (volt_f / POWER_TARGET_STEP_MV as f64).round() as i32;
    let mut volt_mv = steps * POWER_TARGET_STEP_MV;
    if volt_mv == POWER_TARGET_AVOID_MV {
        // Straight-line interpolation between MED (3496mV) and HIGH
        // (3704mV) passes through 3600mV -- the documented core-domain
        // migration-collapse voltage POWER_TARGET_AVOID_MV exists to
        // dodge. Step one grid unit further in the direction of travel.
        volt_mv += if frac >= 0.5 { POWER_TARGET_STEP_MV } else { -POWER_TARGET_STEP_MV };
    }
    volt_mv = volt_mv.clamp(POWER_TARGET_MIN_MV, POWER_TARGET_MAX_MV);

    let limit_c = AUTOTUNE_TEMP_CEILING_C;
    (freq, volt_mv as u32, limit_c)
}

/// Builds the 8 AsicBoost version-rolling candidates for a job's mid_id
/// slots. `set_vmask()`-equivalent: candidate list is
/// `[0, full_mask, individual_bit_15, individual_bit_16, ...,
/// individual_bit_28]` (bits 13-14 of the mask never get their own slot;
/// the loop starts at bit 15), each OR'd with the job's base version.
/// Callers bswap the result before sending it over the wire
/// (`get_vmask()`-equivalent).
fn nano3s_vmask_candidates(base: bitcoin::block::Version, mask: u32) -> [u32; 8] {
    let mut candidates = [0u32; 8];
    let mut idx = 0usize;
    candidates[idx] = 0;
    idx += 1;
    if idx < 8 {
        candidates[idx] = mask;
        idx += 1;
    }
    for bit in 15..=28u32 {
        if idx >= 8 {
            break;
        }
        if (mask >> bit) & 1 == 1 {
            candidates[idx] = 1u32 << bit;
            idx += 1;
        }
    }
    let base_u32 = base.to_consensus() as u32;
    candidates.map(|c| base_u32 | c)
}

/// Recovers the pool's raw 32-bit version-rolling mask (e.g. 0x1fffe000)
/// from `VersionTemplate::gp_bits_mask()`'s compact 16-bit form (bits
/// 13-28), for use with `nano3s_vmask_candidates()`, which needs the real
/// mask value, not a pre-extracted bit pattern.
fn gp_bits_mask_to_raw(gp_mask: GeneralPurposeBits) -> u32 {
    (u16::from_be_bytes(*gp_mask.as_bytes()) as u32) << 13
}

/// Reverses the byte order of each 4-byte word in `bytes` in place
/// position -- i.e. `[a,b,c,d, e,f,g,h, ...]` becomes
/// `[d,c,b,a, h,g,f,e, ...]`, word positions unchanged. `bytes.len()`
/// must be a multiple of 4.
fn word_bswap32(bytes: &[u8]) -> Vec<u8> {
    bytes.chunks_exact(4).flat_map(|w| w.iter().rev().copied()).collect()
}

/// Header layout offset for the merkle root field, matching the wire
/// contract `rtos_core.elf`'s `miner_gen_nonce2_work()` parses.
const HEADER_MERKLE_OFFSET: i32 = 36;
/// Nonce2 field width -- the A3197S's single 32-bit nonce2 register.
const _NONCE2_SIZE: i32 = 4;

// ---------------------------------------------------------------------------
// Board registration
// ---------------------------------------------------------------------------

inventory::submit! {
    VirtualBoardDescriptor {
        device_type: "nano3s",
        name: "Avalon Nano3s",
        create_fn: || Box::pin(create_nano3s_board()),
    }
}

fn env_enabled() -> bool {
    std::env::var("MUJINA_NANO3S_ENABLE")
        .map(|v| v == "1")
        .unwrap_or(false)
}

#[cfg(all(feature = "nano3s", target_arch = "riscv64"))]
mod companion_binaries {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use tracing::{error, info, warn};

    const EMBEDDED_NANO3S_UI: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../nano3s_ui/target/riscv64gc-unknown-linux-gnu/release/nano3s_ui"
    ));

    const EMBEDDED_FB_BUTTON: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../fb_hijack/target/riscv64gc-unknown-linux-gnu/release/fb_button"
    ));

    const EMBEDDED_RTOS_CORE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../rtos_core/build/rtos_core.elf"
    ));

    const EMBEDDED_STARTUP_SH: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../deploy/mujina_display_startup.sh"
    ));

    const EMBEDDED_BLE_SETUP: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../target/riscv64gc-unknown-linux-gnu/release/ble_setup.stripped"
    ));

    pub fn sync_companion_binaries() {
        sync_one("/data/nano3s_ui", EMBEDDED_NANO3S_UI, Some("nano3s_ui"));
        sync_one("/mntapp/release/linux/app/fb_button", EMBEDDED_FB_BUTTON, Some("fb_button"));
        sync_one(
            "/mntapp/release/linux/app/mujina_display_startup.sh",
            EMBEDDED_STARTUP_SH,
            None,
        );
        sync_one("/data/ble_setup", EMBEDDED_BLE_SETUP, Some("ble_setup"));
        if sync_one("/mntapp/release/rtt/rtos_core.elf", EMBEDDED_RTOS_CORE, None) {
            info!("Updated /mntapp/release/rtt/rtos_core.elf; rebooting to load updated Core 1 firmware...");
            let _ = fs::write("/sharefs/reboot_request", "rtos_core_updated\n");
            let _ = Command::new("sync").status();
            let _ = Command::new("/sbin/reboot").arg("-f").status();
        }
    }

    fn sync_one(live_path: &str, embedded: &[u8], proc_name: Option<&str>) -> bool {
        if embedded.is_empty() {
            return false;
        }
        let needs_update = match fs::read(live_path) {
            Ok(existing) => existing != embedded,
            Err(_) => true,
        };

        if !needs_update {
            return false;
        }

        info!("Companion binary {} needs update ({} bytes). Staging...", live_path, embedded.len());
        let staged_path = format!("{}.new", live_path);
        let write_res = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&staged_path)?;
            file.write_all(embedded)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            error!("Failed to write/sync staged {}: {}", staged_path, e);
            let _ = fs::remove_file(&staged_path);
            return false;
        }

        if let Err(e) = fs::set_permissions(&staged_path, fs::Permissions::from_mode(0o755)) {
            warn!("Failed to chmod {}: {}", staged_path, e);
        }

        if let Err(e) = fs::rename(&staged_path, live_path) {
            error!("Failed to rename {} to {}: {}", staged_path, live_path, e);
            let _ = fs::remove_file(&staged_path);
            return false;
        }

        if let Some(proc_name) = proc_name {
            info!("Successfully installed new companion binary at {}. Restarting process...", live_path);
            // Kill existing process so supervisor restarts it with the new binary
            let _ = Command::new("killall").arg("-9").arg(proc_name).status();
            let _ = Command::new("pkill").arg("-9").arg("-f").arg(proc_name).status();
        } else {
            info!("Successfully installed new companion file at {}.", live_path);
        }
        true
    }
}

#[cfg(not(all(feature = "nano3s", target_arch = "riscv64")))]
mod companion_binaries {
    pub fn sync_companion_binaries() {}
}

async fn create_nano3s_board() -> Result<BackplaneConnector> {
    if !env_enabled() {
        anyhow::bail!("nano3s board not configured (MUJINA_NANO3S_ENABLE not set to 1)");
    }

    companion_binaries::sync_companion_binaries();

    let info = BoardInfo {
        model: "Avalon Nano3s (A3197S x12)".into(),
        firmware_version: None,
        serial_number: Some("nano3s-0".into()),
    };

    let initial_state = BoardTelemetry {
        name: info.serial_number.clone().unwrap(),
        model: info.model.clone(),
        serial: info.serial_number.clone(),
        ..Default::default()
    };
    // telemetry_tx is moved into the worker thread (`run_worker`), which
    // sends an update on every fresh IPC_MSG_STATUS.
    let (telemetry_tx, telemetry_rx) = watch::channel(initial_state);

    let thread = Nano3sHashThread::new(telemetry_tx)?;

    Ok(BackplaneConnector {
        info,
        threads: vec![Box::new(thread)],
        telemetry_rx,
        shutdown: None,
    })
}

// ---------------------------------------------------------------------------
// Job bookkeeping (needed to verify/reconstruct a Share once a nonce comes
// back -- rtos_core.elf only echoes job_id/nonce2/nonce, not the full job).
// ---------------------------------------------------------------------------

struct JobContext {
    version_base: bitcoin::block::Version,
    prev_blockhash: bitcoin::BlockHash,
    bits: bitcoin::pow::CompactTarget,
    /// Raw coinbase parts, kept so a per-nonce2 coinbase can be rebuilt
    /// exactly as `rtos_core.elf`'s `miner_gen_nonce2_work()` builds it.
    coinbase1: Vec<u8>,
    coinbase2: Vec<u8>,
    extranonce1: Vec<u8>,
    /// Negotiated extranonce2 width (e.g. 3 for PowerPool, 6 for Braiins, 8 for Ocean)
    en2_size: u8,
    /// Fixed upper 32 bits of the pool's 8-byte extranonce2 space for
    /// this job. The chip only varies the lower 32 bits (its one 32-bit
    /// nonce2 register); this fixed upper half is spliced into the
    /// coinbase right after it so the full 8-byte field, coinbase length,
    /// and merkle root match what the pool expects.
    en2_high: u32,
    merkle_branches: Vec<bitcoin::TxMerkleNode>,
    ntime: u32,
    share_target: bitcoin::pow::Target,
    share_tx: mpsc::Sender<Share>,
    /// Pre-bswap `base_version | candidate[mid_id]` values, one per
    /// AsicBoost mid_id slot -- see `nano3s_vmask_candidates()`.
    /// `send_task_to_chain()` bswaps these before wire transmission;
    /// `verify_and_build_share()` uses them as stored here.
    vmask_candidates: [u32; 8],
}

/// Extranonce slot bytes exactly as `rtos_core.elf` lays them out: zero
/// padding for slots wider than 8 bytes (Stratum V2 extended channels may
/// grant up to 32), then the chip's rolled nonce2 little-endian (up to 4
/// bytes), then the fixed `en2_high` little-endian (up to 4 bytes). For
/// slots of 1--8 bytes this is the layout every earlier build used, so
/// Stratum V1 shares are byte-for-byte unchanged.
fn nano3s_extranonce_bytes(en2_size: u8, nonce2: u32, en2_high: u32) -> Vec<u8> {
    let en2_size = en2_size as usize;
    let pad = en2_size.saturating_sub(8);
    let tail = en2_size - pad;
    let chip_bytes = tail.min(4);
    let high_bytes = tail.saturating_sub(4);
    let mut out = Vec::with_capacity(en2_size);
    out.resize(pad, 0);
    out.extend_from_slice(&nonce2.to_le_bytes()[..chip_bytes]);
    out.extend_from_slice(&en2_high.to_le_bytes()[..high_bytes]);
    out
}

/// Offset of the chip-rolled nonce2 inside the extranonce slot.
fn nano3s_nonce2_pad(en2_size: u8) -> usize {
    (en2_size as usize).saturating_sub(8)
}

/// Rebuilds the coinbase for a specific 4-byte nonce2 (little-endian) and
/// climbs the Merkle branches to produce the root, matching
/// `rtos_core.elf`'s `miner_gen_nonce2_work()`. Hashes the coinbase as an
/// opaque byte string (not via `bitcoin`'s `Transaction` deserializer):
/// the coinbase is 4 bytes shorter than the script-length prefix baked
/// into `coinbase1` declares, so it is not a well-formed, parseable
/// transaction, but `sha256d` doesn't care.
fn compute_merkle_root_for_nonce2(ctx: &JobContext, nonce2: u32) -> bitcoin::TxMerkleNode {
    let en2_size = ctx.en2_size as usize;
    let mut coinbase = Vec::with_capacity(
        ctx.coinbase1.len() + ctx.extranonce1.len() + en2_size + ctx.coinbase2.len(),
    );
    coinbase.extend_from_slice(&ctx.coinbase1);
    coinbase.extend_from_slice(&ctx.extranonce1);
    coinbase.extend_from_slice(&nano3s_extranonce_bytes(ctx.en2_size, nonce2, ctx.en2_high));
    coinbase.extend_from_slice(&ctx.coinbase2);

    let mut current = sha256d::Hash::hash(&coinbase).to_byte_array();
    for branch in &ctx.merkle_branches {
        let mut combined = [0u8; 64];
        combined[..32].copy_from_slice(&current);
        combined[32..].copy_from_slice(branch.as_byte_array());
        current = sha256d::Hash::hash(&combined).to_byte_array();
    }
    bitcoin::TxMerkleNode::from_byte_array(current)
}

/// Rebuilds a share's header hash from a reported nonce and mid_id, and
/// returns `(share, local_verify_passed)`. The `Share` is always built
/// and submitted regardless of `local_verify_passed`, which is returned
/// for diagnostic logging only.
///
/// `mid_id` (mirrors `Nano3sNonce.mid_id` / `struct toast_nonce.mid_id`)
/// selects which of the 8 AsicBoost vmask candidates the chip used for
/// this nonce; the header's version field is set from
/// `ctx.vmask_candidates[mid_id]`, falling back to `ctx.version_base` for
/// an out-of-range index. `ctx.ntime` is used directly, with no
/// carry-reconstruction (ntime-rolling is disabled on this chip).
///
/// The 80-byte header message is hashed with the following byte layout:
/// version and nonce in natural big-endian byte form (no transform);
/// prev_blockhash, ntime, and bits each with their 32-bit words
/// byte-reversed in place (word positions unchanged); merkle_root used
/// raw, exactly as `compute_merkle_root_for_nonce2()` returns it.
/// `bitcoin::block::Header::block_hash()` cannot express this byte
/// layout (it always uses standard consensus serialization), so `nonce`
/// is byte-swapped before being handed to `Header`, which then produces
/// the correct hash via its normal little-endian consensus encoding.
fn verify_and_build_share(ctx: &JobContext, nonce2: u32, nonce: u32, mid_id: u8) -> (Share, bool) {
    let merkle_root = compute_merkle_root_for_nonce2(ctx, nonce2);
    // Select this mid_id slot's vmask candidate as the version field.
    let version_word = ctx
        .vmask_candidates
        .get(mid_id as usize)
        .copied()
        .unwrap_or(ctx.version_base.to_consensus() as u32);
    let version = bitcoin::block::Version::from_consensus(version_word as i32);

    // Standard consensus serialization is the canonical hash once
    // prevhash/ntime/bits/version are each in their plain,
    // untransformed form. `nonce` is byte-swapped here so that
    // `Header`'s little-endian consensus encoding reproduces the
    // chip's natural big-endian nonce byte order.
    // `share.nonce` below stays unswapped -- `SubmitParams::to_stratum_json()`
    // formats it via `format!("{:08x}", nonce)`, which already emits the
    // nonce's natural byte order for the raw value.
    let std_header = bitcoin::block::Header {
        version,
        prev_blockhash: ctx.prev_blockhash,
        merkle_root,
        time: ctx.ntime,
        bits: ctx.bits,
        nonce: nonce.swap_bytes(),
    };
    let hash = std_header.block_hash();
    let diff = Difficulty::from_hash(&hash);
    // See NANO3S_MAX_SANE_DIFFICULTY's doc comment. Only the value fed
    // into the hashrate estimator below is capped -- `hash`/`nonce` used
    // for pool submission and local verification are untouched.
    let capped_diff = if diff.as_u64() > NANO3S_MAX_SANE_DIFFICULTY {
        Difficulty::from_f64(NANO3S_MAX_SANE_DIFFICULTY as f64)
    } else {
        diff
    };

    {
        let mut best = BEST_SHARE_DIFF.lock().unwrap_or_else(|e| e.into_inner());
        let d = capped_diff.as_f64();
        if d > *best {
            *best = d;
        }
    }

    // Local pre-verification against ctx.share_target does not gate
    // submission from this function; scheduler.rs's own gate re-checks
    // `hash` independently before submitting.
    let local_verify_passed = ctx.share_target.is_met_by(hash);
    let share = Share {
        nonce,
        hash,
        version,
        ntime: ctx.ntime,
        // Exact slot bytes the chip hashed, at the pool's negotiated width
        // (e.g. 3, 6, 8 bytes for Stratum V1; up to 32 for Stratum V2).
        extranonce: Extranonce::from_bytes(&nano3s_extranonce_bytes(ctx.en2_size, nonce2, ctx.en2_high)).ok(),
        // Uses this nonce's own achieved difficulty (`diff`, computed
        // above) rather than `ctx.share_target`, since every reported
        // nonce is recorded (not just accepted shares) -- an unbiased
        // "shares method" estimator once averaged over many nonces.
        expected_work: capped_diff.to_target().to_work(),
    };
    (share, local_verify_passed)
}

// ---------------------------------------------------------------------------
// HashThread implementation
// ---------------------------------------------------------------------------

enum WorkerCommand {
    UpdateTask {
        task: HashTask,
        replace: bool,
        response_tx: tokio::sync::oneshot::Sender<Result<Option<HashTask>>>,
    },
    GoIdle {
        response_tx: tokio::sync::oneshot::Sender<Result<Option<HashTask>>>,
    },
    Shutdown,
}

pub struct Nano3sHashThread {
    command_tx: std::sync::mpsc::Sender<WorkerCommand>,
    event_rx: Option<mpsc::Receiver<HashThreadEvent>>,
    status: Arc<Mutex<HashThreadStatus>>,
    capabilities: HashThreadCapabilities,
    _thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl Nano3sHashThread {
    fn new(telemetry_tx: watch::Sender<BoardTelemetry>) -> Result<Self> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel(100);
        let status = Arc::new(Mutex::new(HashThreadStatus::default()));
        let status_clone = Arc::clone(&status);

        let handle = std::thread::Builder::new()
            .name("nano3s-worker".into())
            .spawn(move || run_worker(cmd_rx, evt_tx, status_clone, telemetry_tx))
            .map_err(|e| anyhow!("failed to spawn nano3s worker thread: {e}"))?;

        Ok(Self {
            command_tx: cmd_tx,
            event_rx: Some(evt_rx),
            status,
            capabilities: HashThreadCapabilities::default(),
            _thread_handle: Some(handle),
        })
    }
}

impl Drop for Nano3sHashThread {
    fn drop(&mut self) {
        let _ = self.command_tx.send(WorkerCommand::Shutdown);
    }
}

#[async_trait]
impl HashThread for Nano3sHashThread {
    fn name(&self) -> &str {
        "Avalon Nano3s (A3197S x12)"
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        // nano3s_ipc_open() is a blocking call (documented to take up to
        // ~180s, sometimes longer -- see nano3s_ipc_shim.h) already
        // performed by the worker thread's startup before it processes
        // any commands; nothing to do here beyond declaring an initial
        // expected hashrate. Real hashrate arrives via status polling
        // once rtos_core.elf starts reporting IPC_MSG_STATUS.
        Ok(())
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(WorkerCommand::UpdateTask {
                task: new_task,
                replace: false,
                response_tx,
            })
            .map_err(|_| anyhow!("nano3s worker command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from nano3s worker"))?
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(WorkerCommand::UpdateTask {
                task: new_task,
                replace: true,
                response_tx,
            })
            .map_err(|_| anyhow!("nano3s worker command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from nano3s worker"))?
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(WorkerCommand::GoIdle { response_tx })
            .map_err(|_| anyhow!("nano3s worker command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from nano3s worker"))?
    }

    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.lock().unwrap().clone()
    }
}

/// Builds the 128-byte header buffer `rtos_core.elf` expects -- see the
/// module doc comment's byte-order notes.
///
/// `version` is written little-endian. `prev_blockhash` is written via
/// `word_bswap32()` (each 4-byte word reversed in place) to recover the
/// raw wire byte order the chip's register-loading expects. `ntime` and
/// `bits` are written big-endian.
fn build_header_bytes(version: bitcoin::block::Version, prev_blockhash: bitcoin::BlockHash, ntime: u32, bits: bitcoin::pow::CompactTarget) -> [u8; 128] {
    let mut header = [0u8; 128];
    header[0..4].copy_from_slice(&(version.to_consensus() as u32).to_le_bytes());
    header[4..36].copy_from_slice(&word_bswap32(&prev_blockhash.to_byte_array()));
    // header[36:68] (merkle root) intentionally left zero -- rtos_core.elf
    // fills this in on every work refresh from coinbase+merkles+nonce2.
    header[68..72].copy_from_slice(&ntime.to_be_bytes());
    // `bits` also feeds the chip's difficulty comparator via the separate
    // `target` IPC parameter (target_bytes_for(ctx.share_target)), not
    // via this header buffer.
    header[72..76].copy_from_slice(&bits.to_consensus().to_be_bytes());
    header
}

/// Computes share difficulty from the target via
/// `Difficulty::from_target()` (`Target::difficulty_float()`).
fn difficulty_of(share_target: bitcoin::pow::Target) -> f64 {
    share_target.difficulty_float()
}

/// Extracts target bytes [20:28) of the 256-bit little-endian target,
/// which is stored as four sequential 64-bit LE "digits" at byte offsets
/// 24/16/8/0 (most-significant digit at offset 24). Bytes [20:28) span
/// the low half of that top digit plus the high half of the next one
/// down, where the target's magnitude lives for realistic difficulties.
fn target_bytes_for(share_target: bitcoin::pow::Target) -> [u8; 32] {
    let full = share_target.to_le_bytes();
    let mut target = [0u8; 32];
    target[0..8].copy_from_slice(&full[20..28]);
    target
}

fn send_task_to_chain(job_id: u32, task: &HashTask, work_restart: bool) -> Result<Option<JobContext>> {
    let template = task.template.as_ref();
    let mrt: &MerkleRootTemplate = match &template.merkle_root {
        MerkleRootKind::Computed(mrt) => mrt,
        MerkleRootKind::Fixed(_) => {
            anyhow::bail!(
                "nano3s: header-only (Stratum v2 simple mode) jobs are not supported -- \
                 this hardware needs raw coinbase+branches for per-chip nonce2 rolling"
            );
        }
    };

    let en2 = task
        .extranonce
        .ok_or_else(|| anyhow!("nano3s: task has no extranonce assigned"))?;
    let en2_width = en2.width();
    if en2_width > Extranonce::MAX_WIDTH || en2_width == 0 {
        anyhow::bail!("nano3s: extranonce width {en2_width} outside 1..=32");
    }
    let en2_size = en2_width as u8;
    // The scheduler's slice of the range is a counter in the low (up to)
    // 8 bytes of the slot. Its low 32 bits seed the chip's nonce2 register
    // and the next 32 bits stay fixed for the job; both are laid out
    // little-endian the way `rtos_core.elf` rolls them, and the share
    // reports those exact bytes, so the pool sees what the chip hashed.
    let en2_bytes: Vec<u8> = en2.into();
    let mut counter = [0u8; 8];
    let tail = &en2_bytes[en2_bytes.len().saturating_sub(8)..];
    counter[8 - tail.len()..].copy_from_slice(tail);
    let en2_value = u64::from_be_bytes(counter);
    let tail_len = (en2_size as usize).min(8);
    let chip_nonce2_size = tail_len.min(4) as i32;
    let high_en2_bytes = tail_len.saturating_sub(4);
    let nonce2_start = (en2_value & 0xFFFF_FFFF) as u32;
    let en2_high = if high_en2_bytes > 0 { (en2_value >> 32) as u32 } else { 0 };

    let coinbase1 = mrt.coinbase_prefix.clone();
    let extranonce1 = mrt.extranonce_prefix.clone();
    let coinbase2 = mrt.coinbase_suffix.clone();
    let nonce2_offset = (coinbase1.len() + extranonce1.len() + nano3s_nonce2_pad(en2_size)) as i32;

    // Nonce2 embedded little-endian, matching miner_gen_nonce2_work()'s
    // convention. rtos_core.elf's miner_gen_nonce2_work() copies
    // `chip_nonce2_size` bytes on every task_send_work() call using its own
    // internal nonce2 counter, so this initial value only matters for the first send.
    let mut coinbase = Vec::with_capacity(coinbase1.len() + extranonce1.len() + en2_size as usize + coinbase2.len());
    coinbase.extend_from_slice(&coinbase1);
    coinbase.extend_from_slice(&extranonce1);
    coinbase.extend_from_slice(&nano3s_extranonce_bytes(en2_size, nonce2_start, en2_high));
    coinbase.extend_from_slice(&coinbase2);

    let nmerkles = mrt.merkle_branches.len();
    if nmerkles > 30 {
        anyhow::bail!("nano3s: job has {nmerkles} merkle branches, hardware wire format supports at most 30");
    }
    let mut merkles_flat = vec![0u8; nmerkles * 32];
    for (i, branch) in mrt.merkle_branches.iter().enumerate() {
        merkles_flat[i * 32..(i + 1) * 32].copy_from_slice(branch.as_byte_array());
    }

    let header = build_header_bytes(template.version.base(), template.prev_blockhash, task.ntime, template.bits);
    // `template.share_target` is the current pool session target (Layer
    // 3), not the scheduler's flood-control target (Layer 2). No floor is
    // applied.
    let target = target_bytes_for(template.share_target);
    // `vmask_candidates` (pre-bswap, per-slot consensus version) is
    // stored in JobContext for verify_and_build_share() to use unchanged;
    // `dynamic_vmask` (sent over the wire) is the bswapped form.
    let raw_mask = gp_bits_mask_to_raw(template.version.gp_bits_mask());
    let vmask_candidates = nano3s_vmask_candidates(template.version.base(), raw_mask);
    let dynamic_vmask: [u32; 8] = vmask_candidates.map(|v| v.swap_bytes());

    let rc = unsafe {
        nano3s_ipc_send_job(
            job_id,
            nonce2_start,
            nonce2_offset,
            chip_nonce2_size,
            coinbase.as_ptr(),
            coinbase.len() as u32,
            HEADER_MERKLE_OFFSET,
            merkles_flat.as_ptr(),
            nmerkles as i32,
            header.as_ptr(),
            target.as_ptr(),
            if work_restart { 1 } else { 0 },
            dynamic_vmask.as_ptr(),
        )
    };
    if rc != 0 {
        anyhow::bail!("nano3s_ipc_send_job failed (job_id=0x{job_id:08x})");
    }

    Ok(Some(JobContext {
        version_base: template.version.base(),
        prev_blockhash: template.prev_blockhash,
        bits: template.bits,
        coinbase1,
        coinbase2,
        extranonce1,
        en2_size,
        en2_high,
        merkle_branches: mrt.merkle_branches.clone(),
        ntime: task.ntime,
        share_target: task.share_target,
        share_tx: task.share_tx.clone(),
        vmask_candidates,
    }))
}

/// INA226 power monitor. Bus voltage: 1.25 mV/LSB (reg 0x02). Shunt
/// voltage: 2.5 uV/LSB, signed (reg 0x01). `i2cget`'s word mode returns
/// SMBus LSB-first byte order, swapped back before applying the scale.
/// Power = bus_v * (shunt_v / assumed_shunt_ohms), assuming a 10mOhm
/// shunt. Returns 0.0 on any read failure ("unavailable", not "0W
/// measured").
const POWER_I2C_BUS: u32 = 2;
const POWER_I2C_ADDR: u32 = 0x40;

fn i2c_read_word(bus: u32, addr: u32, reg: u32) -> Option<u32> {
    let output = std::process::Command::new("i2cget")
        .args(["-y", &bus.to_string(), &format!("0x{addr:02x}"), &format!("0x{reg:02x}"), "w"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    let val = if let Some(hex) = text.strip_prefix("0x") {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        text.parse().ok()?
    };
    if val > 0xFFFF { None } else { Some(val) }
}

/// Reads the INA226 and returns `(bus_v, current_a, power_w)`. This is
/// the USB-C PD input rail, not the ASIC core rail.
fn read_power_estimate() -> (f64, f64, f64) {
    let (Some(raw_bus), Some(raw_shunt)) = (
        i2c_read_word(POWER_I2C_BUS, POWER_I2C_ADDR, 0x02),
        i2c_read_word(POWER_I2C_BUS, POWER_I2C_ADDR, 0x01),
    ) else {
        return (0.0, 0.0, 0.0);
    };

    let bv_swapped = ((raw_bus & 0xff) << 8) | ((raw_bus >> 8) & 0xff);
    let sv_swapped = ((raw_shunt & 0xff) << 8) | ((raw_shunt >> 8) & 0xff);
    let shunt_signed = sv_swapped as u16 as i16;

    let bus_v = bv_swapped as f64 * 1.25 / 1000.0;
    let shunt_v = shunt_signed as f64 * 0.0025 / 1000.0;
    let current_a = shunt_v / 0.010; // assumed 10mOhm shunt, unconfirmed

    (bus_v, current_a, bus_v * current_a)
}

fn i2c_read_byte(bus: u32, addr: u32, reg: u32) -> Option<u8> {
    let output = std::process::Command::new("i2cget")
        .args(["-y", &bus.to_string(), &format!("0x{addr:02x}"), &format!("0x{reg:02x}")])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    if let Some(hex) = text.strip_prefix("0x") {
        u8::from_str_radix(hex, 16).ok()
    } else {
        text.parse().ok()
    }
}

/// Margin subtracted from the classified/overridden PD ceiling before
/// it's allowed to constrain POWER_TARGET_SAFETY_W (see
/// pd_ceiling_w_for_voltage and read_psu_status). Originally 10W;
/// narrowed to 3W on 2026-09-16 at explicit user request so a 137W
/// safety ceiling stays reachable against this device's 140W EPR
/// contract -- defensible here specifically because the 28V/36V/48V EPR
/// tiers are a spec-guaranteed exact 5A pairing (not an estimate, see
/// pd_ceiling_w_for_voltage's doc comment), unlike the SPR tiers below
/// it in that same function, where the assumed current is a real guess
/// and this margin is the only thing guarding against it being wrong.
const PD_CEILING_MARGIN_W: f64 = 3.0;

const PD_I2C_ADDR: u32 = 0x42;

/// HUSB238A `PD_STATUS1` (reg `0x01`) bit 6 = ATTACH -- whether a PD
/// contract is currently established. This is the only bit read from
/// this chip; `PD_STATUS0`'s voltage/current code nibbles are NOT
/// decoded here -- live-verified 2026-09-16 that they read wrong for
/// this board: `PD_STATUS0=0x40` decodes on the standard (base
/// HUSB238) code table to 15V/0.5A, while the INA226 on the same bus
/// simultaneously measures 27.64V/3.05A. This chip variant negotiates
/// USB PD 3.1 EPR (28/36/48V), which uses code values the base table
/// doesn't cover, so its raw codes are not trustworthy here -- bus
/// voltage from the INA226 is used as the sole ground truth instead
/// (see [`pd_ceiling_w_for_voltage`]).
fn read_pd_attached() -> Option<bool> {
    i2c_read_byte(POWER_I2C_BUS, PD_I2C_ADDR, 0x01).map(|v| v & 0x40 != 0)
}

/// Conservative USB-C PD power-contract ceiling, classified from
/// measured INA226 bus voltage alone -- never from HUSB238A's own
/// status codes (see [`read_pd_attached`]'s doc comment for why).
/// Current is *assumed* at each voltage tier's typical/spec maximum,
/// never measured, so this only ever misclassifies in the conservative
/// direction (a charger that can't sustain the assumed current at a
/// given voltage would show it as a power/voltage sag long before this
/// classification would matter) -- it never raises the ceiling above
/// what [`POWER_TARGET_SAFETY_W`] already validates, only ever adds a
/// tighter cap when a weaker supply than the board's own 28V EPR
/// design point is detected.
///
/// The 28V/36V/48V EPR tier is a hard USB PD 3.1 spec rule (Fixed EPR
/// PDOs are always exactly 5A, unlike SPR tiers which vary by
/// charger), so 140W at >=26V is not a guess. The SPR tiers below it
/// are deliberately conservative real-world ceilings, since this board
/// can't read the charger's actual advertised max current for those.
fn pd_ceiling_w_for_voltage(bus_v: f64) -> f64 {
    if bus_v >= 26.0 {
        140.0 // 28V EPR Fixed @ 5A (spec-mandated pairing)
    } else if bus_v >= 18.0 {
        100.0 // 20V SPR Fixed @ 5A (common PD3.0 100W ceiling)
    } else if bus_v >= 13.0 {
        45.0 // 15V @ 3A
    } else if bus_v >= 7.0 {
        27.0 // 9V @ 3A
    } else if bus_v > 0.0 {
        15.0 // 5V @ 3A
    } else {
        f64::INFINITY // no reading -- unavailable, not "0V measured"; don't force the ceiling down on an I2C glitch
    }
}

/// Live power-input snapshot for `GET /api/v0/boards/{name}/psu` and
/// `/system`: a fresh INA226 / HUSB238A read plus the persisted profile
/// (`psu.conf`, see [`psu`]). Polled infrequently by the dashboard.
#[derive(Clone, Debug)]
pub(crate) struct PowerInputStatus {
    pub bus_v: Option<f64>,
    pub current_a: Option<f64>,
    pub power_w: Option<f64>,
    pub attached: Option<bool>,
    /// USB-C PD contract classified from the bus voltage (USB-C types).
    pub detected_ceiling_w: Option<f64>,
    pub profile: psu::PsuProfile,
    pub limits: psu::PsuLimits,
}

pub(crate) fn read_power_input() -> PowerInputStatus {
    let (bus_v, current_a, power_w) = read_power_estimate();
    let has = bus_v > 0.0;
    let profile = psu::current();
    let detected_ceiling_w = if has {
        Some(pd_ceiling_w_for_voltage(bus_v)).filter(|w| w.is_finite())
    } else {
        None
    };
    // Factory and Aftermarket USB-C are both held to the PD contract read
    // from the bus voltage; Direct DC has no contract.
    let pd = if profile.psu_type.is_usb_c() {
        detected_ceiling_w.unwrap_or(f64::INFINITY)
    } else {
        f64::NAN
    };
    let limits = profile.limits(pd);
    PowerInputStatus {
        bus_v: has.then_some(bus_v),
        current_a: has.then_some(current_a),
        power_w: has.then_some(power_w),
        attached: if profile.psu_type.is_usb_c() { read_pd_attached() } else { None },
        detected_ceiling_w,
        profile,
        limits,
    }
}

/// Contract the API checks manual setpoints against (USB-C types).
pub(crate) fn pd_contract_for_gate() -> f64 {
    if !psu::current().psu_type.is_usb_c() {
        return f64::NAN;
    }
    let (bus_v, _, _) = read_power_estimate();
    if bus_v > 0.0 { pd_ceiling_w_for_voltage(bus_v) } else { f64::INFINITY }
}

/// Pre-.12 tuple view: (bus V, attached, detected contract W, declared W, cap W).
pub(crate) fn read_psu_status() -> (Option<f64>, Option<bool>, Option<f64>, Option<f64>, f64) {
    let s = read_power_input();
    let declared = (s.profile.psu_type != psu::PsuType::FactoryUsbC).then(|| s.profile.effective_declared_w());
    (s.bus_v, s.attached, s.detected_ceiling_w, declared, s.limits.cap_w)
}

/// Snapshot for `GET /api/v0/boards/{name}/autotune-hashrate` -- reads
/// fresh from `TUNING_CONF_PATH` rather than the worker loop's own
/// state, same reasoning as `read_psu_status`.
pub(crate) fn read_autotune_hashrate_status() -> (bool, Option<f64>, f64, u32, u32) {
    let cfg = load_tuning();
    let enabled = cfg.autotune_hashrate_target_ths.is_some();
    let level = cfg.autotune_level.unwrap_or(0.5);
    let (freq, volt, _) = level_to_freq_voltage_limit(level);
    (enabled, cfg.autotune_hashrate_target_ths, level, freq[0], volt)
}

/// Control file the harness (mujina_test_harness.c) polls independently
/// of IPC to drive power_en (GPIO34) and the fan.
const HARNESS_CONTROL_FILE: &str = "/tmp/harness_control";

fn write_harness_control(cmd: &str) {
    if let Err(e) = std::fs::write(HARNESS_CONTROL_FILE, cmd) {
        eprintln!("[nano3s] failed to write {HARNESS_CONTROL_FILE}: {e}");
    }
}

/// Status file the harness's `fan_tach_loop()` writes once per second:
/// `rpm=<int>\nduty=<int>\n`. `rpm=-1` means the tach device couldn't be
/// opened/armed at harness startup.
const FAN_STATUS_FILE: &str = "/tmp/fan_status";

/// Reads [`FAN_STATUS_FILE`], or `None` if the harness hasn't written one
/// yet (not started, or too old a build without tach support).
fn read_fan_status() -> Option<Fan> {
    let contents = std::fs::read_to_string(FAN_STATUS_FILE).ok()?;
    let mut rpm = None;
    let mut percent = None;
    for line in contents.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        match key {
            "rpm" => rpm = val.parse::<i32>().ok().filter(|v| *v >= 0).map(|v| v as u32),
            "duty" => percent = val.parse::<u8>().ok(),
            _ => {}
        }
    }
    Some(Fan {
        name: "fan0".into(),
        rpm,
        percent,
        target_percent: None,
    })
}

/// Board outlet-air NTC thermistor (Shiheng B57891S0103, 10 kOhm), the
/// only discrete external temperature sensor on this board (no inlet
/// sensor; i2cdetect scan 2026-09-14). The kernel's `ntc-thermistor`
/// driver probes it as type "mf52a104f3950" (a 100 kOhm table) and its
/// hwmon `temp1_input` sits at exactly 50000 whatever the temperature, so
/// this reads the SoC ADC channel the device tree wires it to and converts
/// here. Divider from the DT node: 10 kOhm pull-up to 1.8 V, NTC to ground.
/// Channel 1 tracks heat live (832 raw at 80 C chips, ~1050 at 74 C).
/// B 3950 is the "f3950" in Canaan's own type name; absolute accuracy
/// isn't checked against a reference yet.
const OUTLET_ADC_DIR: &str = "/sys/bus/iio/devices/iio:device0";
const OUTLET_ADC_RAW: &str = "in_voltage1_raw";
const OUTLET_PULLUP_OHM: f64 = 10_000.0;
const OUTLET_PULLUP_MV: f64 = 1_800.0;
const OUTLET_NTC_R25_OHM: f64 = 10_000.0;
const OUTLET_NTC_B: f64 = 3950.0;

fn read_outlet_temp_c() -> Option<f64> {
    let read = |f: &str| -> Option<f64> {
        std::fs::read_to_string(format!("{OUTLET_ADC_DIR}/{f}")).ok()?.trim().parse().ok()
    };
    // in_voltage_scale is mV per LSB (0.44 on this SoC).
    let mv = read(OUTLET_ADC_RAW)? * read("in_voltage_scale")?;
    ntc_temp_c(mv)
}

/// NTC-to-ground divider voltage (mV) to degrees C; `None` when the
/// reading is outside the divider's range or the result is implausible.
fn ntc_temp_c(mv: f64) -> Option<f64> {
    if !(mv > 0.0 && mv < OUTLET_PULLUP_MV) {
        return None;
    }
    let ohm = OUTLET_PULLUP_OHM * mv / (OUTLET_PULLUP_MV - mv);
    let t = 1.0 / (1.0 / 298.15 + (ohm / OUTLET_NTC_R25_OHM).ln() / OUTLET_NTC_B) - 273.15;
    (-20.0..=150.0).contains(&t).then_some(t)
}

/// Control file this worker's own loop polls for pause/resume/tune
/// commands, bypassing the generic scheduler pause API
/// (`PATCH /api/v0/miner {"paused":true}`).
const MUJINA_CONTROL_FILE: &str = "/tmp/mujina_control";

/// Persisted Live Tuning state, surviving reboots the same way pool
/// config and the fan curve already do -- unlike those two, tuning
/// (PLL frequency, voltage, power-target, temp-target) previously lived
/// only in `run_worker()`'s own local variables, so it silently reset to
/// hardcoded defaults on every reboot despite the dashboard implying it
/// was a saved setting (a real reported bug, not a hypothetical).
const TUNING_CONF_PATH: &str = "/data/userconfig/tuning.conf";

#[derive(Debug, Clone, Default)]
struct PersistedTuning {
    pll_freq_mhz: Option<[u32; 4]>,
    voltage_mv: Option<u32>,
    power_target_w: Option<f64>,
    temp_target_c: Option<f64>,
    /// Hashrate-mode autotune target, TH/s. `Some` means the autotuner
    /// owns frequency+voltage (power-target/temp-target go idle while
    /// this is set) -- see AUTOTUNE_LEVEL_STEP's doc comment.
    autotune_hashrate_target_ths: Option<f64>,
    /// The autotuner's own search state (0.0=LOW..1.0=HIGH), so a reboot
    /// resumes searching from where it left off instead of restarting
    /// from the middle.
    autotune_level: Option<f64>,
    /// AutoTune profile or power/hashrate target (`auto_tune:` directive).
    /// `Some` means AutoTune owns frequency+voltage+fan escalation and the
    /// three aadhi loops above are forced off, at startup and live. `None` =
    /// off (default). Stored as `auto_tune_profile=<name|power:W|hashrate:T>`.
    auto_tune_profile: Option<TuneChoice>,
    /// Chip-temp target (C) the AutoTune fan loop holds; `None` = profile
    /// temp cap - 5 C.
    auto_fan_target_c: Option<f32>,
    /// Per-chip clock offsets, MHz; `None` = uniform clocks.
    chip_offset_mhz: Option<[i16; CHIP_COUNT]>,
    /// AutoTune search memory and the profile it belongs to.
    auto_memory: Option<(TuneProfile, SearchMemory)>,
    /// AutoTune search memory for Target mode (`power:<W>` / `hashrate:<T>`).
    target_memory: Option<(TuneTarget, SearchMemory)>,
    /// Per-chip clock tuner switch.
    chip_tune: bool,
    /// Continuous dynamic tuning switch.
    continuous: bool,
}

static TUNING_CONF_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn update_tuning_conf(f: impl FnOnce(&mut PersistedTuning)) {
    let _guard = TUNING_CONF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = std::path::Path::new(TUNING_CONF_PATH);
    let mut cfg = load_tuning_from(path);
    f(&mut cfg);
    write_tuning_conf_to(path, &cfg);
}

fn persist_continuous(on: bool) {
    update_tuning_conf(|cfg| cfg.continuous = on);
}

fn persist_chip_tune(on: bool) {
    update_tuning_conf(|cfg| cfg.chip_tune = on);
}

fn persist_chip_offsets(o: [i16; CHIP_COUNT]) {
    update_tuning_conf(|cfg| cfg.chip_offset_mhz = Some(o));
}

/// Sends `want` to the firmware unless it is already applied. On failure
/// `applied` keeps its old value, so the next call retries.
fn send_chip_offsets(want: [i16; CHIP_COUNT], applied: &mut [i16; CHIP_COUNT], why: &str) {
    if want == *applied {
        return;
    }
    if unsafe { nano3s_ipc_set_chip_pll_offset(want.as_ptr()) } == 0 {
        *applied = want;
        eprintln!("[nano3s] chip offsets {want:?} ({why})");
    } else {
        eprintln!("[nano3s] nano3s_ipc_set_chip_pll_offset failed; retrying next tick");
    }
}

/// Stops a per-chip tuner without leaving an unjudged trial behind: puts
/// the trial chip back, applies and persists the committed offsets, and
/// returns them.
fn stop_chip_tuner(mut ct: ChipTuner, applied: &mut [i16; CHIP_COUNT]) -> [i16; CHIP_COUNT] {
    ct.interrupt();
    let committed = ct.committed_offsets();
    send_chip_offsets(committed, applied, "per-chip tuner stopped");
    persist_chip_offsets(committed);
    committed
}

fn chip_goal(p: Option<TuneChoice>) -> ChipGoal {
    match p {
        Some(TuneChoice::Profile(TuneProfile::Efficient | TuneProfile::Quiet))
        | Some(TuneChoice::Target(TuneTarget::Hashrate(_))) => ChipGoal::Efficiency,
        _ => ChipGoal::Hashrate,
    }
}

/// `profile,freq,mv,ths,jth,floor_mv,ceiling_mhz`.
fn parse_auto_memory(s: &str) -> Option<(TuneProfile, SearchMemory)> {
    let f: Vec<&str> = s.split(',').map(str::trim).collect();
    let [p, freq, mv, ths, jth, floor, ceil] = f.as_slice() else { return None };
    Some((
        auto_tune::parse_directive(p).ok().flatten()?,
        SearchMemory {
            best: TuneSetpoint { frequency_mhz: freq.parse().ok()?, core_voltage_mv: mv.parse().ok()? },
            best_hashrate_ths: ths.parse().ok()?,
            best_j_th: jth.parse().ok()?,
            probe_floor_mv: floor.parse().ok()?,
            probe_ceiling_mhz: ceil.parse().ok()?,
        },
    ))
}

fn format_auto_memory((p, m): &(TuneProfile, SearchMemory)) -> String {
    format!(
        "{},{},{},{},{},{},{}",
        auto_tune::directive_for(Some(*p)).trim_start_matches("auto_tune:"),
        m.best.frequency_mhz,
        m.best.core_voltage_mv,
        m.best_hashrate_ths,
        m.best_j_th,
        m.probe_floor_mv,
        m.probe_ceiling_mhz
    )
}

fn persist_auto_memory(mem: Option<(TuneProfile, SearchMemory)>) {
    update_tuning_conf(|cfg| cfg.auto_memory = mem);
}

fn persist_target_memory(mem: Option<(TuneTarget, SearchMemory)>) {
    update_tuning_conf(|cfg| cfg.target_memory = mem);
}

/// Reads [`TUNING_CONF_PATH`], or all-`None` if missing/unparseable --
/// callers fall back to the existing hardcoded/env-var defaults either
/// way, same as `pool_config`'s own `load()`.
fn load_tuning() -> PersistedTuning {
    let _guard = TUNING_CONF_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_tuning_from(std::path::Path::new(TUNING_CONF_PATH))
}

fn load_tuning_from(path: &std::path::Path) -> PersistedTuning {
    let mut cfg = PersistedTuning::default();
    let Ok(contents) = std::fs::read_to_string(path) else {
        return cfg;
    };
    let mut freq = [None; 4];
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "freq0" => freq[0] = value.parse::<u32>().ok(),
            "freq1" => freq[1] = value.parse::<u32>().ok(),
            "freq2" => freq[2] = value.parse::<u32>().ok(),
            "freq3" => freq[3] = value.parse::<u32>().ok(),
            "voltage_mv" => cfg.voltage_mv = value.parse::<u32>().ok(),
            "power_target_w" => cfg.power_target_w = value.parse::<f64>().ok(),
            "temp_target_c" => cfg.temp_target_c = value.parse::<f64>().ok(),
            // Retired in ixcanaan.13 (IX Tech's 210/338/420 MHz at
            // 3392/3496/3704 mV anchors, not Canaan's rows): a saved
            // target is dropped so an old tuning.conf cannot restart it.
            "autotune_hashrate_target_ths" => {
                if value.parse::<f64>().is_ok() {
                    eprintln!("[nano3s] tuning.conf: ignoring retired autotune_hashrate_target_ths={value}");
                }
            }
            "autotune_level" => cfg.autotune_level = value.parse::<f64>().ok(),
            "auto_tune_profile" | "owner_tune_profile" => cfg.auto_tune_profile = auto_tune::parse_choice(value).ok().flatten(),
            "auto_fan_target_c" | "owner_fan_target_c" => {
                cfg.auto_fan_target_c =
                    value.parse::<f32>().ok().filter(|c| auto_tune::FAN_TARGET_RANGE_C.contains(c))
            }
            "chip_offset_mhz" => cfg.chip_offset_mhz = parse_chip_offsets(value),
            "auto_memory" | "owner_memory" => cfg.auto_memory = parse_auto_memory(value),
            "target_memory" => cfg.target_memory = auto_tune::parse_target_memory(value),
            "chip_tune" => cfg.chip_tune = value == "on",
            "continuous" => cfg.continuous = value == "on",
            _ => {}
        }
    }
    if let [Some(f0), Some(f1), Some(f2), Some(f3)] = freq {
        cfg.pll_freq_mhz = Some([f0, f1, f2, f3]);
    }
    cfg
}

fn write_tuning_conf_to(path: &std::path::Path, cfg: &PersistedTuning) {
    use std::io::Write as _;
    let mut out = String::new();
    if let Some(f) = cfg.pll_freq_mhz {
        out.push_str(&format!("freq0={}\nfreq1={}\nfreq2={}\nfreq3={}\n", f[0], f[1], f[2], f[3]));
    }
    if let Some(v) = cfg.voltage_mv {
        out.push_str(&format!("voltage_mv={v}\n"));
    }
    if let Some(w) = cfg.power_target_w {
        out.push_str(&format!("power_target_w={w}\n"));
    }
    if let Some(t) = cfg.temp_target_c {
        out.push_str(&format!("temp_target_c={t}\n"));
    }
    if let Some(t) = cfg.autotune_hashrate_target_ths {
        out.push_str(&format!("autotune_hashrate_target_ths={t}\n"));
    }
    if let Some(l) = cfg.autotune_level {
        out.push_str(&format!("autotune_level={l}\n"));
    }
    if let Some(p) = cfg.auto_tune_profile {
        out.push_str(&format!("auto_tune_profile={}\n", auto_tune::choice_text(Some(p))));
    }
    if let Some(c) = cfg.auto_fan_target_c {
        out.push_str(&format!("auto_fan_target_c={c}\n"));
    }
    if let Some(m) = &cfg.auto_memory {
        out.push_str(&format!("auto_memory={}\n", format_auto_memory(m)));
    }
    if let Some(m) = &cfg.target_memory {
        out.push_str(&format!("target_memory={}\n", auto_tune::format_target_memory(m)));
    }
    if cfg.chip_tune {
        out.push_str("chip_tune=on\n");
    }
    if cfg.continuous {
        out.push_str("continuous=on\n");
    }
    if let Some(o) = cfg.chip_offset_mhz.filter(|o| o.iter().any(|x| *x != 0)) {
        out.push_str(&format!("chip_offset_mhz={}\n", join_chip_offsets(&o)));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_name = format!(
        "{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("tuning.conf")
    );
    let tmp_path = path.with_file_name(tmp_name);
    let res = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(out.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
            && let Ok(dir) = std::fs::File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp_path);
        eprintln!("[nano3s] failed to write {}: {e}", path.display());
    }
}

/// Merges the given `Some` fields into the persisted tuning state and
/// writes it back. Mirrors the live `tune:` directive's own "`None` means
/// leave this field alone" semantics -- freq/voltage/power-target/
/// temp-target are only ever *set* here, never cleared (there's no
/// "unset frequency" concept); explicit disable for power-target/
/// temp-target goes through [`persist_tuning_clear_power_target`]/
/// [`persist_tuning_clear_temp_target`] instead, matching those two
/// fields' own dedicated-endpoint "`None` means explicitly off" meaning.
fn persist_tuning_set(
    pll_freq_mhz: Option<[u32; 4]>,
    voltage_mv: Option<u32>,
    power_target_w: Option<f64>,
    temp_target_c: Option<f64>,
) {
    update_tuning_conf(|cfg| {
        if pll_freq_mhz.is_some() {
            cfg.pll_freq_mhz = pll_freq_mhz;
        }
        if voltage_mv.is_some() {
            cfg.voltage_mv = voltage_mv;
        }
        if power_target_w.is_some() {
            cfg.power_target_w = power_target_w;
        }
        if temp_target_c.is_some() {
            cfg.temp_target_c = temp_target_c;
        }
    });
}

fn persist_tuning_clear_power_target() {
    update_tuning_conf(|cfg| cfg.power_target_w = None);
}

fn persist_tuning_clear_temp_target() {
    update_tuning_conf(|cfg| cfg.temp_target_c = None);
}

/// `Some(target_ths)` enables hashrate-mode autotune and resets its
/// search state to start from MED (`level=0.5`); `None` disables it,
/// leaving `autotune_level` (and the freq/voltage it last applied)
/// untouched, same "leaves things wherever they were" convention as
/// `persist_tuning_clear_temp_target`.
fn persist_autotune_hashrate_target(target_ths: Option<f64>) {
    update_tuning_conf(|cfg| {
        cfg.autotune_hashrate_target_ths = target_ths;
        if target_ths.is_some() {
            cfg.autotune_level = Some(0.5);
        }
    });
}

fn persist_auto_fan_target(c: Option<f32>) {
    update_tuning_conf(|cfg| cfg.auto_fan_target_c = c);
}

fn persist_auto_tune_profile(profile: Option<TuneChoice>) {
    update_tuning_conf(|cfg| cfg.auto_tune_profile = profile);
}

/// Stops any active per-chip tuner, zeroes per-chip clock offsets in
/// firmware and `tuning.conf`, and clears per-chip tuner UI state.
fn reset_chip_tuning_to_zero(
    auto_tuner: &mut AutoTune,
    chip_tuner: &mut Option<ChipTuner>,
    chip_offset_mhz: &mut [i16; CHIP_COUNT],
    persisted_chip_offsets: &mut [i16; CHIP_COUNT],
    persisted_tuning: &mut PersistedTuning,
    why: &str,
) {
    if let Some(mut ct) = chip_tuner.take() {
        ct.interrupt();
    }
    let zeros = [0i16; CHIP_COUNT];
    send_chip_offsets(zeros, chip_offset_mhz, why);
    *persisted_chip_offsets = zeros;
    persisted_tuning.chip_tune = false;
    auto_tuner.set_chip_status(None);
    update_tuning_conf(|cfg| {
        cfg.chip_offset_mhz = None;
        cfg.chip_tune = false;
    });
}

/// Turns the AutoTune off because a manual/aadhi control took over.
/// Hands the fan back to auto if the tuner had forced it to 100 %,
/// and clears any per-chip offsets / chip tuning state.
fn disable_auto_tune_for_manual(
    auto_tuner: &mut AutoTune,
    chip_tuner: &mut Option<ChipTuner>,
    chip_offset_mhz: &mut [i16; CHIP_COUNT],
    persisted_chip_offsets: &mut [i16; CHIP_COUNT],
    persisted_tuning: &mut PersistedTuning,
    why: &str,
) {
    if !auto_tuner.is_enabled() {
        return;
    }
    if let Some(AutoTuneCmd::Fan(t)) = auto_tuner.disable() {
        write_harness_control(t);
    }
    reset_chip_tuning_to_zero(
        auto_tuner,
        chip_tuner,
        chip_offset_mhz,
        persisted_chip_offsets,
        persisted_tuning,
        why,
    );
    persist_auto_tune_profile(None);
    auto_tuner.publish(None);
    eprintln!("[nano3s] auto-tune: disabled by {why}");
}

/// Queues an `auto_tune:<profile|off|keep>[;fan=<C>]` directive for the run
/// Format an `auto_tune:` control-file directive and choose whether per-chip
/// tuning should be updated (`false` by default whenever switching/disabling a
/// profile or target).
fn build_auto_tune_directive(
    profile: Option<Option<TuneChoice>>,
    fan_target_c: Option<f32>,
    per_chip: Option<bool>,
    continuous: Option<bool>,
) -> String {
    let mut line = auto_tune::directive_for_request(profile, fan_target_c);
    let chip_flag = match per_chip {
        Some(on) => Some(on),
        None => profile.map(|_| false),
    };
    if let Some(on) = chip_flag {
        line.push_str(if on { ";chip=on" } else { ";chip=off" });
    }
    if let Some(on) = continuous {
        line.push_str(if on { ";continuous=on" } else { ";continuous=off" });
    }
    line
}

/// Apply a parsed `auto_tune:` directive to persisted tuning config: switching
/// profiles/targets clears any previous per-chip offsets and defaults
/// `chip_tune` off unless explicitly enabled in the same directive.
fn apply_auto_tune_directive_to_conf(cfg: &mut PersistedTuning, d: &auto_tune::AutoTuneDirective) {
    match d.profile {
        Some(Some(choice)) => {
            cfg.power_target_w = None;
            cfg.temp_target_c = None;
            cfg.autotune_hashrate_target_ths = None;
            cfg.auto_tune_profile = Some(choice);
            if d.fan_target_c.is_none() {
                cfg.auto_fan_target_c = None;
            }
            if matches!(choice, TuneChoice::Profile(_)) {
                cfg.auto_memory = None;
            }
            cfg.chip_offset_mhz = None;
            cfg.chip_tune = d.chip_tune.unwrap_or(false);
        }
        Some(None) => {
            cfg.auto_tune_profile = None;
            cfg.chip_tune = false;
            cfg.chip_offset_mhz = None;
        }
        None => {}
    }
    if let Some(c) = d.fan_target_c {
        cfg.auto_fan_target_c = Some(c);
    }
    if d.profile.is_none()
        && let Some(on) = d.chip_tune
    {
        cfg.chip_tune = on;
    }
    if let Some(on) = d.continuous {
        cfg.continuous = on;
    }
}

/// Persists and queues an `auto_tune:<choice|off|keep>[;fan=<C>][;chip=on|off]`
/// loop (`profile`: `Some(None)` = off, `None` = keep). The worker applies
/// the choice when it consumes the directive. Queued behind any other pending
/// directive (the control file is a line queue).
pub(crate) fn write_auto_tune_command(
    profile: Option<Option<TuneChoice>>,
    fan_target_c: Option<f32>,
    per_chip: Option<bool>,
    continuous: Option<bool>,
) -> std::io::Result<()> {
    let line = build_auto_tune_directive(profile, fan_target_c, per_chip, continuous);
    if let Some(body) = line.strip_prefix("auto_tune:")
        && let Ok(d) = auto_tune::parse_auto_tune_directive(body)
    {
        update_tuning_conf(|cfg| apply_auto_tune_directive_to_conf(cfg, &d));
    }
    queue_control(&line)
}

/// Queues a `chip_offset:a,b,...` directive (per-chip clock offsets, MHz)
/// and persists it. Queued behind any other pending directive.
pub(crate) fn write_chip_offset_command(offset_mhz: [i16; CHIP_COUNT]) -> std::io::Result<()> {
    update_tuning_conf(|cfg| cfg.chip_offset_mhz = Some(offset_mhz));
    queue_control(&format!("chip_offset:{}", join_chip_offsets(&offset_mhz)))
}

/// Live-apply absolute per-chip target clocks (MHz). Does not persist.
pub(crate) fn write_chip_targets_command(targets_mhz: [u32; CHIP_COUNT]) -> std::io::Result<()> {
    let body = targets_mhz
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(",");
    queue_control(&format!("chip_targets:{body}"))
}

/// Persist the currently applied per-chip clocks to tuning.conf.
pub(crate) fn write_chip_targets_save() -> std::io::Result<()> {
    queue_control("chip_targets_save")
}

/// Restore the last saved per-chip clocks and apply them live.
pub(crate) fn write_chip_targets_revert() -> std::io::Result<()> {
    queue_control("chip_targets_revert")
}

fn parse_chip_targets(s: &str) -> Option<[u32; CHIP_COUNT]> {
    let v: Vec<u32> = s
        .split(',')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<Vec<_>>>()?;
    v.try_into().ok()
}

static CHIP_TARGETS_SNAP: std::sync::Mutex<
    Option<crate::board::nano3s_chip_station::ChipTargetsResponse>,
> = std::sync::Mutex::new(None);

pub(crate) fn get_chip_targets_snapshot() -> crate::board::nano3s_chip_station::ChipTargetsResponse {
    CHIP_TARGETS_SNAP
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or(crate::board::nano3s_chip_station::ChipTargetsResponse {
            temp_limit_c: crate::board::nano3s_chip_station::TEMP_LIMIT_C,
            base_mhz: 0,
            pll_freq_commanded: [0; 4],
            voltage_mv_commanded: 0,
            dirty: false,
            power_w: None,
            efficiency_jth: None,
            temp_avg_c: 0.0,
            temp_max_c: 0.0,
            hw_rate_pct: 0.0,
            hw_count: 0,
            nonces: 0,
            chips: Vec::new(),
        })
}

/// Latest chain max temp, for refusing a clock raise at the 90 C limit.
pub(crate) fn live_tmax_c() -> Option<f64> {
    get_detail_snapshot().and_then(|d| (d.temp_max > 0.0).then_some(d.temp_max as f64))
}

fn persist_autotune_level(level: f64) {
    update_tuning_conf(|cfg| cfg.autotune_level = Some(level));
}

/// Writes a `tune:` directive to [`MUJINA_CONTROL_FILE`] for the run loop
/// to pick up on its next poll (~200ms latency). Encodes frequency,
/// voltage, power-target, and temp-target into one line so a single write
/// applies atomically. Format: `tune:f0,f1,f2,f3,v,pt,tt` -- always
/// exactly 7 comma-separated fields, empty string for any omitted value
/// (e.g. voltage-only is `tune:,,,,3704,,`, frequency-only is
/// `tune:338,358,378,398,,,`). At least one of `pll_freq_mhz`/
/// `voltage_mv`/`power_target_w`/`temp_target_c` must be `Some`, or this
/// is a no-op. `power_target_w: None`/`temp_target_c: None` leave those
/// loops untouched (do not disable them) -- use
/// `write_power_target_command(None)`/`write_temp_target_command(None)`
/// to explicitly disable.
pub(crate) fn write_tuning_command(
    pll_freq_mhz: Option<[u32; 4]>,
    voltage_mv: Option<u32>,
    power_target_w: Option<f64>,
    temp_target_c: Option<f64>,
) -> std::io::Result<()> {
    if pll_freq_mhz.is_none()
        && voltage_mv.is_none()
        && power_target_w.is_none()
        && temp_target_c.is_none()
    {
        return Ok(());
    }
    persist_tuning_set(pll_freq_mhz, voltage_mv, power_target_w, temp_target_c);
    let f = pll_freq_mhz;
    let fields = [
        f.map(|f| f[0].to_string()).unwrap_or_default(),
        f.map(|f| f[1].to_string()).unwrap_or_default(),
        f.map(|f| f[2].to_string()).unwrap_or_default(),
        f.map(|f| f[3].to_string()).unwrap_or_default(),
        voltage_mv.map(|v| v.to_string()).unwrap_or_default(),
        power_target_w.map(|w| w.to_string()).unwrap_or_default(),
        temp_target_c.map(|t| t.to_string()).unwrap_or_default(),
    ];
    queue_control(&format!("tune:{}", fields.join(",")))
}

/// Live-edits the power-target voltage loop -- see `POWER_TARGET_STEP_MV`'s
/// doc comment for the full loop design. `Some(w)` sets a new target in
/// watts, taking effect on the next check rather than waiting out the
/// normal 150s interval; `None` disables the loop (voltage stays wherever
/// it last was).
pub(crate) fn write_power_target_command(target_w: Option<f64>) -> std::io::Result<()> {
    let body = match target_w {
        Some(w) => {
            persist_tuning_set(None, None, Some(w), None);
            format!("power_target:{w}")
        }
        None => {
            persist_tuning_clear_power_target();
            "power_target:off".to_string()
        }
    };
    queue_control(&body)
}

/// Live-edits the temperature-target PLL frequency auto-throttle -- see
/// `TEMP_TARGET_DEADBAND_C`'s doc comment for the full loop design.
/// `Some(c)` sets a new target in Celsius (measured against `temp_max`,
/// the hottest chip), taking effect on the next status refresh (~15s);
/// `None` disables the loop and leaves frequency wherever it last was --
/// it does not restore the pre-throttle frequency automatically.
pub(crate) fn write_temp_target_command(target_c: Option<f64>) -> std::io::Result<()> {
    let body = match target_c {
        Some(c) => {
            persist_tuning_set(None, None, None, Some(c));
            format!("temp_target:{c}")
        }
        None => {
            persist_tuning_clear_temp_target();
            "temp_target:off".to_string()
        }
    };
    queue_control(&body)
}

/// Live-edits hashrate-mode autotune -- see `AUTOTUNE_LEVEL_STEP`'s doc
/// comment for the full search design. `Some(target_ths)` enables it
/// (taking over frequency+voltage; power-target/temp-target go idle
/// while it's active -- both auto-disabled here, and re-enabling either
/// of those disables autotune, see the match arms in `run_worker()`);
/// `None` disables it and leaves frequency/voltage wherever they last
/// were, same convention as `write_temp_target_command(None)`.
/// Only `None` (off) is still accepted by the API; the search itself is
/// retired (see `AUTOTUNE_ANCHORS`).
pub(crate) fn write_autotune_hashrate_command(target_ths: Option<f64>) -> std::io::Result<()> {
    let body = match target_ths {
        Some(t) => {
            persist_autotune_hashrate_target(Some(t));
            format!("autotune_hashrate:{t}")
        }
        None => {
            persist_autotune_hashrate_target(None);
            "autotune_hashrate:off".to_string()
        }
    };
    queue_control(&body)
}

/// Live idle/resume, for a dashboard "Pause Mining" button. Writes
/// "pause"/"resume" to `MUJINA_CONTROL_FILE`, handled by
/// `run_worker()`'s manual-pause match arms: `pause` sends
/// `nano3s_ipc_pause()` before touching the harness; `resume` calls
/// `resume_from_idle()` (re-power + settle).
pub(crate) fn write_pause_command(pause: bool) -> std::io::Result<()> {
    queue_control(if pause { "pause" } else { "resume" })
}

/// Live fan control, written to HARNESS_CONTROL_FILE (the C harness
/// process's control channel, separate from MUJINA_CONTROL_FILE which
/// run_worker() reads). `fan:` commands only touch PWM/fan state on the
/// harness side, never `power_en_set()`/`harness_apply_idle()`.
static MANUAL_FAN_DUTY: std::sync::Mutex<Option<u8>> = std::sync::Mutex::new(None);

pub(crate) fn write_fan_control_command(cmd: &str) -> std::io::Result<()> {
    std::fs::write(HARNESS_CONTROL_FILE, cmd)?;
    if let Some(ov) = auto_tune::parse_fan_control_override(cmd) {
        *MANUAL_FAN_DUTY.lock().unwrap_or_else(|e| e.into_inner()) = ov;
        store_fan_mode(ov);
    }
    Ok(())
}

/// Fan mode survives a reboot (the harness itself starts in auto). Same
/// file and format as the v5.2-based builds, so an existing setting is
/// picked up: `mode=manual\nduty=85\n` or `mode=auto\n`.
const FAN_MODE_CONF_PATH: &str = "/data/userconfig/fan_mode.conf";

fn store_fan_mode(manual: Option<u8>) {
    let body = match manual {
        Some(d) => format!("mode=manual\nduty={d}\n"),
        None => "mode=auto\n".to_string(),
    };
    if let Err(e) = atomic_write_file(std::path::Path::new(FAN_MODE_CONF_PATH), &body) {
        eprintln!("[nano3s] fan mode not saved: {e}");
    }
}

/// `Some(duty)` when the saved mode is manual.
fn load_fan_mode() -> Option<u8> {
    let text = std::fs::read_to_string(FAN_MODE_CONF_PATH).ok()?;
    let (mut manual, mut duty) = (false, None);
    for line in text.lines() {
        match line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
            Some(("mode", v)) => manual = v == "manual",
            Some(("duty", v)) => duty = v.parse::<u8>().ok().filter(|d| *d <= 100),
            _ => {}
        }
    }
    if manual { duty } else { None }
}

fn sync_manual_fan_with_tuner(auto_tuner: &mut auto_tune::AutoTune) {
    let cur_manual_fan = *MANUAL_FAN_DUTY.lock().unwrap_or_else(|e| e.into_inner());
    if cur_manual_fan != auto_tuner.manual_fan() {
        let cmd = auto_tuner.set_manual_fan(cur_manual_fan);
        if cur_manual_fan.is_none() {
            auto_tuner.seed_fan_duty(read_fan_status().and_then(|f| f.percent));
        }
        if let Some(AutoTuneCmd::FanManual(d)) = cmd {
            write_harness_control(&format!("fan:manual,{d}"));
        }
        auto_tuner.publish(None);
        eprintln!(
            "[nano3s] auto-tune: manual fan override {}",
            match cur_manual_fan {
                Some(d) => format!("on ({d}%) -- pausing auto-tune fan loop"),
                None => "off -- resuming auto-tune fan loop".to_string(),
            }
        );
    }
}

/// Path the C harness persists the fan curve to (`fan_curve_save()` in
/// `mujina_test_harness.c`) -- sole writer is the harness itself, not
/// this process; [`read_fan_curve`] only reads it back for display.
const FAN_CURVE_CONF_PATH: &str = "/data/userconfig/fan_curve.conf";

/// Writes a `fancurve:t1:d1,t2:d2,...` directive to `HARNESS_CONTROL_FILE`.
/// The harness validates, sorts by temp, applies live, and persists to
/// [`FAN_CURVE_CONF_PATH`] -- this function itself does no validation
/// beyond formatting; range/count checks happen in the API handler.
pub(crate) fn write_fan_curve_command(points: &[(f64, f64)]) -> std::io::Result<()> {
    let body = points
        .iter()
        .map(|(t, d)| format!("{t}:{d}"))
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(HARNESS_CONTROL_FILE, format!("fancurve:{body}"))
}

/// Reads the currently persisted fan curve directly from
/// [`FAN_CURVE_CONF_PATH`] -- the same file the harness writes, so this
/// always reflects the harness's actual live-applied curve, not a
/// separately-tracked copy. Empty if the harness hasn't run yet (it seeds
/// this file with its own built-in default on first startup, so in
/// practice it's only ever empty before the harness's very first boot).
pub(crate) fn read_fan_curve() -> Vec<(f64, f64)> {
    let Ok(contents) = std::fs::read_to_string(FAN_CURVE_CONF_PATH) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter_map(|line| {
            let (t, d) = line.split_once(',')?;
            Some((t.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?))
        })
        .collect()
}

/// Appends one directive line. The control file used to be single-slot
/// (`fs::write`), so two writes inside one 200 ms poll lost the first: a
/// mode change followed by a fan/PSU/target write never applied (test.11
/// BUG A). Writers now append and the reader takes every line, in order.
fn queue_control(line: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let line = line.trim();
    if line.is_empty() {
        return Ok(());
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(MUJINA_CONTROL_FILE)?;
    f.write_all(format!("{line}\n").as_bytes())
}

/// Lines taken from the control file but not yet handled.
static CONTROL_QUEUE: Mutex<std::collections::VecDeque<String>> = Mutex::new(std::collections::VecDeque::new());

/// Returns the next directive ("pause"/"resume"/"tune:..."/...), or None.
/// The file is renamed before it is read, so a line appended meanwhile
/// lands in a fresh file instead of being truncated away.
fn read_and_clear_control_file() -> Option<String> {
    let mut q = CONTROL_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        let taking = format!("{MUJINA_CONTROL_FILE}.taking");
        if std::fs::rename(MUJINA_CONTROL_FILE, &taking).is_ok() {
            let contents = std::fs::read_to_string(&taking).unwrap_or_default();
            let _ = std::fs::remove_file(&taking);
            q.extend(split_control_lines(&contents));
        }
    }
    q.pop_front()
}

fn split_control_lines(contents: &str) -> Vec<String> {
    contents.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// Status LED strip driven via the `/dev/ws2812` char device (see
/// `NANO3S_GPIO_MAP.md`'s I2S-WS2812 entry). Wire format confirmed by
/// direct hardware test (not from any vendor source): one `write()` of
/// exactly `WS2812_LED_COUNT * 3` bytes, 3 bytes per LED in
/// green,red,blue order. Physical LED index 0 is the rightmost LED as
/// viewed from the front of the board; index `WS2812_LED_COUNT - 1` is
/// leftmost -- irrelevant here since every state below lights the whole
/// strip one uniform color.
const WS2812_DEV_PATH: &str = "/dev/ws2812";
const WS2812_LED_COUNT: usize = 9;

/// Status colors, deliberately dim (out of 255 per channel) since this is
/// a close-range status indicator, not a display.
mod led_color {
    pub const INITIALIZING: (u8, u8, u8) = (0, 0, 40); // dim blue
    pub const HASHING: (u8, u8, u8) = (0, 40, 0); // dim green
    pub const IDLE: (u8, u8, u8) = (40, 25, 0); // dim amber
    pub const FAULT: (u8, u8, u8) = (60, 0, 0); // dim red
}

struct Ws2812Strip {
    file: Option<std::fs::File>,
    last: Option<[(u8, u8, u8); WS2812_LED_COUNT]>,
}

impl Ws2812Strip {
    fn open() -> Self {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(WS2812_DEV_PATH)
            .map_err(|e| eprintln!("[nano3s] failed to open {WS2812_DEV_PATH}: {e}"))
            .ok();
        Self { file, last: None }
    }

    /// Sets each LED individually. No-op (no write issued) if this is the
    /// same set of colors already applied.
    fn set(&mut self, colors: [(u8, u8, u8); WS2812_LED_COUNT]) {
        if self.last == Some(colors) {
            return;
        }
        if let Some(file) = self.file.as_mut() {
            use std::io::Write;
            let mut buf = [0u8; WS2812_LED_COUNT * 3];
            for (chunk, (r, g, b)) in buf.chunks_exact_mut(3).zip(colors.iter()) {
                chunk.copy_from_slice(&[*g, *r, *b]);
            }
            if let Err(e) = file.write_all(&buf) {
                eprintln!("[nano3s] failed to write {WS2812_DEV_PATH}: {e}");
            }
        }
        self.last = Some(colors);
    }

    /// Sets every LED to the same color.
    fn set_all(&mut self, rgb: (u8, u8, u8)) {
        self.set([rgb; WS2812_LED_COUNT]);
    }

    fn off(&mut self) {
        self.set_all((0, 0, 0));
    }
}

/// Manual LED override, written via `PATCH /api/v0/boards/{name}/led`
/// (see [`write_led_command`]) and read every ~200ms tick by
/// `run_worker()`. `Auto` (the default) means "no override -- show
/// automatic status color" (`led_color`); the other effects hand the
/// whole strip to the `/led` dashboard page until switched back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LedEffect {
    Auto,
    Off,
    Solid,
    /// Full hue cycle spread evenly across the strip, rotating.
    Rainbow,
    /// Whole strip one color, that color's hue slowly rotating (unlike
    /// Rainbow, every LED always matches).
    Colorloop,
    /// `color` at `brightness`, sinusoidally pulsing.
    Breathe,
    /// `color` at `brightness`, hard on/off toggle.
    Blink,
    /// WLED "Theater Chase": every 3rd LED lit in `color`, the pattern
    /// shifting by one LED per step.
    Chase,
    /// Rainbow comet chase: bright head with a decaying multi-color tail
    /// sweeping back and forth across the full rainbow spectrum.
    ChaseRainbow,
    /// Single lit LED (with a soft decaying tail) bouncing end to end
    /// ("Larson scanner"/Cylon eye), in `color`.
    Scanner,
    /// Random LEDs flash to full brightness in `color`, then decay.
    Twinkle,
    /// Warm flicker (WLED "Fire Flicker"): every LED independently
    /// jitters brightness and hue within a red/orange/amber range.
    /// Ignores `color` -- always warm.
    FireFlicker,
    /// Stratum share pulse -- whole strip flashes brilliantly on accepted share, then decays to idle glow.
    SharePulse,
    /// Stratum share wave -- outward ripple radiates symmetrically from center LED on accepted share.
    ShareWave,
    /// Spooky festive sparkle across Pumpkin Orange, Slime Green, and Witch Purple.
    Halloween,
    /// Holiday shimmer alternating Yuletide Red and Pine Green.
    Christmas,
    /// Tri-color Red, White, and Blue shimmering wave across the strip.
    Patriotic,
}

impl LedEffect {
    fn as_str(self) -> &'static str {
        match self {
            LedEffect::Auto => "auto",
            LedEffect::Off => "off",
            LedEffect::Solid => "solid",
            LedEffect::Rainbow => "rainbow",
            LedEffect::Colorloop => "colorloop",
            LedEffect::Breathe => "breathe",
            LedEffect::Blink => "blink",
            LedEffect::Chase => "chase",
            LedEffect::ChaseRainbow => "chase_rainbow",
            LedEffect::Scanner => "scanner",
            LedEffect::Twinkle => "twinkle",
            LedEffect::FireFlicker => "fire_flicker",
            LedEffect::SharePulse => "share_pulse",
            LedEffect::ShareWave => "share_wave",
            LedEffect::Halloween => "halloween",
            LedEffect::Christmas => "christmas",
            LedEffect::Patriotic => "patriotic",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(LedEffect::Auto),
            "off" => Ok(LedEffect::Off),
            "solid" => Ok(LedEffect::Solid),
            "rainbow" => Ok(LedEffect::Rainbow),
            "colorloop" => Ok(LedEffect::Colorloop),
            "breathe" => Ok(LedEffect::Breathe),
            "blink" => Ok(LedEffect::Blink),
            "chase" => Ok(LedEffect::Chase),
            "chase_rainbow" => Ok(LedEffect::ChaseRainbow),
            "scanner" => Ok(LedEffect::Scanner),
            "twinkle" => Ok(LedEffect::Twinkle),
            "fire_flicker" => Ok(LedEffect::FireFlicker),
            "share_pulse" => Ok(LedEffect::SharePulse),
            "share_wave" => Ok(LedEffect::ShareWave),
            "halloween" => Ok(LedEffect::Halloween),
            "christmas" => Ok(LedEffect::Christmas),
            "patriotic" => Ok(LedEffect::Patriotic),
            other => Err(format!(
                "unknown LED effect '{other}' (want auto/off/solid/rainbow/colorloop/breathe/blink/chase/chase_rainbow/scanner/twinkle/fire_flicker/share_pulse/share_wave/halloween/christmas/patriotic)"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LedOverrideState {
    effect: LedEffect,
    color: (u8, u8, u8),
    brightness: u8,
    speed: u8,
}

impl Default for LedOverrideState {
    fn default() -> Self {
        Self {
            effect: LedEffect::Auto,
            color: (255, 0, 0),
            brightness: 128,
            speed: 128,
        }
    }
}

/// Non-volatile configuration path for status LED strip settings.
/// Survives reboots, same pattern as [`PSU_CONF_PATH`] and [`TUNING_CONF_PATH`].
const LED_CONF_PATH: &str = "/data/userconfig/led.conf";

fn load_led_conf() -> LedOverrideState {
    load_led_conf_from(std::path::Path::new(LED_CONF_PATH))
}

fn load_led_conf_from(path: &std::path::Path) -> LedOverrideState {
    let mut state = LedOverrideState::default();
    let Ok(contents) = std::fs::read_to_string(path) else {
        return state;
    };
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "effect" => {
                if let Ok(eff) = LedEffect::parse(value) {
                    state.effect = eff;
                }
            }
            "color" => {
                if let Ok(col) = parse_hex_color(value) {
                    state.color = col;
                }
            }
            "brightness" => {
                if let Ok(b) = value.parse::<u8>() {
                    state.brightness = b;
                }
            }
            "speed" => {
                if let Ok(s) = value.parse::<u8>() {
                    state.speed = s;
                }
            }
            _ => {}
        }
    }
    state
}

fn write_led_conf(state: &LedOverrideState) {
    write_led_conf_to(std::path::Path::new(LED_CONF_PATH), state);
}

fn write_led_conf_to(path: &std::path::Path, state: &LedOverrideState) {
    let out = format!(
        "effect={}\ncolor=#{:02x}{:02x}{:02x}\nbrightness={}\nspeed={}\n",
        state.effect.as_str(),
        state.color.0,
        state.color.1,
        state.color.2,
        state.brightness,
        state.speed
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_path = format!("{}.tmp", path.display());
    if let Err(e) = std::fs::write(&tmp_path, &out) {
        eprintln!("[nano3s] failed to write {tmp_path}: {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        eprintln!("[nano3s] failed to rename {tmp_path} to {}: {e}", path.display());
    }
}

/// Global manual LED state, shared between the API handler (async, in the
/// axum server task) and `run_worker()`'s own OS thread. Initialized from
/// [`LED_CONF_PATH`] (defaults to `Auto` if file is missing/unconfigured).
static LED_OVERRIDE: std::sync::LazyLock<std::sync::Mutex<LedOverrideState>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(load_led_conf()));

fn parse_hex_color(s: &str) -> Result<(u8, u8, u8), String> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return Err(format!("invalid color '{s}' (want #RRGGBB)"));
    }
    let byte = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| format!("invalid color '{s}' (want #RRGGBB)"));
    Ok((byte(0)?, byte(2)?, byte(4)?))
}

/// Live-edits the WS2812 status strip's manual override, no reboot
/// required. See [`crate::api_client::types::BoardLedRequest`] for field
/// semantics. Any argument left `None` keeps that field's current value.
/// Returns an error string (for the handler to turn into a 400) on an
/// unknown effect name or malformed color. Persists changes to [`LED_CONF_PATH`].
pub(crate) fn write_led_command(effect: Option<String>, color: Option<String>, brightness: Option<u8>, speed: Option<u8>) -> Result<(), String> {
    let mut state = LED_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = effect {
        state.effect = LedEffect::parse(&e)?;
    }
    if let Some(c) = color {
        state.color = parse_hex_color(&c)?;
    }
    if let Some(b) = brightness {
        state.brightness = b;
    }
    if let Some(s) = speed {
        state.speed = s;
    }
    write_led_conf(&state);
    Ok(())
}

/// Current commanded LED state, for `GET /api/v0/boards/{name}/led`.
pub(crate) fn get_led_state() -> crate::api_client::types::BoardLedState {
    let state = *LED_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
    crate::api_client::types::BoardLedState {
        effect: state.effect.as_str().to_string(),
        color: format!("#{:02x}{:02x}{:02x}", state.color.0, state.color.1, state.color.2),
        brightness: state.brightness,
        speed: state.speed,
    }
}

/// Non-volatile configuration path for LCD display visual theme.
const THEME_CONF_PATH: &str = "/data/userconfig/theme.conf";
const UI_THEME_TMP_PATH: &str = "/tmp/ui_theme";
const FB_PAGE_PATH: &str = "/tmp/fb_page";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiTheme {
    Cyberpunk,
    Minimal,
    Parasite,
}

impl UiTheme {
    fn as_str(self) -> &'static str {
        match self {
            UiTheme::Cyberpunk => "cyberpunk",
            UiTheme::Minimal => "minimal",
            UiTheme::Parasite => "parasite",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s.trim() {
            "cyberpunk" => Ok(UiTheme::Cyberpunk),
            "minimal" | "apple" => Ok(UiTheme::Minimal),
            "parasite" => Ok(UiTheme::Parasite),
            other => Err(format!("unknown UI theme '{other}' (want cyberpunk/minimal/parasite)")),
        }
    }
}

pub(crate) enum DisplayError {
    BadRequest(String),
    Io(String),
}

fn atomic_write_file(path: &std::path::Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_path = format!("{}.tmp", path.display());
    let mut f = std::fs::File::create(&tmp_path)
        .map_err(|e| format!("failed to create {tmp_path}: {e}"))?;
    if let Err(e) = std::io::Write::write_all(&mut f, content.as_bytes()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to write {tmp_path}: {e}"));
    }
    if let Err(e) = f.sync_all() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("failed to sync {tmp_path}: {e}"));
    }
    drop(f);
    std::fs::rename(&tmp_path, path)
        .map_err(|e| format!("failed to rename {tmp_path} to {}: {e}", path.display()))
}

fn load_ui_theme() -> UiTheme {
    let theme = std::fs::read_to_string(THEME_CONF_PATH)
        .ok()
        .and_then(|raw| {
            for line in raw.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    if k.trim() == "theme" {
                        return UiTheme::parse(v).ok();
                    }
                } else if let Ok(t) = UiTheme::parse(line) {
                    return Some(t);
                }
            }
            None
        })
        .unwrap_or(UiTheme::Cyberpunk);
    if let Err(e) = atomic_write_file(
        std::path::Path::new(UI_THEME_TMP_PATH),
        &format!("{}\n", theme.as_str()),
    ) {
        eprintln!("[nano3s] {e}");
    }
    theme
}

static UI_THEME: std::sync::LazyLock<std::sync::Mutex<UiTheme>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(load_ui_theme()));

const DISPLAY_PAGE_CONF_PATH: &str = "/data/userconfig/display_page.conf";

/// Puts the saved page back into /tmp/fb_page at startup. An unknown saved
/// page (e.g. `chippy` from an older build) falls back to the default
/// mujina-logo screen.
fn restore_display_page() {
    let Ok(text) = std::fs::read_to_string(DISPLAY_PAGE_CONF_PATH) else { return };
    let saved = text
        .lines()
        .find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == "page").map(|(_, v)| v.trim().to_string()))
        .unwrap_or_default();
    let page = page_alias(&saved);
    let page = if is_valid_page(page) { page } else { "mujina-logo" };
    match atomic_write_file(std::path::Path::new(FB_PAGE_PATH), &format!("{page}\n")) {
        Ok(()) => eprintln!("[nano3s] display: restored page {page}"),
        Err(e) => eprintln!("[nano3s] display page not restored: {e}"),
    }
}

fn is_valid_page(p: &str) -> bool {
    matches!(
        p.trim(),
        "mujina-logo" | "nano3s" | "nano3s-tuner" | "ip" | "parasite-logo" | "plasma" | "pizza" | "wifi-setup" | "doom" | "custom"
            | "off"
    )
}

/// Retired page names map to the default screen: `karpuz` (the .12
/// animation, parked off this build) and `ixlogo` (the IX Tech logo it
/// replaced). A saved choice or an old dashboard asking for either gets
/// mujina-logo instead of an error or a blank panel.
fn page_alias(p: &str) -> &str {
    match p.trim() {
        "karpuz" | "ixlogo" => "mujina-logo",
        other => other,
    }
}

pub(crate) fn write_display_command(
    theme: Option<String>,
    page: Option<String>,
) -> Result<crate::api_client::types::DisplayState, DisplayError> {
    let mut current = UI_THEME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t_str) = theme {
        let parsed = UiTheme::parse(&t_str).map_err(DisplayError::BadRequest)?;
        atomic_write_file(
            std::path::Path::new(THEME_CONF_PATH),
            &format!("theme={}\n", parsed.as_str()),
        )
        .map_err(DisplayError::Io)?;
        atomic_write_file(
            std::path::Path::new(UI_THEME_TMP_PATH),
            &format!("{}\n", parsed.as_str()),
        )
        .map_err(DisplayError::Io)?;
        *current = parsed;
        if parsed != UiTheme::Parasite {
            let cur_page = std::fs::read_to_string(FB_PAGE_PATH).unwrap_or_default();
            if cur_page.trim() == "parasite-logo" {
                atomic_write_file(std::path::Path::new(FB_PAGE_PATH), "mujina-logo\n")
                    .map_err(DisplayError::Io)?;
            }
        }
    }
    if let Some(p_str) = page {
        let p = page_alias(&p_str);
        if !is_valid_page(p) {
            return Err(DisplayError::BadRequest(format!("unknown display page '{p}'")));
        }
        atomic_write_file(std::path::Path::new(FB_PAGE_PATH), &format!("{p}\n"))
            .map_err(DisplayError::Io)?;
        // /tmp/fb_page is tmpfs; keep the user's choice for the next boot.
        if let Err(e) = atomic_write_file(std::path::Path::new(DISPLAY_PAGE_CONF_PATH), &format!("page={p}\n")) {
            eprintln!("[nano3s] display page not saved: {e}");
        }
    }
    let active_page = std::fs::read_to_string(FB_PAGE_PATH)
        .unwrap_or_else(|_| "mujina-logo".to_string())
        .trim()
        .to_string();
    Ok(crate::api_client::types::DisplayState {
        theme: current.as_str().to_string(),
        page: if active_page.is_empty() { "mujina-logo".to_string() } else { active_page },
        custom: Some(crate::board::nano3s_display_image::info()),
        overlay: Some(crate::board::nano3s_display_image::Overlay::load()),
    })
}

/// Night mode's view of the board: the screen page through
/// [`write_display_command`] (so it is saved for the next boot), the lights
/// through [`write_led_command`], and [`super::nano3s_night::NIGHT_CONF_PATH`].
struct BoardNight;

impl super::nano3s_night::NightIo for BoardNight {
    fn page(&self) -> String {
        std::fs::read_to_string(FB_PAGE_PATH).unwrap_or_default().trim().to_string()
    }
    fn set_page(&mut self, page: &str) -> Result<(), String> {
        write_display_command(None, Some(page.to_string())).map(|_| ()).map_err(|e| match e {
            DisplayError::BadRequest(m) | DisplayError::Io(m) => m,
        })
    }
    fn effect(&self) -> String {
        get_led_state().effect
    }
    fn set_effect(&mut self, effect: &str) -> Result<(), String> {
        write_led_command(Some(effect.to_string()), None, None, None)
    }
    fn load(&self) -> Option<String> {
        std::fs::read_to_string(super::nano3s_night::NIGHT_CONF_PATH).ok()
    }
    fn store(&mut self, conf: &str) -> Result<(), String> {
        atomic_write_file(std::path::Path::new(super::nano3s_night::NIGHT_CONF_PATH), conf)
    }
    fn clear(&mut self) {
        let _ = std::fs::remove_file(super::nano3s_night::NIGHT_CONF_PATH);
    }
}

static NIGHT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Night mode now (`GET /api/v0/night`).
pub(crate) fn get_night() -> super::nano3s_night::NightState {
    let _g = NIGHT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    super::nano3s_night::state(&BoardNight)
}

/// Turns night mode on or off (`PATCH /api/v0/night`).
pub(crate) fn set_night(on: bool) -> Result<super::nano3s_night::NightState, String> {
    let _g = NIGHT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    super::nano3s_night::set(&mut BoardNight, on)
}

pub(crate) fn get_display_state() -> crate::api_client::types::DisplayState {
    let current = *UI_THEME.lock().unwrap_or_else(|e| e.into_inner());
    let active_page = std::fs::read_to_string(FB_PAGE_PATH)
        .unwrap_or_else(|_| "mujina-logo".to_string())
        .trim()
        .to_string();
    crate::api_client::types::DisplayState {
        theme: current.as_str().to_string(),
        page: if active_page.is_empty() { "mujina-logo".to_string() } else { active_page },
        custom: Some(crate::board::nano3s_display_image::info()),
        overlay: Some(crate::board::nano3s_display_image::Overlay::load()),
    }
}

/// Standard HSV -> RGB conversion. `h` in degrees (any range, wrapped
/// mod 360); `s`/`v` in `[0,1]`.
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (((r1 + m) * 255.0).round() as u8, ((g1 + m) * 255.0).round() as u8, ((b1 + m) * 255.0).round() as u8)
}

/// Degrees the rainbow-chase phase advances per ~200ms tick at
/// `speed=255` -- one full 9-LED hue spacing per tick. `speed=0` freezes
/// the pattern (step is 0).
fn rainbow_step_deg(speed: u8) -> f32 {
    (speed as f32 / 255.0) * (360.0 / WS2812_LED_COUNT as f32)
}

/// Renders one frame of the rainbow-chase effect: a full hue cycle spread
/// evenly across the strip at the given phase (degrees; the caller owns
/// and advances this each tick by [`rainbow_step_deg`], wrapping happens
/// naturally via `hsv_to_rgb`'s `rem_euclid`). `brightness` (0-255)
/// scales value (HSV `v`), not saturation, so colors stay fully
/// saturated while dimming.
fn rainbow_frame(phase_deg: f32, brightness: u8) -> [(u8, u8, u8); WS2812_LED_COUNT] {
    let v = brightness as f32 / 255.0;
    let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
    for (i, c) in colors.iter_mut().enumerate() {
        let hue = phase_deg + i as f32 * (360.0 / WS2812_LED_COUNT as f32);
        *c = hsv_to_rgb(hue, 1.0, v);
    }
    colors
}

/// Scales an (r,g,b) color by a `[0,1]` level (clamped), for effects that
/// dim/pulse a fixed user color rather than working in HSV.
fn scale_color(rgb: (u8, u8, u8), level: f32) -> (u8, u8, u8) {
    let level = level.clamp(0.0, 1.0);
    ((rgb.0 as f32 * level).round() as u8, (rgb.1 as f32 * level).round() as u8, (rgb.2 as f32 * level).round() as u8)
}

/// Tiny xorshift32 PRNG for Twinkle/FireFlicker's per-pixel randomness --
/// not worth pulling in the `rand` crate for a couple of sparkle rolls
/// per tick. Not cryptographic, doesn't need to be.
fn xorshift32(state: &mut u32) -> u32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    x
}

fn rand_unit(state: &mut u32) -> f32 {
    (xorshift32(state) as f32) / (u32::MAX as f32)
}

/// Per-tick animation memory for effects that need more than the single
/// [`LedOverrideState`] snapshot: phase accumulators, per-pixel decay,
/// PRNG state. Owned by `run_worker()`'s thread. Auto/Off/Solid are
/// simple enough to render directly in `run_worker()` and don't use
/// this; every other [`LedEffect`] goes through [`AnimState::frame`].
struct AnimState {
    effect: LedEffect,
    phase_deg: f32,
    chase_pos: f32,
    scanner_pos: f32,
    scanner_dir: f32,
    blink_on: bool,
    blink_accum: f32,
    twinkle: [f32; WS2812_LED_COUNT],
    fire: [f32; WS2812_LED_COUNT],
    share_pulse_decay: f32,
    share_wave_pos: f32,
    holiday_phase: f32,
    halloween_twinkle: [f32; WS2812_LED_COUNT],
    halloween_color_idx: [u8; WS2812_LED_COUNT],
    rng: u32,
}

impl AnimState {
    fn new() -> Self {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0).max(1);
        Self {
            effect: LedEffect::Auto,
            phase_deg: 0.0,
            chase_pos: 0.0,
            scanner_pos: 0.0,
            scanner_dir: 1.0,
            blink_on: true,
            blink_accum: 0.0,
            twinkle: [0.0; WS2812_LED_COUNT],
            fire: [0.6; WS2812_LED_COUNT],
            share_pulse_decay: 0.0,
            share_wave_pos: -1.0,
            holiday_phase: 0.0,
            halloween_twinkle: [0.0; WS2812_LED_COUNT],
            halloween_color_idx: [0; WS2812_LED_COUNT],
            rng: seed,
        }
    }

    /// Triggered whenever an accepted share is submitted.
    fn on_share(&mut self) {
        self.share_pulse_decay = 1.0;
        self.share_wave_pos = 0.0;
    }

    /// Resets phase/decay memory when the commanded effect changes, so
    /// e.g. Scanner doesn't resume mid-sweep after time spent on Solid.
    fn sync_effect(&mut self, effect: LedEffect) {
        if self.effect != effect {
            self.effect = effect;
            self.phase_deg = 0.0;
            self.chase_pos = 0.0;
            self.scanner_pos = 0.0;
            self.scanner_dir = 1.0;
            self.blink_on = true;
            self.blink_accum = 0.0;
            self.twinkle = [0.0; WS2812_LED_COUNT];
            self.share_pulse_decay = 0.0;
            self.share_wave_pos = -1.0;
            self.holiday_phase = 0.0;
            self.halloween_twinkle = [0.0; WS2812_LED_COUNT];
            self.halloween_color_idx = [0; WS2812_LED_COUNT];
        }
    }

    /// Advances `scanner_pos` by one ~200ms tick and bounces `scanner_dir`
    /// cleanly at both ends (`0..=WS2812_LED_COUNT - 1`).
    fn advance_scanner(&mut self, speed_frac: f32) {
        let span = (WS2812_LED_COUNT - 1) as f32;
        if self.scanner_pos >= span && self.scanner_dir > 0.0 {
            self.scanner_dir = -1.0;
        } else if self.scanner_pos <= 0.0 && self.scanner_dir < 0.0 {
            self.scanner_dir = 1.0;
        }
        self.scanner_pos = (self.scanner_pos + self.scanner_dir * (0.4 + speed_frac * 1.2)).clamp(0.0, span);
    }

    /// Computes the directional comet intensity multiplier (`0.0..=1.0`) for
    /// pixel `idx` given `head`, `dir`, and trailing tail weights.
    fn comet_level(idx: i32, head: i32, dir: i32, tails: &[f32]) -> f32 {
        if idx == head {
            return 1.0;
        }
        for (step, &weight) in tails.iter().enumerate() {
            if idx == head - (step as i32 + 1) * dir {
                return weight;
            }
        }
        0.0
    }

    /// Renders one frame for `ov.effect` and advances this state by one
    /// ~200ms tick. Must be preceded by [`Self::sync_effect`] in the same
    /// tick. Panics-free fallback (all-off) for Auto/Off/Solid, which
    /// `run_worker()` never actually routes here.
    fn frame(&mut self, ov: LedOverrideState) -> [(u8, u8, u8); WS2812_LED_COUNT] {
        let v = ov.brightness as f32 / 255.0;
        let speed_frac = ov.speed as f32 / 255.0;
        match ov.effect {
            LedEffect::Rainbow => {
                self.phase_deg += rainbow_step_deg(ov.speed);
                rainbow_frame(self.phase_deg, ov.brightness)
            }
            LedEffect::Colorloop => {
                self.phase_deg = (self.phase_deg + speed_frac * 6.0) % 360.0;
                [hsv_to_rgb(self.phase_deg, 1.0, v); WS2812_LED_COUNT]
            }
            LedEffect::Breathe => {
                self.phase_deg = (self.phase_deg + speed_frac * 12.0) % 360.0;
                // Floor at 8% so the color never fully vanishes into a
                // dead-looking black between breaths.
                let level = 0.08 + 0.92 * (0.5 - 0.5 * self.phase_deg.to_radians().cos());
                [scale_color(ov.color, v * level); WS2812_LED_COUNT]
            }
            LedEffect::Blink => {
                self.blink_accum += 4.0 + speed_frac * 40.0;
                if self.blink_accum >= 100.0 {
                    self.blink_accum = 0.0;
                    self.blink_on = !self.blink_on;
                }
                let level = if self.blink_on { v } else { 0.0 };
                [scale_color(ov.color, level); WS2812_LED_COUNT]
            }
            LedEffect::Chase => {
                self.chase_pos = (self.chase_pos + 0.2 + speed_frac * 2.0) % WS2812_LED_COUNT as f32;
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                let pos = self.chase_pos as i32;
                for (i, c) in colors.iter_mut().enumerate() {
                    if (i as i32 - pos).rem_euclid(3) == 0 {
                        *c = scale_color(ov.color, v);
                    }
                }
                colors
            }
            LedEffect::ChaseRainbow => {
                let head = self.scanner_pos.round() as i32;
                let dir = self.scanner_dir as i32;
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for (i, c) in colors.iter_mut().enumerate() {
                    let level = Self::comet_level(i as i32, head, dir, &[0.55, 0.25, 0.08]);
                    if level > 0.0 {
                        let hue = self.phase_deg + i as f32 * (360.0 / WS2812_LED_COUNT as f32);
                        *c = hsv_to_rgb(hue, 1.0, v * level);
                    }
                }
                self.advance_scanner(speed_frac);
                self.phase_deg = (self.phase_deg + 2.0 + speed_frac * 8.0) % 360.0;
                colors
            }
            LedEffect::Scanner => {
                let head = self.scanner_pos.round() as i32;
                let dir = self.scanner_dir as i32;

                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for (i, c) in colors.iter_mut().enumerate() {
                    let level = Self::comet_level(i as i32, head, dir, &[0.45, 0.18]);
                    *c = if level > 0.0 {
                        scale_color(ov.color, v * level)
                    } else {
                        (0, 0, 0)
                    };
                }

                self.advance_scanner(speed_frac);
                colors
            }
            LedEffect::Twinkle => {
                // Spawn chance per LED per tick scales with speed; each
                // spark decays geometrically toward 0.
                let spawn_chance = 0.02 + speed_frac * 0.2;
                for t in self.twinkle.iter_mut() {
                    if *t <= 0.01 && rand_unit(&mut self.rng) < spawn_chance {
                        *t = 1.0;
                    } else {
                        *t *= 0.80;
                    }
                }
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for (i, c) in colors.iter_mut().enumerate() {
                    *c = scale_color(ov.color, v * self.twinkle[i]);
                }
                colors
            }
            LedEffect::FireFlicker => {
                // Always warm (deep red -> orange -> amber), ignoring
                // `ov.color` entirely -- `color` persists across effect
                // switches (see write_led_command()'s "unset keeps
                // current value" semantics), so a fixed-hue interpretation
                // of it here would inherit whatever was last picked for a
                // *different* effect (e.g. white from Twinkle), which
                // isn't fire-colored at all.
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for (i, c) in colors.iter_mut().enumerate() {
                    let jitter = 0.55 + rand_unit(&mut self.rng) * 0.45;
                    self.fire[i] = self.fire[i] * 0.5 + jitter * 0.5;
                    let hue = 8.0 + rand_unit(&mut self.rng) * 22.0;
                    *c = hsv_to_rgb(hue, 1.0, v * self.fire[i]);
                }
                colors
            }
            LedEffect::SharePulse => {
                let pulse = self.share_pulse_decay;
                self.share_pulse_decay = (self.share_pulse_decay - (0.08 + speed_frac * 0.16)).max(0.0);
                let level = (0.08 + 0.92 * pulse).clamp(0.0, 1.0);
                [scale_color(ov.color, v * level); WS2812_LED_COUNT]
            }
            LedEffect::ShareWave => {
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                if self.share_wave_pos >= 0.0 {
                    for (i, c) in colors.iter_mut().enumerate() {
                        let dist = (i as f32 - 4.0).abs();
                        let delta = (dist - self.share_wave_pos).abs();
                        let boost = if delta < 0.85 {
                            1.0 - delta / 0.85
                        } else {
                            0.0
                        };
                        let level = (0.08 + 0.92 * boost).clamp(0.0, 1.0);
                        *c = scale_color(ov.color, v * level);
                    }
                    self.share_wave_pos += 0.35 + speed_frac * 0.65;
                    if self.share_wave_pos > 4.5 {
                        self.share_wave_pos = -1.0;
                    }
                } else {
                    colors = [scale_color(ov.color, v * 0.08); WS2812_LED_COUNT];
                }
                colors
            }
            LedEffect::Halloween => {
                const PALETTE: [(u8, u8, u8); 3] = [
                    (255, 60, 0),   // Stark vibrant Pumpkin Orange
                    (0, 255, 0),    // Stark vibrant Slime Green
                    (170, 0, 255),  // Stark intense Witch Purple
                ];
                let spawn_chance = 0.03 + speed_frac * 0.25;
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for i in 0..WS2812_LED_COUNT {
                    if self.halloween_twinkle[i] <= 0.02 && rand_unit(&mut self.rng) < spawn_chance {
                        self.halloween_twinkle[i] = 1.0;
                        self.halloween_color_idx[i] = (xorshift32(&mut self.rng) % 3) as u8;
                    } else {
                        self.halloween_twinkle[i] *= 0.82;
                    }
                    let color = PALETTE[self.halloween_color_idx[i] as usize % 3];
                    let level = (0.05 + 0.95 * self.halloween_twinkle[i]).clamp(0.0, 1.0);
                    colors[i] = scale_color(color, v * level);
                }
                colors
            }
            LedEffect::Christmas => {
                const PALETTE: [(u8, u8, u8); 4] = [
                    (255, 0, 0),     // Pure solid Crimson Red
                    (0, 255, 0),     // Pure solid Emerald Green
                    (255, 255, 255), // Pure Snow White
                    (255, 180, 0),   // Warm Holiday Gold
                ];
                let spawn_chance = 0.03 + speed_frac * 0.25;
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for i in 0..WS2812_LED_COUNT {
                    if self.halloween_twinkle[i] <= 0.02 && rand_unit(&mut self.rng) < spawn_chance {
                        self.halloween_twinkle[i] = 1.0;
                        self.halloween_color_idx[i] = (xorshift32(&mut self.rng) % 4) as u8;
                    } else {
                        self.halloween_twinkle[i] *= 0.82;
                    }
                    let color = PALETTE[self.halloween_color_idx[i] as usize % 4];
                    let level = (0.05 + 0.95 * self.halloween_twinkle[i]).clamp(0.0, 1.0);
                    colors[i] = scale_color(color, v * level);
                }
                colors
            }
            LedEffect::Patriotic => {
                const TRI_COLOR: [(u8, u8, u8); 3] = [
                    (255, 0, 0),     // Stark pure Red
                    (255, 255, 255), // Stark brilliant White
                    (0, 30, 255),    // Stark electric Blue
                ];
                self.holiday_phase = (self.holiday_phase + 0.2 + speed_frac * 0.4) % std::f32::consts::TAU;
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for i in 0..WS2812_LED_COUNT {
                    let color = TRI_COLOR[i % 3];
                    let shimmer = 0.35 + 0.65 * ((self.holiday_phase + i as f32 * 0.7).sin() * 0.5 + 0.5);
                    colors[i] = scale_color(color, v * shimmer);
                }
                colors
            }
            LedEffect::Auto | LedEffect::Off | LedEffect::Solid => [(0, 0, 0); WS2812_LED_COUNT],
        }
    }
}

/// Status file read by fb_draw (the LCD renderer). Fields with no direct
/// source here are approximated or omitted; fb_draw treats a missing key
/// as "unknown"/false rather than a wrong value.
const NANO3S_LIVE_FILE: &str = "/tmp/nano3s_live.txt";

#[allow(clippy::too_many_arguments)]
fn write_live_status(ipc_ok: bool, current_job_id: Option<u32>, shares_found: u32, is_idle: bool, st: &Nano3sStatus, power_w: f64, difficulty: f64) {
    let job_id_str = match current_job_id {
        Some(id) => format!("{id:016x}"),
        None => "-".to_string(),
    };
    let (min_t, max_t, min_idx, max_idx, temps_csv) = {
        let mut min_t = 999.0f64;
        let mut max_t = -999.0f64;
        let mut min_idx = 0usize;
        let mut max_idx = 0usize;
        let mut parts = Vec::with_capacity(12);
        let count = (st.chip_count as usize).min(12).min(NANO3S_STATUS_MAX_CHIPS);
        for i in 0..count {
            let t = st.chips[i].temp_c as f64;
            if t > 0.0 {
                if t < min_t { min_t = t; min_idx = i; }
                if t > max_t { max_t = t; max_idx = i; }
            }
            parts.push(format!("{t:.1}"));
        }
        (min_t, max_t, min_idx, max_idx, parts.join(","))
    };

    let cfg = load_tuning();
    let mode_str = match cfg.auto_tune_profile {
        Some(TuneChoice::Profile(TuneProfile::Quiet)) => "Quiet".to_string(),
        Some(TuneChoice::Profile(TuneProfile::Balanced)) => "Balanced".to_string(),
        Some(TuneChoice::Profile(TuneProfile::Efficient)) => "Efficient".to_string(),
        Some(TuneChoice::Profile(TuneProfile::MaxHash)) => "Max Hash".to_string(),
        Some(TuneChoice::Target(TuneTarget::Power(w))) => format!("Target {w:.0} W"),
        Some(TuneChoice::Target(TuneTarget::Hashrate(h))) => format!("Target {h:.2} TH/s"),
        None => "Off".to_string(),
    };
    let cont_val = if cfg.continuous { 1 } else { 0 };

    let body = format!(
        "pool_connected={ipc}\n\
         ipc_connected={ipc}\n\
         job_id={job_id_str}\n\
         shares_found={shares_found}\n\
         power_w={power_w:.1}\n\
         difficulty={difficulty:.4}\n\
         paused={paused}\n\
         asics_total={asics_total}\n\
         hashrate_ghs={ghsmm}\n\
         temp_avg={temp_avg:.1}\n\
         temp_max={temp_max:.1}\n\
         temp_min={temp_min:.1}\n\
         temp_min_chip={min_idx}\n\
         temp_max_chip={max_idx}\n\
         autotune_mode={mode_str}\n\
         autotune_continuous={cont_val}\n\
         chip_temps={temps_csv}\n\
         pll0={pll0}\n\
         pll1={pll1}\n\
         pll2={pll2}\n\
         pll3={pll3}\n\
         err_crc={err_crc}\n\
         voltage_mv={voltage_mv}\n\
         ui_theme={ui_theme}\n",
        ipc = if ipc_ok { 1 } else { 0 },
        paused = if is_idle { 1 } else { 0 },
        asics_total = st.asics_total,
        ghsmm = st.ghsmm,
        temp_avg = st.temp_avg,
        temp_max = if max_t > -900.0 { max_t } else { st.temp_max as f64 },
        temp_min = if min_t < 900.0 { min_t } else { st.temp_avg as f64 },
        min_idx = format!("C{min_idx:02}"),
        max_idx = format!("C{max_idx:02}"),
        mode_str = mode_str,
        cont_val = cont_val,
        temps_csv = temps_csv,
        pll0 = st.pll_freq[0],
        pll1 = st.pll_freq[1],
        pll2 = st.pll_freq[2],
        pll3 = st.pll_freq[3],
        err_crc = st.err_crc,
        voltage_mv = st.voltage_mv,
        ui_theme = UI_THEME.lock().unwrap_or_else(|e| e.into_inner()).as_str(),
    );
    if let Err(e) = std::fs::write(NANO3S_LIVE_FILE, body) {
        eprintln!("[nano3s] failed to write {NANO3S_LIVE_FILE}: {e}");
    }
}

/// Every rail write in the worker goes through this stepper: one 26 mV grid
/// step per `canaan::RAIL_STEP_INTERVAL`, never a jump (see that constant).
static RAIL: Mutex<Option<RailStepper>> = Mutex::new(None);

/// DC-DC VOUT readback (i2c-3 0x48 reg 0xF8), the same register the shim
/// writes. `None` if the read fails.
fn read_rail_mv() -> Option<i32> {
    i2c_read_byte(3, 0x48, 0xf8).map(canaan::decode_dcdc_code)
}

fn uptime_secs() -> f64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0)
}

/// (Re)learns the rail the stepper starts from. A fresh boot starts from
/// rtos_core's 3496 mV bring-up write (the regulator may still hold an
/// older value when minerd starts); a restart or a chain re-init reads the
/// regulator back.
fn rail_seed(read_back: bool) {
    let mv = if read_back { read_rail_mv() } else { None }.unwrap_or(canaan::RTOS_BRINGUP_MV);
    let mut g = RAIL.lock().unwrap_or_else(|e| e.into_inner());
    match g.as_mut() {
        Some(r) => r.reseed(mv),
        None => *g = Some(RailStepper::new(mv)),
    }
    eprintln!("[nano3s] rail: stepper seeded at {mv} mV");
}

/// Queues a rail target; returns 0 like the IPC call it replaces.
fn rail_request(mv: i32) -> i32 {
    // 3990 mV unless the acknowledged PSU override is on (then 4198).
    let clamped = psu::clamp_rail_mv(&psu::current(), mv);
    if clamped != mv {
        eprintln!("[nano3s] rail: request {mv} mV clamped to {clamped} mV (power input profile)");
    }
    let mv = clamped;
    let mut g = RAIL.lock().unwrap_or_else(|e| e.into_inner());
    let r = g.get_or_insert_with(|| RailStepper::new(canaan::RTOS_BRINGUP_MV));
    r.request(mv);
    0
}

/// Value the rail is heading to.
fn rail_target() -> Option<i32> {
    RAIL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| r.target())
}

/// Last confirmed applied rail. Loops must use this, not [`rail_target`].
fn rail_current() -> Option<i32> {
    RAIL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| r.current())
}

/// True while the stepper is still walking the rail up.
fn rail_rising() -> bool {
    RAIL.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|r| r.target() > r.current())
}

fn rail_idle() -> bool {
    RAIL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_none_or(|r| r.is_idle())
}

const RAIL_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Sends the next single-step rail write if one is due. Confirms or nacks
/// first so recorded state follows the applied rail.
fn rail_poll() {
    let now = std::time::Instant::now();
    {
        let mut g = RAIL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = g.as_mut() {
            if let Some(expected) = r.inflight() {
                match read_rail_mv() {
                    Some(got) if got != r.current() => {
                        if got != expected {
                            eprintln!("[nano3s] rail: confirm sync {expected} -> readback {got} mV");
                        } else {
                            eprintln!("[nano3s] rail: confirmed {got} mV");
                        }
                        r.confirm(got, now);
                    }
                    _ if r.inflight_timed_out(now, RAIL_CONFIRM_TIMEOUT) => {
                        eprintln!(
                            "[nano3s] rail: no DC-DC readback after {}s, assuming {expected} mV applied",
                            RAIL_CONFIRM_TIMEOUT.as_secs()
                        );
                        r.confirm(expected, now);
                    }
                    _ => {}
                }
            }
        }
    }
    let step = RAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|r| r.poll(now));
    if let Some(mv) = step {
        let rc = unsafe { nano3s_ipc_set_voltage_raw(mv) };
        if rc != 0 {
            eprintln!("[nano3s] rail: nano3s_ipc_set_voltage_raw({mv}) failed");
            let mut g = RAIL.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(r) = g.as_mut() {
                r.nack(now);
            }
        } else {
            eprintln!("[nano3s] rail: step -> {mv} mV (queued, waiting for confirm)");
        }
    }
}

/// Re-applies the last commanded PLL frequency, voltage, and non-zero per-chip
/// offsets after a chain re-enum (which resets chips to the ~100 MHz bring-up clock).
fn reapply_chain_tuning(
    pll_freq: [u32; 4],
    voltage_mv: Option<i32>,
    chip_offset_mhz: &[i16; CHIP_COUNT],
    why: &str,
) {
    let rc = unsafe { nano3s_ipc_set_mode(pll_freq.as_ptr(), 0) };
    if rc != 0 {
        eprintln!("[nano3s] {why}: nano3s_ipc_set_mode failed -- chain may stay at cold bring-up clock");
    }
    if let Some(mv) = voltage_mv {
        rail_seed(true);
        let rc = rail_request(mv);
        if rc != 0 {
            eprintln!("[nano3s] {why}: nano3s_ipc_set_voltage_raw failed");
        }
    }
    if chip_offset_mhz.iter().any(|o| *o != 0) {
        let rc = unsafe { nano3s_ipc_set_chip_pll_offset(chip_offset_mhz.as_ptr()) };
        if rc != 0 {
            eprintln!("[nano3s] {why}: nano3s_ipc_set_chip_pll_offset failed");
        }
    }
}

/// Re-powers the chain and waits for a settle gap (power_en HIGH to RST
/// release) before resuming rtos_core.elf, which then does its own
/// RST-deassert/re-enum sequence.
fn resume_from_idle() {
    write_harness_control("resume");
    std::thread::sleep(Duration::from_secs(5));
    let rc = unsafe { nano3s_ipc_resume() };
    if rc != 0 {
        eprintln!("[nano3s] nano3s_ipc_resume failed");
    }
}

const RECOVERY_REBOOT_MARKER: &str = "/data/userdata/nano/last_recovery_reboot";
const RECOVERY_REBOOT_MIN_INTERVAL_SECS: u64 = 3600;

fn request_recovery_reboot(reason: &str) {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    if let Ok(content) = std::fs::read_to_string(RECOVERY_REBOOT_MARKER) {
        if let Ok(last_reboot) = content.trim().parse::<u64>() {
            if now_secs > 0 && last_reboot > 0 && now_secs < last_reboot + RECOVERY_REBOOT_MIN_INTERVAL_SECS {
                static LAST_SUPPRESSION_LOG: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
                let should_log = {
                    let mut last_log = LAST_SUPPRESSION_LOG.lock().unwrap();
                    match *last_log {
                        Some(inst) if inst.elapsed() < Duration::from_secs(60) => false,
                        _ => {
                            *last_log = Some(std::time::Instant::now());
                            true
                        }
                    }
                };
                if should_log {
                    eprintln!(
                        "[nano3s] recovery reboot requested ({reason}), but rate-limited: last recovery reboot was {}s ago (min {}s). Suppressing reboot.",
                        now_secs.saturating_sub(last_reboot),
                        RECOVERY_REBOOT_MIN_INTERVAL_SECS
                    );
                }
                return;
            }
        }
    }

    if let Some(parent) = std::path::Path::new(RECOVERY_REBOOT_MARKER).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(RECOVERY_REBOOT_MARKER, format!("{now_secs}\n"));

    eprintln!("[nano3s] EMERGENCY: escalating to recovery reboot ({reason})! Syncing filesystems and rebooting...");
    let _ = std::fs::write("/sharefs/reboot_request", format!("{reason}\n"));
    let _ = std::process::Command::new("sync").status();
    let res = std::process::Command::new("/sbin/reboot").arg("-f").status();
    if res.is_err() {
        let _ = std::process::Command::new("reboot").arg("-f").status();
    }
}

fn run_worker(
    cmd_rx: std::sync::mpsc::Receiver<WorkerCommand>,
    event_tx: mpsc::Sender<HashThreadEvent>,
    status: Arc<Mutex<HashThreadStatus>>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
) {
    let _ = get_display_state();
    let mut led = Ws2812Strip::open();
    led.set_all(led_color::INITIALIZING);
    // Phase/decay/PRNG memory for the animated LED effects (everything
    // except Auto/Off/Solid); persists across ticks.
    let mut anim = AnimState::new();
    let worker_startup_instant = std::time::Instant::now();
    let mut last_stale_warn = std::time::Instant::now() - Duration::from_secs(60);
    let mut next_recovery_attempt = std::time::Instant::now();
    let mut consecutive_paused_ticks: u32 = 0;
    let mut stale_fan_forced = false;

    // Loaded once, up front, so both the startup ramp below and the
    // loop-local state after it agree on the same values -- see
    // TUNING_CONF_PATH's doc comment for why this exists at all (this
    // used to live only in local variables and silently reset to
    // hardcoded defaults on every reboot, a real reported bug).
    let mut persisted_tuning = load_tuning();
    let (startup_pll_freq, startup_voltage_mv, startup_target_mem) = auto_tune::resolve_target_startup(
        persisted_tuning.auto_tune_profile,
        persisted_tuning.target_memory,
        persisted_tuning.pll_freq_mhz,
        persisted_tuning.voltage_mv,
        NANO3S_PLL_FREQ_TARGET,
    );
    // A point above the factory envelope (rail > 3990 mV, base > 432 MHz)
    // only comes back at boot while the acknowledged PSU override is on.
    let (startup_pll_freq, startup_voltage_mv) = if psu::current().override_active() {
        (startup_pll_freq, startup_voltage_mv)
    } else {
        let f = psu::safe_domains(startup_pll_freq);
        let v = startup_voltage_mv.map(|v| v.min(psu::SAFE_RAIL_MAX_MV as _));
        if f != startup_pll_freq || v != startup_voltage_mv {
            eprintln!("[nano3s] psu: saved point {startup_pll_freq:?} @ {startup_voltage_mv:?} mV is above the factory envelope without the override; starting at {f:?} @ {v:?} mV");
        }
        (f, v)
    };
    let mut chip_offset_mhz: [i16; CHIP_COUNT] = persisted_tuning.chip_offset_mhz.unwrap_or_default();
    let mut last_pd_ceiling_logged_w: Option<f64> = None;

    // Clock waiting for the rail to finish climbing (Canaan vf_step_toward:
    // raise the rail before the clock, lower the clock before the rail).
    let mut pending_mode: Option<[u32; 4]> = None;

    let rc = unsafe { nano3s_ipc_open() };
    let ipc_ok = rc == 0;
    if !ipc_ok {
        eprintln!("[nano3s] nano3s_ipc_open failed -- board will report no status/hashrate");
        led.set_all(led_color::FAULT);
        // Fall through: still process commands so the scheduler doesn't
        // hang waiting on responses, but nothing will ever hash.
    } else {
        // Ramp the chain up from its ~100MHz cold bring-up default via
        // IPC_MSG_SET_MODE -- to the persisted frequency if one was saved,
        // otherwise the hardcoded LOW-mode-ish default. Fire-and-forget --
        // rtos_core applies the gradual ramp on its own worker thread.
        rail_seed(uptime_secs() > 240.0);
        // Rail before clock: a persisted point above the rail we start from
        // comes up at the Low row's clock and moves to its own clock once
        // the rail has climbed (test.11/12b jumped 3496 -> 3808 in one write
        // with the clock already up).
        let start_rail = rail_current().unwrap_or(canaan::RTOS_BRINGUP_MV);
        let first_mode = if startup_voltage_mv.is_some_and(|mv| mv as i32 > start_rail)
            && startup_pll_freq[0] > NANO3S_PLL_FREQ_TARGET[0]
        {
            pending_mode = Some(startup_pll_freq);
            NANO3S_PLL_FREQ_TARGET
        } else {
            startup_pll_freq
        };
        let rc = unsafe { nano3s_ipc_set_mode(first_mode.as_ptr(), 0) };
        if rc != 0 {
            eprintln!("[nano3s] nano3s_ipc_set_mode failed -- chain will stay at cold bring-up clock");
        }
        if let Some(mv) = startup_voltage_mv {
            let rc = rail_request(mv as i32);
            if rc != 0 {
                eprintln!("[nano3s] startup nano3s_ipc_set_voltage_raw failed");
            }
        }
        // Only when non-zero: older rtos_core builds abort on this message.
        if chip_offset_mhz.iter().any(|o| *o != 0) {
            let rc = unsafe { nano3s_ipc_set_chip_pll_offset(chip_offset_mhz.as_ptr()) };
            if rc != 0 {
                eprintln!("[nano3s] startup nano3s_ipc_set_chip_pll_offset failed");
            }
            eprintln!("[nano3s] startup chip offsets {chip_offset_mhz:?}");
        }

        // Declare a known-good estimate immediately rather than leaving
        // this at the trait's zero default. Status updates below
        // supersede this once rtos_core.elf starts reporting.
        let _ = event_tx.try_send(HashThreadEvent::ExpectedHashRate(HashRate::from_gigahashes(NANO3S_EXPECTED_HASHRATE_GHS)));
    }

    let job_id_counter = AtomicU32::new(1);
    let mut current_task: Option<HashTask> = None;
    let mut jobs: HashMap<u32, JobContext> = HashMap::new();
    let mut current_job_id: Option<u32> = None;
    // Cached power-draw estimate, refreshed only when a new IPC_MSG_STATUS
    // arrives (~every 15s), not on every 200ms loop tick -- an i2cget
    // subprocess is too expensive to run that often.
    let mut last_power_w: f64 = 0.0;
    // Tracks whether GoIdle has been called without a subsequent task --
    // resuming from idle needs the harness to re-power the chain (and
    // settle) before rtos_core.elf can accept a fresh job.
    let mut is_idle = false;
    // Set only by MUJINA_CONTROL_FILE (manual/external pause), never by the
    // scheduler's own GoIdle. Distinguishes "stay idle even though a new
    // task just arrived" (manual) from "a task just arrived, auto-resume"
    // (scheduler-driven idle) -- see UpdateTask's handling below.
    let mut manual_pause = false;
    let mut shares_found: u32 = 0;
    let mut current_difficulty: f64 = 0.0;
    // Power-target voltage loop -- see POWER_TARGET_STEP_MV's comment
    // block for the full design. Persisted tuning (see TUNING_CONF_PATH)
    // takes precedence over the env var, which remains the fallback for a
    // device that's never had this set via the dashboard/API; live-editable
    // via a `power_target:<W>`/`power_target:off` control-file command
    // (see the match arm below and `write_power_target_command()`/
    // `PATCH /api/v0/boards/{name}/power-target`). `None` means the
    // feature is off.
    // Autotune owns frequency+voltage when enabled -- power_target_w
    // must resolve to None at startup, full stop, not just when its own
    // persisted field is empty. Live-verified 2026-09-16 that skipping
    // this check let the MUJINA_NANO3S_POWER_TARGET_W env var fallback
    // (a stale 62W default baked into the startup script from much
    // earlier work) silently wake the power-target loop anyway even
    // though the persisted field itself was correctly cleared -- its
    // own internal voltage step then wrote a `tune:` directive that
    // disabled autotune as a side effect (same failure class as the
    // persisted-field version of this bug, fixed the same day, via a
    // path that fix didn't close).
    let mut power_target_w: Option<f64> = if !auto_tune::startup_loop_allowed(
        persisted_tuning.auto_tune_profile,
        persisted_tuning.autotune_hashrate_target_ths,
    ) {
        None
    } else {
        // Only a target the user actually set (tuning.conf). The old
        // MUJINA_NANO3S_POWER_TARGET_W env fallback (62 W, baked into the
        // startup script) silently started this loop under Manual and
        // walked 302 MHz @ 3808 mV down to 3496 mV on test.11.
        persisted_tuning.power_target_w
    };
    let mut last_effective_safety_w: f64 = POWER_TARGET_SAFETY_W;
    let mut psu_over_ticks: u32 = 0;
    // PSU override guard (chip fault watch) and the all-modes 97 C backstop.
    let mut chip_fault_watch = psu::ChipFaultWatch::default();
    let mut next_backstop_check = std::time::Instant::now();
    // `resume_from_idle()` re-powers and re-enumerates the chain, which
    // lands back at rtos_core's ~100MHz cold bring-up default. Track what
    // was actually last applied via a `tune:` command (defaulting to the
    // startup ramp target, which already accounts for persisted tuning
    // above) and reapply both after every resume.
    let mut last_applied_pll_freq: [u32; 4] = startup_pll_freq;
    let mut last_applied_voltage_mv: Option<i32> = startup_voltage_mv.map(|v| v as i32);
    // Temp-target PLL throttle -- see TEMP_TARGET_DEADBAND_C's doc comment.
    // `None` means the feature is off (no automatic frequency changes).
    // Same "autotune wins at startup, full stop" guard as power_target_w
    // above -- no env var fallback exists for this one today, but this
    // keeps the invariant explicit rather than relying on that being
    // true forever.
    let mut temp_target_c: Option<f64> = if !auto_tune::startup_loop_allowed(
        persisted_tuning.auto_tune_profile,
        persisted_tuning.autotune_hashrate_target_ths,
    ) {
        None
    } else {
        persisted_tuning.temp_target_c
    };
    // The ceiling the throttle recovers back up to -- the last frequency
    // actually *commanded* (dashboard/API `tune:`, not the throttle's own
    // steps, and now also a persisted value from a previous boot), so
    // throttling down and back up never overshoots what the user asked
    // for. Updated only in the `tune:` match arm below, deliberately
    // never by the throttle block itself.
    // If autotune was already enabled before this boot, its own valid
    // range (not whatever frequency happened to be persisted) is the
    // real ceiling -- see the autotune_hashrate: match arm's identical
    // reasoning for why this must not be limited to a stale manual
    // ceiling.
    let mut temp_throttle_base_freq: [u32; 4] = if persisted_tuning.autotune_hashrate_target_ths.is_some() {
        AUTOTUNE_ANCHORS[2].1
    } else {
        startup_pll_freq
    };
    // PSU power-ceiling's own frequency floor -- see its block below for
    // the full design. Starts unrestricted (equal to the commanded
    // ceiling) and only ever tightens when voltage-only stepping has
    // bottomed out and power still exceeds the PD-detected ceiling.
    let mut psu_ceiling_freq: [u32; 4] = temp_throttle_base_freq;
    let mut next_psu_freq_check = std::time::Instant::now() + PSU_FREQ_CHECK_INTERVAL;
    let mut next_temp_freq_check = std::time::Instant::now() + TEMP_TARGET_CHECK_INTERVAL;
    // Hashrate-mode autotune -- see AUTOTUNE_LEVEL_STEP's doc comment.
    // `Some` means it owns frequency+voltage; power-target/temp-target
    // are force-disabled whenever this is set (see the
    // `autotune_hashrate:` match arm), and a manual `tune:`/
    // `power_target:`/`temp_target:` command disables this in turn (see
    // those match arms) -- exactly one of {autotune, power-target +
    // temp-target} ever actively drives frequency/voltage at a time.
    let mut autotune_hashrate_target_ths: Option<f64> = persisted_tuning.autotune_hashrate_target_ths;
    let mut autotune_level: f64 = persisted_tuning.autotune_level.unwrap_or(0.5);
    let mut next_autotune_check = std::time::Instant::now() + AUTOTUNE_CHECK_INTERVAL;
    let mut autotune_over_ticks: u32 = 0;
    let mut next_autotune_forced_check = std::time::Instant::now();
    // AutoTune (IxTech AutoTuner) -- OFF unless a profile is persisted or
    // set via `auto_tune:`. While on, power_target_w / temp_target_c /
    // autotune_hashrate_target_ths are all None (startup guards above, and
    // the `auto_tune:` arm). aadhi's PSU safety trip and the 97C backstop
    // below keep running and win over it.
    let (auto_tune_env, auto_tune_cali, auto_tune_env_from_file) = auto_tune::load_envelope_with_cali(auto_tune::CALI_PATH);
    if auto_tune_env_from_file {
        eprintln!(
            "[nano3s] auto-tune: caps from {}: min {} mV, quiet {}W/{}C, efficient {}W/{}C, balanced {}W/{}C, max_hash {}W/{}C",
            auto_tune::CALI_PATH,
            auto_tune_env.min_voltage_mv,
            auto_tune_env.quiet.power_w, auto_tune_env.quiet.temp_c,
            auto_tune_env.efficient.power_w, auto_tune_env.efficient.temp_c,
            auto_tune_env.balanced.power_w, auto_tune_env.balanced.temp_c,
            auto_tune_env.max_hash.power_w, auto_tune_env.max_hash.temp_c,
        );
    } else {
        eprintln!(
            "[nano3s] auto-tune: {} missing/invalid, using Canaan board_cali_nano3s.h rows (Low 62W/80C, Mid 95W/85C, High 133W/90C; MaxHash/High capped at {:.0}W)",
            auto_tune::CALI_PATH,
            canaan::FACTORY_CAP_W
        );
    }
    let mut auto_tuner = AutoTune::with_envelope_and_cali(auto_tune_env, auto_tune_cali);
    auto_tuner.set_calibrated(auto_tune_env_from_file);
    auto_tuner.set_fan_target(persisted_tuning.auto_fan_target_c);
    auto_tuner.set_continuous(persisted_tuning.continuous);
    if let Some(p) = persisted_tuning.auto_tune_profile {
        auto_tuner.enable_choice(p);
        auto_tuner.seed_fan_duty(read_fan_status().and_then(|f| f.percent));
        eprintln!("[nano3s] auto-tune: resumed {p:?} from {TUNING_CONF_PATH}");
        if let TuneChoice::Profile(pp) = p
            && let Some((mp, mem)) = persisted_tuning.auto_memory
            && mp == pp
        {
            auto_tuner.restore_memory(mem);
            eprintln!("[nano3s] auto-tune: restored search memory {mem:?}");
        } else if let Some(mem) = startup_target_mem {
            auto_tuner.restore_memory(mem);
            if let Some(mv) = startup_voltage_mv {
                auto_tuner.note_external_voltage(mv as u16);
            }
            eprintln!("[nano3s] auto-tune: restored target memory {mem:?}");
        }
    }
    let mut last_auto_memory = auto_tuner.profile().zip(auto_tuner.memory());
    let mut last_target_memory = auto_tuner.target().zip(auto_tuner.memory());
    // Per-chip tuner: runs on the AutoTune tick while the AutoTune is locked
    // and its base point hasn't moved since the last tick.
    let new_chip_tuner = |p: Option<TuneChoice>, o: [i16; CHIP_COUNT]| {
        let mut cfg = ChipTunerConfig::default();
        // Per-chip SmartSpeed readings are ~131 s windows: drop 9 ticks
        // (135 s) after each move, not 2 (30 s, still the old offsets),
        // then judge 9 ticks. Steps are Canaan's aging step (6 MHz), and a
        // trial reverts on a board fail rate Canaan would call dirty.
        cfg.discard_ticks = auto_tune::AUTO_TUNE_JUDGE_SKIP_CYCLES;
        cfg.settle_ticks = 9;
        cfg.step_mhz = canaan::AGING_STEP_MHZ as i16;
        cfg.max_board_fail_pct = if p == Some(TuneChoice::Profile(TuneProfile::MaxHash)) { 6.0 } else { 4.0 };
        ChipTuner::new(cfg, chip_goal(p), o)
    };
    let mut chip_tuner = persisted_tuning
        .chip_tune
        .then(|| new_chip_tuner(auto_tuner.choice(), chip_offset_mhz));
    let mut chip_base: Option<(u32, Option<i32>)> = None;
    let mut persisted_chip_offsets = chip_offset_mhz;
    // Restore the saved fan mode and display page (test.12b came up at the
    // harness's 45 % auto and the default page after every boot).
    if let Some(d) = load_fan_mode() {
        *MANUAL_FAN_DUTY.lock().unwrap_or_else(|e| e.into_inner()) = Some(d);
        write_harness_control(&format!("fan:manual,{d}"));
        eprintln!("[nano3s] fan: restored manual {d}% from {FAN_MODE_CONF_PATH}");
    }
    restore_display_page();
    if let Some(d) = *MANUAL_FAN_DUTY.lock().unwrap_or_else(|e| e.into_inner()) {
        let _ = auto_tuner.set_manual_fan(Some(d));
    }
    auto_tuner.publish(None);

    // Canaan FIT_POUT cadence for the power-target loop.
    let mut next_fit = std::time::Instant::now();
    // FIT_POUT goal cap (the tuner's continuous ceiling: 130 W on the
    // factory supply, the override on an aftermarket one) and hysteresis.
    let mut last_tuner_ceiling_w: f64 = canaan::FACTORY_CAP_W;
    let mut fit_backed_off = false;
    let mut fit_last_goal_w: Option<f64> = None;
    let mut fit_power_hist: std::collections::VecDeque<f64> = std::collections::VecDeque::new();
    let mut fit_pll0_target: u32 = last_applied_pll_freq[0];
    let mut fit_samples_since_step: usize = canaan::FIT_HOLDOFF_SAMPLES;
    let mut hw_windows: [crate::board::nano3s_chip_station::HwWindow; CHIP_COUNT] = Default::default();
    let mut chip_targets = crate::board::nano3s_chip_station::ChipTargetState::from_base_and_offsets(
        last_applied_pll_freq[0],
        chip_offset_mhz,
    );

    // Dead-chip watch (ixcanaan.13). Runs whether or not the auto-tuner is
    // on; see nano3s_dead_chip.rs for the chip 10 evidence and the rules.
    let mut dead_chip = crate::board::nano3s_dead_chip::DeadChipGuard::new(
        uptime_secs() as u64,
        load_dead_chip_state(),
    );
    let mut dead_chip_prev_age_ms: u64 = u64::MAX;
    let mut dead_chip_was_mining = false;
    let mut dead_chip_settings = (last_applied_pll_freq, last_applied_voltage_mv, chip_offset_mhz);
    if dead_chip.persisted().gave_up {
        eprintln!(
            "[nano3s] dead-chip: automatic recovery stopped earlier for chip(s) {:?}; reboot or reset it",
            dead_chip.persisted().gave_up_chips
        );
    }
    *DEAD_CHIP_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(dead_chip.status());

    // Whole-chain stall watch (ixcanaan.14): the .12 stall (11 of 12 chips
    // without telemetry, no shares for 15 h, rtos_core still answering)
    // slipped past the stale-status reboot and the dead-chip guard. See
    // nano3s_chain_stall.rs for the evidence and the rules.
    let mut chain_stall = crate::board::nano3s_chain_stall::ChainStallGuard::new(
        uptime_secs(),
        load_chain_stall_state(),
    );
    if chain_stall.persisted().stalled {
        eprintln!("[nano3s] chain-stall: the chain was flagged stalled before this start; watching it");
    }
    *CHAIN_STALL_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(chain_stall.status());
    let mut last_job_instant = std::time::Instant::now();
    // Last chain rate seen while the chain was healthy, for the expected
    // nonce interval (the RTOS rate freezes in a stall).
    let mut chain_stall_nominal_ghs: f64 = 6000.0;

    // Chain re-init: rtos_core asserts RST, the harness cuts and restores
    // power, the chain re-enumerates, then the last clocks, rail and
    // per-chip offsets go back out and the current job is re-sent. Used by
    // the stalled-hashrate tuner path and the dead-chip watch.
    macro_rules! reinit_chain {
        ($who:expr) => {{
            let who: &str = $who;
            let rc = unsafe { nano3s_ipc_pause() };
            if rc != 0 {
                eprintln!("[nano3s] {who}: pre-reinit nano3s_ipc_pause failed");
            }
            write_harness_control("pause");
            std::thread::sleep(Duration::from_secs(2));
            resume_from_idle();
            reapply_chain_tuning(
                last_applied_pll_freq,
                last_applied_voltage_mv,
                &chip_offset_mhz,
                &format!("{who} chain re-init"),
            );
            if let Some(task) = current_task.as_ref() {
                let job_id = job_id_counter.fetch_add(1, Ordering::Relaxed);
                match send_task_to_chain(job_id, task, true) {
                    Ok(Some(ctx)) => {
                        jobs.insert(job_id, ctx);
                        current_job_id = Some(job_id);
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("[nano3s] {who}: post-reinit send_task_to_chain failed: {e}"),
                }
            }
            dead_chip.note_chain_reset(uptime_secs() as u64);
            chain_stall.note_chain_reset(uptime_secs());
            eprintln!("[nano3s] {who}: chain re-init complete");
        }};
    }

    loop {
        rail_poll();
        if let Some(f) = pending_mode
            && rail_idle()
        {
            pending_mode = None;
            let rc = unsafe { nano3s_ipc_set_mode(f.as_ptr(), 0) };
            if rc != 0 {
                eprintln!("[nano3s] tuning: deferred nano3s_ipc_set_mode failed");
            } else {
                eprintln!("[nano3s] tuning: SET_MODE pll_freq={f:?} (after the rail climb)");
            }
        }

        // Poll for an external pause/resume via MUJINA_CONTROL_FILE,
        // bypassing the scheduler's own pause API.
        match read_and_clear_control_file().as_deref() {
            Some("pause") if !manual_pause => {
                let rc = unsafe { nano3s_ipc_pause() };
                if rc != 0 {
                    eprintln!("[nano3s] nano3s_ipc_pause failed");
                }
                write_harness_control("pause");
                is_idle = true;
                manual_pause = true;
                eprintln!("[nano3s] manual PAUSE via {MUJINA_CONTROL_FILE}");
            }
            Some("resume") if manual_pause => {
                resume_from_idle();
                // Re-apply the last commanded PLL frequency and voltage,
                // since a fresh re-enum resets the chip's PLL to 100MHz.
                // Fire-and-forget, same as the initial startup ramp.
                reapply_chain_tuning(
                    last_applied_pll_freq,
                    last_applied_voltage_mv,
                    &chip_offset_mhz,
                    "post-resume",
                );
                is_idle = false;
                manual_pause = false;
                eprintln!("[nano3s] manual RESUME via {MUJINA_CONTROL_FILE} (reapplied pll_freq={last_applied_pll_freq:?} voltage_mv={last_applied_voltage_mv:?})");
            }
            Some(s) if s.starts_with("chip_targets:") => {
                match parse_chip_targets(&s["chip_targets:".len()..]) {
                    Some(abs) => {
                        if last_applied_pll_freq[0] != chip_targets.base_mhz {
                            chip_targets.set_base(last_applied_pll_freq[0]);
                        }
                        let offsets = crate::board::nano3s_chip_station::offsets_from_abs(
                            chip_targets.base_mhz,
                            abs,
                        );
                        if offsets.iter().any(|o| !CHIP_OFFSET_RANGE_MHZ.contains(o)) {
                            eprintln!(
                                "[nano3s] chip_targets rejected: offset out of range {offsets:?}"
                            );
                        } else {
                            send_chip_offsets(offsets, &mut chip_offset_mhz, "chip-targets live");
                            if chip_offset_mhz == offsets {
                                chip_targets.apply_targets(abs);
                                eprintln!("[nano3s] chip targets applied live {abs:?} (not saved)");
                            }
                        }
                    }
                    None => eprintln!("[nano3s] malformed chip_targets directive: {s}"),
                }
            }
            Some("dead_chip_reset") => {
                dead_chip.reset_flag(uptime_secs() as u64);
                save_dead_chip_state(dead_chip.persisted());
                *DEAD_CHIP_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(dead_chip.status());
                eprintln!("[nano3s] dead-chip: flag cleared, automatic recovery re-armed (via dashboard/API)");
                chain_stall.reset_flag(uptime_secs());
                save_chain_stall_state(chain_stall.persisted());
                *CHAIN_STALL_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(chain_stall.status());
            }
            Some("chip_targets_save") => {
                persist_chip_offsets(chip_offset_mhz);
                persisted_chip_offsets = chip_offset_mhz;
                chip_targets.save();
                eprintln!("[nano3s] chip targets saved {0:?}", chip_targets.saved_mhz);
            }
            Some("chip_targets_revert") => {
                if last_applied_pll_freq[0] != chip_targets.base_mhz {
                    chip_targets.set_base(last_applied_pll_freq[0]);
                }
                let abs = chip_targets.revert();
                let offsets = chip_targets.applied_offsets();
                send_chip_offsets(offsets, &mut chip_offset_mhz, "chip-targets revert");
                eprintln!("[nano3s] chip targets reverted to saved {abs:?}");
            }
            Some(s) if s.starts_with("chip_offset:") => match parse_chip_offsets(&s["chip_offset:".len()..]) {
                // All-zero only goes out if non-zero offsets went out before
                // (older rtos_core builds abort on this message).
                Some(o) if o != chip_offset_mhz || o.iter().any(|x| *x != 0) => {
                    let rc = unsafe { nano3s_ipc_set_chip_pll_offset(o.as_ptr()) };
                    if rc != 0 {
                        eprintln!("[nano3s] nano3s_ipc_set_chip_pll_offset failed");
                    } else {
                        chip_offset_mhz = o;
                        persisted_chip_offsets = o;
                        eprintln!("[nano3s] chip offsets {o:?} (via dashboard/API)");
                        chip_targets = crate::board::nano3s_chip_station::ChipTargetState::from_base_and_offsets(
                            last_applied_pll_freq[0],
                            o,
                        );
                        if chip_tuner.take().is_some() {
                            persist_chip_tune(false);
                            persisted_tuning.chip_tune = false;
                            auto_tuner.set_chip_status(None);
                            eprintln!("[nano3s] per-chip tuner off (manual offsets)");
                        }
                    }
                }
                Some(_) => {}
                None => eprintln!("[nano3s] malformed chip_offset directive: {s}"),
            },
            Some(s) if s.starts_with("auto_tune:") || s.starts_with("owner_tune:") => {
                let body = s.strip_prefix("auto_tune:").or_else(|| s.strip_prefix("owner_tune:")).unwrap_or("");
                let parsed = auto_tune::parse_auto_tune_directive(body);
                let fan_given = parsed.as_ref().is_ok_and(|d| d.fan_target_c.is_some());
                let is_profile_switch = parsed.as_ref().is_ok_and(|d| matches!(d.profile, Some(Some(_))));
                if !is_profile_switch
                    && let Ok(Some(on)) = parsed.as_ref().map(|d| d.chip_tune)
                {
                    persist_chip_tune(on);
                    persisted_tuning.chip_tune = on;
                    let mut start = chip_offset_mhz;
                    if let Some(ct) = chip_tuner.take() {
                        start = stop_chip_tuner(ct, &mut chip_offset_mhz);
                        persisted_chip_offsets = start;
                    }
                    chip_tuner = on.then(|| new_chip_tuner(auto_tuner.choice(), start));
                    if !on {
                        auto_tuner.set_chip_status(None);
                    }
                    eprintln!("[nano3s] per-chip tuner {}", if on { "on" } else { "off" });
                }
                if let Ok(Some(c)) = parsed.as_ref().map(|d| d.continuous) {
                    persist_continuous(c);
                    persisted_tuning.continuous = c;
                    auto_tuner.set_continuous(c);
                    auto_tuner.publish(None);
                    eprintln!("[nano3s] continuous tuning {}", if c { "on" } else { "off" });
                }
                if let Ok(d) = &parsed
                    && let Some(c) = d.fan_target_c
                {
                    *MANUAL_FAN_DUTY.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    let _ = auto_tuner.set_manual_fan(None);
                    auto_tuner.set_fan_target(Some(c));
                    persist_auto_fan_target(Some(c));
                    auto_tuner.publish(None);
                    eprintln!("[nano3s] auto-tune: chip-temp fan target {c} C");
                }
                match parsed.map(|d| d.profile) {
                    Ok(None) => {} // `keep`: fan target only
                    Ok(Some(Some(profile))) => {
                        // Exclusive: the AutoTune takes over frequency,
                        // voltage and fan escalation; aadhi's loops go off
                        // (live and persisted).
                        auto_tune::clear_other_loops(
                            &mut power_target_w,
                            &mut temp_target_c,
                            &mut autotune_hashrate_target_ths,
                        );
                        persist_tuning_clear_power_target();
                        persist_tuning_clear_temp_target();
                        persist_autotune_hashrate_target(None);
                        persist_auto_tune_profile(Some(profile));
                        if matches!(profile, TuneChoice::Profile(_)) {
                            persist_auto_memory(None);
                            last_auto_memory = None;
                        }
                        // A profile pick also means its default fan target
                        // (cap - 5), unless this request set one.
                        if !fan_given {
                            persist_auto_fan_target(None);
                        }
                        // Profile/target switches clear all 12 per-chip offsets
                        // and turn per-chip tuning off unless explicitly opted in.
                        if let Some(mut ct) = chip_tuner.take() {
                            ct.interrupt();
                        }
                        let zeros = [0i16; CHIP_COUNT];
                        send_chip_offsets(zeros, &mut chip_offset_mhz, "profile switched");
                        persisted_chip_offsets = zeros;
                        let chip_on = parsed.as_ref().ok().and_then(|d| d.chip_tune).unwrap_or(false);
                        persisted_tuning.chip_tune = chip_on;
                        update_tuning_conf(|cfg| {
                            cfg.chip_offset_mhz = None;
                            cfg.chip_tune = chip_on;
                        });
                        if chip_on {
                            chip_tuner = Some(new_chip_tuner(Some(profile), zeros));
                        } else {
                            auto_tuner.set_chip_status(None);
                        }
                        eprintln!(
                            "[nano3s] auto-tune switch: chip offsets zeroed, per-chip tuner {}",
                            if chip_on { "on" } else { "off" }
                        );
                        // Keep the throttle/PSU ceilings in step with the
                        // clock we start from (stale-ceiling bug).
                        temp_throttle_base_freq = last_applied_pll_freq;
                        psu_ceiling_freq = last_applied_pll_freq;
                        auto_tuner.pick(profile, parsed.as_ref().ok().and_then(|d| d.fan_target_c));
                        // Profiles start where Canaan does: the row's clock
                        // (Quiet=Low, Efficient/Balanced=Mid, MaxHash=High)
                        // at this unit's V/F rail; rail before clock.
                        if let Some((f, mv)) = auto_tuner.seed_point(profile) {
                            let cur = rail_current().unwrap_or(canaan::RTOS_BRINGUP_MV);
                            rail_request(mv);
                            last_applied_voltage_mv = Some(mv);
                            if mv > cur && f[0] > last_applied_pll_freq[0] {
                                pending_mode = Some(f);
                            } else {
                                pending_mode = None;
                                let rc = unsafe { nano3s_ipc_set_mode(f.as_ptr(), 0) };
                                if rc != 0 {
                                    eprintln!("[nano3s] auto-tune: seed nano3s_ipc_set_mode failed");
                                }
                            }
                            last_applied_pll_freq = f;
                            fit_pll0_target = f[0];
                            temp_throttle_base_freq = f;
                            psu_ceiling_freq = f;
                            persist_tuning_set(Some(f), Some(mv as u32), None, None);
                            auto_tuner.note_external_voltage(mv as u16);
                            eprintln!(
                                "[nano3s] auto-tune: {profile:?} starts at the Canaan row {f:?} @ {mv} mV (V/F offset {} mV)",
                                auto_tuner.vf_offset_mv()
                            );
                        }
                        if let TuneChoice::Target(t) = profile
                            && let Some((mt, mem)) = load_tuning().target_memory
                            && auto_tune::targets_match(t, mt)
                        {
                            auto_tuner.restore_memory(mem);
                            last_target_memory = Some((mt, mem));
                            let target_freqs = auto_tune::domain_freqs(mem.best.frequency_mhz);
                            let target_mv = mem.best.core_voltage_mv as i32;
                            if last_applied_pll_freq != target_freqs {
                                let rc = unsafe { nano3s_ipc_set_mode(target_freqs.as_ptr(), 0) };
                                if rc != 0 {
                                    eprintln!("[nano3s] auto-tune: re-enable nano3s_ipc_set_mode failed");
                                } else {
                                    last_applied_pll_freq = target_freqs;
                                    fit_pll0_target = target_freqs[0];
                                    temp_throttle_base_freq = target_freqs;
                                    psu_ceiling_freq = target_freqs;
                                    persist_tuning_set(Some(target_freqs), None, None, None);
                                    eprintln!("[nano3s] auto-tune: re-enable restored clock {target_freqs:?}");
                                }
                            }
                            if last_applied_voltage_mv != Some(target_mv) {
                                let rc = rail_request(target_mv);
                                if rc != 0 {
                                    eprintln!("[nano3s] auto-tune: re-enable nano3s_ipc_set_voltage_raw failed");
                                } else {
                                    last_applied_voltage_mv = Some(target_mv);
                                    persist_tuning_set(None, Some(mem.best.core_voltage_mv as u32), None, None);
                                    eprintln!("[nano3s] auto-tune: re-enable restored voltage {target_mv} mV");
                                }
                            }
                            auto_tuner.note_external_voltage(mem.best.core_voltage_mv);
                        }
                        auto_tuner.seed_fan_duty(read_fan_status().and_then(|f| f.percent));
                        auto_tuner.publish(None);
                        eprintln!("[nano3s] auto-tune: enabled {profile:?} (power-target/temp-target/autotune-hashrate disabled)");
                    }
                    Ok(Some(None)) => {
                        if let Some(AutoTuneCmd::Fan(t)) = auto_tuner.disable() {
                            write_harness_control(t);
                        }
                        reset_chip_tuning_to_zero(
                            &mut auto_tuner,
                            &mut chip_tuner,
                            &mut chip_offset_mhz,
                            &mut persisted_chip_offsets,
                            &mut persisted_tuning,
                            "auto-tune disabled",
                        );
                        chip_targets = crate::board::nano3s_chip_station::ChipTargetState::from_base_and_offsets(
                            last_applied_pll_freq[0],
                            [0; CHIP_COUNT],
                        );
                        persist_auto_tune_profile(None);
                        auto_tuner.publish(None);
                        eprintln!("[nano3s] auto-tune: disabled via dashboard/API");
                    }
                    Err(()) => eprintln!("[nano3s] malformed auto_tune directive: {s}"),
                }
            }
            Some(s) if s.starts_with("tune:") => {
                // A manual command always wins over the autotuner --
                // same "explicit action overrides automatic" precedent
                // as the Fan Control card's manual/auto split.
                if autotune_hashrate_target_ths.is_some() {
                    autotune_hashrate_target_ths = None;
                    persist_autotune_hashrate_target(None);
                    eprintln!("[nano3s] autotune: disabled by manual tune command");
                }
                disable_auto_tune_for_manual(
                    &mut auto_tuner,
                    &mut chip_tuner,
                    &mut chip_offset_mhz,
                    &mut persisted_chip_offsets,
                    &mut persisted_tuning,
                    "manual tune command",
                );
                chip_targets = crate::board::nano3s_chip_station::ChipTargetState::from_base_and_offsets(
                    last_applied_pll_freq[0],
                    chip_offset_mhz,
                );
                // See write_tuning_command()'s doc comment for the exact
                // "always 7 fields" wire format this expects.
                let fields: Vec<&str> = s["tune:".len()..].split(',').collect();
                if fields.len() != 7 {
                    eprintln!("[nano3s] malformed tune directive (want 7 fields): {s}");
                } else {
                    // With a power target the voltage is the FIT_POUT seed
                    // (Canaan rows): the walk starts from the higher of the
                    // seed and the current rail, so picking a row never
                    // drops a hashing chain to a bare seed that doesn't hash.
                    let fit_seed = !fields[5].is_empty();
                    if fit_seed && !fields[0].is_empty() {
                        // A Canaan row is a factory point: per-chip offsets
                        // go back to 0 in hardware too, not only in
                        // tuning.conf (test.12b left chip3 384 / chip7 408
                        // under Factory High).
                        reset_chip_tuning_to_zero(
                            &mut auto_tuner,
                            &mut chip_tuner,
                            &mut chip_offset_mhz,
                            &mut persisted_chip_offsets,
                            &mut persisted_tuning,
                            "Canaan row selected",
                        );
                        chip_targets = crate::board::nano3s_chip_station::ChipTargetState::from_base_and_offsets(
                            last_applied_pll_freq[0],
                            [0; CHIP_COUNT],
                        );
                    }
                    let cur_rail = rail_current().unwrap_or(canaan::RTOS_BRINGUP_MV);
                    let mut req_mv: Option<i32> = if fields[4].is_empty() {
                        None
                    } else {
                        fields[4].parse::<i32>().ok().map(|mv| if fit_seed { mv.max(cur_rail) } else { mv })
                    };
                    // High floor (3964 mV for any chip at 384 MHz or more).
                    // The API rejects a manual setpoint below it; a Canaan
                    // High seed (3450 mV + power target) starts the walk at
                    // the floor, rail first and clock once it has arrived.
                    let new_pll0 = fields[0].parse::<u32>().unwrap_or(last_applied_pll_freq[0]);
                    let floor = canaan::min_rail_mv_for_chain(
                        new_pll0,
                        if fit_seed && !fields[0].is_empty() { &[0; CHIP_COUNT] } else { &chip_offset_mhz },
                    );
                    let rail_after = req_mv.unwrap_or(cur_rail);
                    let setpoint = !fields[0].is_empty() || !fields[4].is_empty();
                    if setpoint && rail_after < floor {
                        eprintln!(
                            "[nano3s] tuning: rail {rail_after} mV is below the {floor} mV High floor at {new_pll0} MHz -> {floor} mV"
                        );
                        req_mv = Some(floor);
                    }
                    let rail_given = !fields[4].is_empty() || req_mv.is_some();
                    let rail_rising = req_mv.is_some_and(|mv| mv > cur_rail);
                    if !fields[0].is_empty() {
                        match fields[0..4].iter().map(|f| f.parse::<u32>()).collect::<Result<Vec<u32>, _>>() {
                            Ok(freq) if rail_rising && freq[0] > last_applied_pll_freq[0] => {
                                // Rail first, clock once it has arrived.
                                let f = [freq[0], freq[1], freq[2], freq[3]];
                                pending_mode = Some(f);
                                last_applied_pll_freq = f;
                            fit_pll0_target = f[0];
                                temp_throttle_base_freq = f;
                                psu_ceiling_freq = f;
                                eprintln!("[nano3s] tuning: SET_MODE pll_freq={freq:?} queued behind the rail climb (via dashboard/API)");
                            }
                            Ok(freq) => {
                                pending_mode = None;
                                let rc = unsafe { nano3s_ipc_set_mode(freq.as_ptr(), 0) };
                                if rc != 0 {
                                    eprintln!("[nano3s] tuning: nano3s_ipc_set_mode failed");
                                } else {
                                    last_applied_pll_freq = [freq[0], freq[1], freq[2], freq[3]];
                                    fit_pll0_target = freq[0];
                                    // A dashboard/API-commanded frequency
                                    // is the new ceiling the temp-target
                                    // throttle recovers back up to -- see
                                    // temp_throttle_base_freq's doc comment.
                                    temp_throttle_base_freq = last_applied_pll_freq;
                                    // Same for the PSU ceiling, or a stale one
                                    // clamps the new clock at any power (it
                                    // pulled 348 MHz back to 258 at 62 W).
                                    psu_ceiling_freq = last_applied_pll_freq;
                                    eprintln!("[nano3s] tuning: SET_MODE pll_freq={freq:?} (via dashboard/API)");
                                }
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune frequency fields: {s}"),
                        }
                    }
                    if rail_given {
                        match req_mv.ok_or(()) {
                            Ok(mv) => {
                                let rc = rail_request(mv);
                                if rc != 0 {
                                    eprintln!("[nano3s] tuning: nano3s_ipc_set_voltage_raw failed");
                                } else {
                                    last_applied_voltage_mv = Some(mv);
                                    if fit_seed {
                                        persist_tuning_set(None, Some(mv as u32), None, None);
                                    }
                                    eprintln!("[nano3s] tuning: rail target {mv} mV, 26 mV steps (via dashboard/API)");
                                }
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune voltage field: {s}"),
                        }
                    }
                    if !fields[5].is_empty() {
                        match fields[5].parse::<f64>() {
                            Ok(w) => {
                                power_target_w = Some(w);
                                next_fit = std::time::Instant::now() + canaan::FIT_INTERVAL;
                                eprintln!("[nano3s] tuning: power-target set to {w:.1}W (via dashboard/API)");
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune power-target field: {s}"),
                        }
                    } else if !fields[0].is_empty() || !fields[4].is_empty() {
                        // Custom/manual setpoint with a blank power field turns
                        // off the previous Mid 95 W FIT loop (blank used to
                        // mean "leave unchanged").
                        if power_target_w.is_some() {
                            power_target_w = None;
                            update_tuning_conf(|cfg| cfg.power_target_w = None);
                            eprintln!("[nano3s] tuning: power-target loop off (blank target on a Custom/manual setpoint)");
                        }
                    }
                    if !fields[6].is_empty() {
                        match fields[6].parse::<f64>() {
                            Ok(c) => {
                                temp_target_c = Some(c);
                                eprintln!("[nano3s] tuning: temp-target set to {c:.1}C (via dashboard/API)");
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune temp-target field: {s}"),
                        }
                    }
                }
            }
            Some(s) if s.starts_with("power_target:") => {
                let v = &s["power_target:".len()..];
                if v == "off" {
                    power_target_w = None;
                    eprintln!("[nano3s] power-target: disabled via dashboard/API");
                } else {
                    match v.parse::<f64>() {
                        Ok(w) => {
                            if autotune_hashrate_target_ths.is_some() {
                                autotune_hashrate_target_ths = None;
                                persist_autotune_hashrate_target(None);
                                eprintln!("[nano3s] autotune: disabled by manual power-target command");
                            }
                            power_target_w = Some(w);
                            // Act on the new target at the next check
                            // rather than waiting out the old interval.
                            next_fit = std::time::Instant::now();
                            eprintln!("[nano3s] power-target: live target set to {w:.1}W via dashboard/API");
                            disable_auto_tune_for_manual(
                                &mut auto_tuner,
                                &mut chip_tuner,
                                &mut chip_offset_mhz,
                                &mut persisted_chip_offsets,
                                &mut persisted_tuning,
                                "manual power-target command",
                            );
                        }
                        Err(_) => eprintln!("[nano3s] malformed power_target directive: {s}"),
                    }
                }
            }
            Some(s) if s.starts_with("psu_override:") => {
                // Pre-.12 directive: a bare watt figure means an
                // Aftermarket USB-C supply of that rating; "off" means the
                // factory adapter. The API now writes the profile directly.
                let v = &s["psu_override:".len()..];
                let res = if v == "off" {
                    psu::update(|p| {
                        p.psu_type = psu::PsuType::FactoryUsbC;
                        p.declared_w = None;
                    })
                } else {
                    match v.parse::<f64>() {
                        Ok(w) if w.is_finite() && w > 0.0 => psu::update(|p| {
                            p.psu_type = psu::PsuType::AftermarketUsbC;
                            p.declared_w = Some(w.clamp(psu::DECLARED_MIN_W, psu::USB_C_DECLARED_MAX_W));
                        }),
                        _ => {
                            eprintln!("[nano3s] malformed psu_override directive: {s}");
                            Ok(psu::current())
                        }
                    }
                };
                last_pd_ceiling_logged_w = None;
                match res {
                    Ok(p) => eprintln!("[nano3s] psu: profile {} declared={:?} (legacy directive)", p.psu_type.as_str(), p.declared_w),
                    Err(e) => eprintln!("[nano3s] psu: could not save {}: {e}", psu::PSU_CONF_PATH),
                }
            }
            Some(s) if s.starts_with("temp_target:") => {
                let v = &s["temp_target:".len()..];
                if v == "off" {
                    temp_target_c = None;
                    eprintln!("[nano3s] temp-target: disabled via dashboard/API");
                } else {
                    match v.parse::<f64>() {
                        Ok(c) => {
                            if autotune_hashrate_target_ths.is_some() {
                                autotune_hashrate_target_ths = None;
                                persist_autotune_hashrate_target(None);
                                eprintln!("[nano3s] autotune: disabled by manual temp-target command");
                            }
                            temp_target_c = Some(c);
                            eprintln!("[nano3s] temp-target: live target set to {c:.1}C via dashboard/API");
                            disable_auto_tune_for_manual(
                                &mut auto_tuner,
                                &mut chip_tuner,
                                &mut chip_offset_mhz,
                                &mut persisted_chip_offsets,
                                &mut persisted_tuning,
                                "manual temp-target command",
                            );
                        }
                        Err(_) => eprintln!("[nano3s] malformed temp_target directive: {s}"),
                    }
                }
            }
            Some(s) if s.starts_with("autotune_hashrate:") && s != "autotune_hashrate:off" => {
                eprintln!("[nano3s] autotune-hashrate is retired (IX anchors, not Canaan rows); ignoring {s}");
            }
            Some(s) if s.starts_with("autotune_hashrate:") => {
                let v = &s["autotune_hashrate:".len()..];
                if v == "off" {
                    autotune_hashrate_target_ths = None;
                    persist_autotune_hashrate_target(None);
                    eprintln!("[nano3s] autotune: disabled via dashboard/API");
                } else {
                    match v.parse::<f64>() {
                        Ok(t) => {
                            // Autotune owns frequency+voltage -- disable
                            // the other two loops so they don't fight
                            // over the same actuators. Persisted too
                            // (not just the local vars) -- live-verified
                            // 2026-09-16 that leaving power_target_w
                            // persisted let a reboot resurrect it
                            // alongside autotune, whose own internal
                            // voltage step then wrote a `tune:` directive
                            // that the manual-command guard mistook for
                            // a real user command and used to disable
                            // autotune again.
                            disable_auto_tune_for_manual(
                                &mut auto_tuner,
                                &mut chip_tuner,
                                &mut chip_offset_mhz,
                                &mut persisted_chip_offsets,
                                &mut persisted_tuning,
                                "manual autotune-hashrate command",
                            );
                            power_target_w = None;
                            temp_target_c = None;
                            persist_tuning_clear_power_target();
                            persist_tuning_clear_temp_target();
                            autotune_hashrate_target_ths = Some(t);
                            autotune_level = 0.5;
                            autotune_over_ticks = 0;
                            next_autotune_check = std::time::Instant::now();
                            // psu_ceiling_freq's own recovery is bounded
                            // by temp_throttle_base_freq (see that
                            // block's doc comment) -- raise it to
                            // autotune's own full range so a stale
                            // manual-command ceiling (e.g. MED's 338MHz)
                            // can't silently prevent the search from
                            // ever reaching HIGH.
                            temp_throttle_base_freq = AUTOTUNE_ANCHORS[2].1;
                            eprintln!(
                                "[nano3s] autotune: hashrate target set to {t:.2} TH/s via dashboard/API (power-target/temp-target disabled)"
                            );
                        }
                        Err(_) => eprintln!("[nano3s] malformed autotune_hashrate directive: {s}"),
                    }
                }
            }
            _ => {}
        }

        sync_manual_fan_with_tuner(&mut auto_tuner);

        // Drain pending commands (non-blocking).
        loop {
            match cmd_rx.try_recv() {
                Ok(WorkerCommand::UpdateTask { task, replace, response_tx }) => {
                    if manual_pause {
                        // Stay idle -- remember the latest task to apply
                        // once a "resume" arrives. Do not touch RST/UART
                        // here.
                        let old = current_task.replace(task);
                        let _ = response_tx.send(Ok(old));
                        continue;
                    }
                    if is_idle {
                        resume_from_idle();
                        is_idle = false;
                    }
                    let _ = replace; // both paths behave the same on this hardware today
                    let job_id = job_id_counter.fetch_add(1, Ordering::Relaxed);
                    let work_restart = replace;
                    match send_task_to_chain(job_id, &task, work_restart) {
                        Ok(ctx) => {
                            if let Some(ctx) = ctx {
                                current_difficulty = difficulty_of(ctx.share_target);
                                last_job_instant = std::time::Instant::now();
                                jobs.insert(job_id, ctx);
                                // Bound job history -- keep the last 4.
                                if jobs.len() > 4 {
                                    if let Some(&oldest) = jobs.keys().min() {
                                        jobs.remove(&oldest);
                                    }
                                }
                                current_job_id = Some(job_id);
                            }
                            let old = current_task.replace(task);
                            let _ = response_tx.send(Ok(old));
                        }
                        Err(e) => {
                            eprintln!("[nano3s] send_task_to_chain failed: {e}");
                            let _ = response_tx.send(Err(e));
                        }
                    }
                }
                Ok(WorkerCommand::GoIdle { response_tx }) => {
                    let rc = unsafe { nano3s_ipc_pause() };
                    if rc != 0 {
                        eprintln!("[nano3s] nano3s_ipc_pause failed");
                    }
                    // Tell the harness to cut power_en/fan too, after
                    // rtos_core asserts RST.
                    write_harness_control("pause");
                    is_idle = true;
                    let old = current_task.take();
                    let _ = response_tx.send(Ok(old));
                }
                Ok(WorkerCommand::Shutdown) => {
                    led.off();
                    unsafe { nano3s_ipc_close() };
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    led.off();
                    unsafe { nano3s_ipc_close() };
                    return;
                }
            }
        }

        // Drain any nonce reports and verify/submit shares.
        loop {
            let mut nonce = Nano3sNonce::default();
            let got = unsafe { nano3s_ipc_poll_nonce(&mut nonce as *mut _) };
            if got != 1 {
                break;
            }
            // Submission is not gated on local_verify_passed; the pool
            // judges shares independently.
            match jobs.get(&nonce.job_id) {
                None => {
                    eprintln!(
                        "[nano3s] DIAG nonce for unknown job_id=0x{:08x} nonce2=0x{:08x} nonce=0x{:08x} mid_id={} (known job_ids: {:?})",
                        nonce.job_id, nonce.nonce2, nonce.nonce, nonce.mid_id,
                        jobs.keys().map(|k| format!("0x{k:08x}")).collect::<Vec<_>>()
                    );
                }
                Some(ctx) => {
                    let (share, _local_verify_passed) =
                        verify_and_build_share(ctx, nonce.nonce2, nonce.nonce, nonce.mid_id);
                    shares_found += 1;
                    anim.on_share();
                    let _ = ctx.share_tx.blocking_send(share);
                }
            }
        }

        // Refresh cached status from the latest IPC_MSG_STATUS.
        let has_status = unsafe { nano3s_ipc_has_received_status() } == 1;
        let status_age_ms = unsafe { nano3s_ipc_status_age_ms() };

        let is_stale = if !has_status {
            worker_startup_instant.elapsed() > Duration::from_secs(180)
        } else {
            status_age_ms > 60_000
        };

        if is_stale {
            if !stale_fan_forced {
                stale_fan_forced = true;
                eprintln!("[nano3s] Core 1 status absent or stale: forcing fan to 100%");
                write_harness_control("fan:manual,100");
            } else if last_stale_warn.elapsed() >= Duration::from_secs(15) {
                // Periodically re-assert fan:manual,100 while stale
                write_harness_control("fan:manual,100");
            }

            if last_stale_warn.elapsed() >= Duration::from_secs(15) {
                last_stale_warn = std::time::Instant::now();
                if !has_status {
                    eprintln!(
                        "[nano3s] Core 1 has never reported STATUS after {}s! Forcing fan to 100%.",
                        worker_startup_instant.elapsed().as_secs()
                    );
                } else {
                    eprintln!(
                        "[nano3s] Core 1 STATUS is stale (age: {}s > 60s)! Forcing fan to 100% and skipping tuner ticks.",
                        status_age_ms / 1000
                    );
                }
            }

            let reboot_due = if !has_status {
                worker_startup_instant.elapsed() > Duration::from_secs(300)
            } else {
                status_age_ms > 300_000
            };

            if reboot_due && std::time::Instant::now() >= next_recovery_attempt {
                next_recovery_attempt = std::time::Instant::now() + Duration::from_secs(60);
                let reason = if !has_status {
                    "no_core1_status_at_boot_5min"
                } else {
                    "stale_core1_status_5min"
                };
                request_recovery_reboot(reason);
            }
        } else if stale_fan_forced {
            stale_fan_forced = false;
            eprintln!("[nano3s] Core 1 status recovered fresh: restoring fan control");
            if auto_tuner.is_enabled() {
                auto_tuner.invalidate_fan_cache();
            } else {
                let cur_manual_fan = *MANUAL_FAN_DUTY.lock().unwrap_or_else(|e| e.into_inner());
                let cmd = match cur_manual_fan {
                    Some(d) => format!("fan:manual,{d}"),
                    None => "fan:auto,".to_string(),
                };
                write_harness_control(&cmd);
            }
        }

        // Canaan FIT_POUT (pout_reg.c): with a power target set (a Canaan
        // row or a typed one), walk the rail one 26 mV step per 5 s toward
        // it, band -2/+1 W, rail 3210..3990 mV. Reads the INA226 itself so
        // the cadence isn't tied to the ~15 s STATUS refresh, and only steps
        // once the previous step has been written.
        if let Some(target_w) = power_target_w
            && !is_idle
            && !manual_pause
            && !chain_stall.suspected()
            && std::time::Instant::now() >= next_fit
        {
            next_fit = std::time::Instant::now() + canaan::FIT_INTERVAL;
            if rail_idle() && pending_mode.is_none() {
                let (_, _, fit_power_w) = read_power_estimate();
                if fit_power_w > 0.0 {
                    fit_power_hist.push_back(fit_power_w);
                    while fit_power_hist.len() > canaan::FIT_POWER_SAMPLES {
                        fit_power_hist.pop_front();
                    }
                }
                let cap_w = last_tuner_ceiling_w
                    .min(last_effective_safety_w - auto_tune::AUTO_TUNE_POWER_MARGIN_W as f64);
                let goal_w = target_w.min(cap_w);
                if fit_last_goal_w.is_none_or(|g| (g - goal_w).abs() > 0.5) {
                    fit_last_goal_w = Some(goal_w);
                    fit_backed_off = false;
                }
                let window: Vec<f64> = fit_power_hist.iter().copied().collect();
                let decision_w = canaan::fit_decision_power(fit_power_w, &window, cap_w, target_w);
                let cur_mv = rail_current().unwrap_or(canaan::RTOS_BRINGUP_MV);
                let pll0 = last_applied_pll_freq[0];
                fit_samples_since_step = fit_samples_since_step.saturating_add(1);
                let floor = canaan::min_rail_mv_for_pll0(pll0);
                match canaan::fit_decide(
                    fit_power_w,
                    &window,
                    target_w,
                    cap_w,
                    &mut fit_backed_off,
                    cur_mv,
                    pll0,
                    fit_pll0_target,
                    fit_samples_since_step,
                ) {
                    canaan::FitMove::Hold => {}
                    canaan::FitMove::Rail(mv) => {
                        eprintln!(
                            "[nano3s] fit-pout: power={fit_power_w:.1}W mean={decision_w:.1}W target={goal_w:.1}W rail {cur_mv} -> {mv} mV (floor {floor} mV @ {pll0} MHz)"
                        );
                        rail_request(mv);
                        last_applied_voltage_mv = rail_current();
                        fit_power_hist.clear();
                        fit_samples_since_step = 0;
                    }
                    canaan::FitMove::Clock(new_pll0) => {
                        let domains = [new_pll0, new_pll0 + 20, new_pll0 + 40, new_pll0 + 60];
                        let kind = if new_pll0 < pll0 { "clock shed" } else { "clock restore" };
                        eprintln!(
                            "[nano3s] fit-pout: power={fit_power_w:.1}W mean={decision_w:.1}W target={goal_w:.1}W {kind} {pll0} -> {new_pll0} MHz (rail {cur_mv} mV, floor {floor} mV)"
                        );
                        let rc = unsafe { nano3s_ipc_set_mode(domains.as_ptr(), 0) };
                        if rc != 0 {
                            eprintln!("[nano3s] fit-pout: {kind} nano3s_ipc_set_mode failed");
                        } else {
                            last_applied_pll_freq = domains;
                            // Do not change fit_pll0_target — restore needs the original.
                            fit_power_hist.clear();
                            fit_samples_since_step = 0;
                        }
                    }
                }
            }
        }

        let mut st = Nano3sStatus::default();
        if unsafe { nano3s_ipc_get_status(&mut st as *mut _) } == 1 {
            let mut s = status.lock().unwrap();
            s.hashrate = HashRate::from_gigahashes(st.ghsmm as f64);
            s.temperature_c = if st.temp_avg > 0.0 { Some(st.temp_avg) } else { None };
            s.is_active = current_task.is_some() && st.paused == 0;
            drop(s);

            // Push the hardware-measured hashrate (ghsmm, from
            // rtos_core.elf's cal_ghsmm()) to the scheduler as a
            // StatusUpdate event, so it can prefer this over its
            // shares-based statistical estimator.
            let _ = event_tx.try_send(HashThreadEvent::StatusUpdate(HashThreadStatus {
                hashrate: HashRate::from_gigahashes(st.ghsmm as f64),
                temperature_c: if st.temp_avg > 0.0 { Some(st.temp_avg) } else { None },
                is_active: current_task.is_some() && st.paused == 0,
                ..Default::default()
            }));

            let (last_bus_v, last_current_a, power_w) = read_power_estimate();
            last_power_w = power_w;

            // Power-target voltage loop -- see POWER_TARGET_STEP_MV's doc
            // comment. Safety check runs on every status refresh (~15s);
            // normal target-seeking steps are gated to
            // POWER_TARGET_CHECK_INTERVAL.
            // Real USB-C PD contract ceiling, from the INA226 bus
            // voltage measured just above -- see
            // pd_ceiling_w_for_voltage's doc comment. Overridable via
            // PSU_CONF_PATH when auto-detection is unavailable/wrong.
            // Only ever tightens the existing POWER_TARGET_SAFETY_W
            // trip, never loosens it.
            let psu_profile = psu::current();
            let pd_contract_w = pd_ceiling_w_for_voltage(last_bus_v);
            let psu_limits = psu_profile.limits(if psu_profile.psu_type.is_usb_c() {
                pd_contract_w
            } else {
                f64::NAN
            });
            let tuner_power_ceiling_w = psu_limits.cap_w as f32;
            let effective_safety_w = psu_limits.trip_w.min(psu::HARD_POWER_W);
            let pd_ceiling_w = if psu_profile.psu_type == psu::PsuType::FactoryUsbC {
                pd_contract_w
            } else {
                psu_profile.effective_declared_w()
            };
            if pd_ceiling_w.is_finite()
                && last_pd_ceiling_logged_w != Some(pd_ceiling_w)
                && pd_ceiling_w - PD_CEILING_MARGIN_W < POWER_TARGET_SAFETY_W
            {
                eprintln!(
                    "[nano3s] PSU: bus={last_bus_v:.2}V -> detected contract ceiling={pd_ceiling_w:.0}W (below the {POWER_TARGET_SAFETY_W:.0}W design ceiling -- capping power-target safety trip to {effective_safety_w:.0}W)"
                );
                last_pd_ceiling_logged_w = Some(pd_ceiling_w);
            }

            // Dead-chip watch: one tick per fresh IPC_MSG_STATUS (~15 s;
            // the age drops when a new one lands). Idle, paused, jobless
            // or stale ticks judge nothing, and a chain start, a re-init
            // or any clock, rail or offset change restarts the warmup.
            let dead_chip_fresh = status_age_ms < dead_chip_prev_age_ms;
            dead_chip_prev_age_ms = status_age_ms;
            if dead_chip_fresh {
                let now_s = uptime_secs() as u64;
                let mining = !is_idle
                    && !manual_pause
                    && current_task.is_some()
                    && st.paused == 0
                    && status_age_ms <= 60_000;
                let settings = (last_applied_pll_freq, last_applied_voltage_mv, chip_offset_mhz);
                if (mining && !dead_chip_was_mining) || settings != dead_chip_settings {
                    dead_chip.note_chain_reset(now_s);
                }
                dead_chip_was_mining = mining;
                dead_chip_settings = settings;
                let n = (st.chip_count as usize).min(NANO3S_STATUS_MAX_CHIPS);
                let readings: Vec<crate::board::nano3s_dead_chip::ChipReading> = st.chips[..n]
                    .iter()
                    .map(|c| crate::board::nano3s_dead_chip::ChipReading {
                        temp_c: c.temp_c,
                        volt_mv: c.volt_mv,
                        ghsspd: c.ghsspd,
                        spd_dh: c.spd_dh,
                    })
                    .collect();
                use crate::board::nano3s_dead_chip::Action as DeadAction;
                let describe = |chips: &[u8]| {
                    chips
                        .iter()
                        .map(|&i| {
                            let why = crate::board::nano3s_dead_chip::dead_reason(
                                readings.get(i as usize),
                                readings.iter().any(|r| r.ghsspd > 0.0),
                            )
                            .map_or("dead", |r| r.as_str());
                            match readings.get(i as usize) {
                                Some(r) => format!(
                                    "#{i} ({why}: {:.0} C, {:.0} mV, {:.0} GH/s, {:.0} % fail)",
                                    r.temp_c, r.volt_mv, r.ghsspd, r.spd_dh
                                ),
                                None => format!("#{i} ({why})"),
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let action = dead_chip.tick(now_s, &readings, mining);
                match &action {
                    DeadAction::None => {}
                    DeadAction::Recovered => {
                        eprintln!(
                            "[nano3s] dead-chip: all {} chips responding again after recovery (recovered {} time(s))",
                            readings.len(),
                            dead_chip.persisted().recovered_total
                        );
                    }
                    DeadAction::Reinit { chips } => {
                        let p = dead_chip.persisted();
                        eprintln!(
                            "[nano3s] DEAD CHIP: {} for {} status ticks -> chain re-init {}/{} in 30 min",
                            describe(chips),
                            crate::board::nano3s_dead_chip::DEAD_TICKS,
                            p.reinit_at.len(),
                            crate::board::nano3s_dead_chip::MAX_REINITS
                        );
                    }
                    DeadAction::RestartMinerd { chips } => {
                        eprintln!(
                            "[nano3s] DEAD CHIP: {} still dead after chain re-init(s) -> restarting minerd",
                            describe(chips)
                        );
                    }
                    DeadAction::GiveUp { chips } => {
                        eprintln!(
                            "[nano3s] DEAD CHIP: {} still dead after re-init and minerd restart -> automatic recovery stopped; reboot needed",
                            describe(chips)
                        );
                    }
                }
                if action != DeadAction::None {
                    save_dead_chip_state(dead_chip.persisted());
                }
                *DEAD_CHIP_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(dead_chip.status());
                match action {
                    DeadAction::Reinit { .. } => {
                        reinit_chain!("dead-chip");
                        // The re-init changed nothing the settings check
                        // should see; its warmup started above.
                        dead_chip_settings = (last_applied_pll_freq, last_applied_voltage_mv, chip_offset_mhz);
                    }
                    DeadAction::RestartMinerd { .. } => {
                        // The startup script's loop relaunches minerd after
                        // 3 s; the new process opens the IPC afresh and
                        // brings the chain up from RST. If rtos_core does
                        // not answer it, watchdog check 6 reboots.
                        let rc = unsafe { nano3s_ipc_pause() };
                        if rc != 0 {
                            eprintln!("[nano3s] dead-chip: pre-restart nano3s_ipc_pause failed");
                        }
                        write_harness_control("pause");
                        led.off();
                        unsafe { nano3s_ipc_close() };
                        eprintln!("[nano3s] dead-chip: exiting for a supervised restart");
                        std::process::exit(75);
                    }
                    _ => {}
                }
            }

            // Whole-chain stall watch: every loop (it keeps its own clock),
            // with the chain reading only when a fresh STATUS landed.
            {
                let now_s = uptime_secs();
                let n = (st.chip_count as usize).min(NANO3S_STATUS_MAX_CHIPS);
                let fresh = (dead_chip_fresh && status_age_ms <= 60_000).then(|| {
                    crate::board::nano3s_chain_stall::ChainReading {
                        chips: n,
                        no_telemetry: st.chips[..n]
                            .iter()
                            .filter(|c| !(c.temp_c >= 0.0) || !(c.volt_mv > 0.0))
                            .count(),
                        ghsspd: st.ghsspd as f32,
                    }
                });
                if let Some(r) = fresh
                    && r.no_telemetry == 0
                    && r.chips == crate::board::nano3s_chain_stall::CHIPS
                    && st.ghsmm > 1000
                    && !chain_stall.suspected()
                {
                    chain_stall_nominal_ghs = st.ghsmm as f64;
                }
                let expected = (current_difficulty > 0.0)
                    .then(|| current_difficulty * 4_294_967_296.0 / (chain_stall_nominal_ghs * 1e9));
                let mining = !is_idle && !manual_pause && current_task.is_some() && st.paused == 0;
                let was_stalled = chain_stall.persisted().stalled;
                let action = chain_stall.tick(crate::board::nano3s_chain_stall::Sample {
                    now_s,
                    mining,
                    nonces: u64::from(shares_found),
                    job_age_s: last_job_instant.elapsed().as_secs_f64(),
                    expected_nonce_interval_s: expected,
                    fresh,
                });
                use crate::board::nano3s_chain_stall::Action as StallAction;
                let cs = chain_stall.status();
                let why = || {
                    let t: Vec<&str> = cs.last_trigger.iter().map(|s| s.as_str()).collect();
                    format!(
                        "{} (no nonce for {}s, {} chip(s) without telemetry, {} STATUS in {}s)",
                        t.join(", "),
                        cs.last_nonce_age_s.unwrap_or(0),
                        cs.chips_without_telemetry,
                        cs.status_in_window,
                        crate::board::nano3s_chain_stall::STARVED_WINDOW_S
                    )
                };
                match &action {
                    StallAction::None => {}
                    StallAction::Recovered => eprintln!(
                        "[nano3s] chain-stall: chain mining again after recovery (recovered {} time(s))",
                        cs.recovered_total
                    ),
                    StallAction::Reinit => {
                        eprintln!("[nano3s] CHAIN STALL: {} -> chain re-init", why())
                    }
                    StallAction::RestartMinerd => {
                        eprintln!("[nano3s] CHAIN STALL: {} still stalled after re-init -> restarting minerd", why())
                    }
                    StallAction::Reboot => {
                        eprintln!("[nano3s] CHAIN STALL: {} still stalled after minerd restart -> reboot", why())
                    }
                }
                if action != StallAction::None || was_stalled != chain_stall.persisted().stalled {
                    save_chain_stall_state(chain_stall.persisted());
                }
                *CHAIN_STALL_STATUS.lock().unwrap_or_else(|e| e.into_inner()) = Some(cs);
                match action {
                    StallAction::Reinit => {
                        reinit_chain!("chain-stall");
                        dead_chip_settings = (last_applied_pll_freq, last_applied_voltage_mv, chip_offset_mhz);
                    }
                    StallAction::RestartMinerd => {
                        let rc = unsafe { nano3s_ipc_pause() };
                        if rc != 0 {
                            eprintln!("[nano3s] chain-stall: pre-restart nano3s_ipc_pause failed");
                        }
                        write_harness_control("pause");
                        led.off();
                        unsafe { nano3s_ipc_close() };
                        eprintln!("[nano3s] chain-stall: exiting for a supervised restart");
                        std::process::exit(75);
                    }
                    StallAction::Reboot => {
                        // Rate-limited to one per hour by its /data marker;
                        // if suppressed it returns and the flag stays up.
                        request_recovery_reboot("chain_stall");
                    }
                    _ => {}
                }
            }

            // PSU override guard (ixcanaan.12): a power trip, the 97 C
            // backstop or a chip fault while the override is on turns it
            // off, clears the acknowledgment and drops back to the factory
            // envelope -- clock first, then the rail (26 mV steps).
            // Chip fault: judged once per fresh status (not per ~200 ms
            // loop as in .12, which tripped after ~0.6 s) and only after
            // CHIP_FAULT_HOLD_S of wall time. Chips the dead-chip watch is
            // re-initialising are left to it. Power and thermal trips
            // below still revert at once.
            let chip_fault = if psu_profile.override_active() {
                if dead_chip_fresh {
                    let n = (st.chip_count as usize).min(NANO3S_STATUS_MAX_CHIPS);
                    let rates: Vec<(f32, f32)> = st.chips[..n].iter().map(|c| (c.ghsspd, c.spd_dh)).collect();
                    let reading = if status_age_ms <= 60_000 {
                        psu::classify_chips(&rates, CHIP_COUNT, dead_chip.recovering_chips())
                    } else {
                        psu::ChipReading::Unknown
                    };
                    chip_fault_watch.tick(worker_startup_instant.elapsed().as_secs_f64(), reading)
                } else {
                    false
                }
            } else {
                chip_fault_watch.reset();
                false
            };
            if let Some(reason) = psu::revert_reason(
                psu_profile.override_active(),
                power_w,
                effective_safety_w,
                st.temp_max as f64,
                chip_fault,
            ) {
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if let Err(e) = psu::update(|p| p.revert(reason, now_unix)) {
                    eprintln!("[nano3s] psu: could not save {}: {e}", psu::PSU_CONF_PATH);
                }
                chip_fault_watch.reset();
                eprintln!(
                    "[nano3s] PSU OVERRIDE REVERTED ({}): power={power_w:.1}W trip={effective_safety_w:.1}W tmax={:.1}C -> factory envelope",
                    reason.as_str(),
                    st.temp_max
                );
                let safe = psu::safe_domains(last_applied_pll_freq);
                if safe != last_applied_pll_freq {
                    let rc = unsafe { nano3s_ipc_set_mode(safe.as_ptr(), 0) };
                    if rc != 0 {
                        eprintln!("[nano3s] psu revert: nano3s_ipc_set_mode failed");
                    } else {
                        pending_mode = None;
                        last_applied_pll_freq = safe;
                        fit_pll0_target = safe[0];
                        temp_throttle_base_freq = safe;
                        psu_ceiling_freq = safe;
                    }
                }
                let safe_mv = psu::SAFE_RAIL_MAX_MV as i32;
                let over_rail = rail_target().is_some_and(|t| t > safe_mv) || rail_current().is_some_and(|c| c > safe_mv);
                if over_rail {
                    rail_request(safe_mv);
                    last_applied_voltage_mv = Some(safe_mv);
                }
                persist_tuning_set(
                    Some(last_applied_pll_freq),
                    last_applied_voltage_mv.map(|v| v.min(safe_mv).max(0) as u32),
                    None,
                    None,
                );
            }

            // All-modes 97 C backstop. AutoTune and the hashrate search
            // apply their own; this covers manual and preset operation.
            let backstop_now = std::time::Instant::now();
            if (st.temp_max as f64) >= psu::BACKSTOP_TEMP_C
                && !auto_tuner.is_enabled()
                && autotune_hashrate_target_ths.is_none()
                && backstop_now >= next_backstop_check
            {
                let f = auto_tune::backstop_freqs(last_applied_pll_freq);
                if f != last_applied_pll_freq {
                    let rc = unsafe { nano3s_ipc_set_mode(f.as_ptr(), 0) };
                    if rc == 0 {
                        eprintln!(
                            "[nano3s] backstop: tmax {:.1}C >= {:.0}C -- clock {last_applied_pll_freq:?} -> {f:?}",
                            st.temp_max,
                            psu::BACKSTOP_TEMP_C
                        );
                        pending_mode = None;
                        last_applied_pll_freq = f;
                        temp_throttle_base_freq = f;
                        psu_ceiling_freq = f;
                    }
                }
                next_backstop_check = backstop_now + TEMP_TARGET_CHECK_INTERVAL;
            }

            // Unconditional PD-ceiling hard trip -- fires even with no
            // power target configured (manual Live Tuning only), since a
            // weak PSU is a hardware safety concern independent of
            // whether the power-target loop below is in use. When a
            // target IS set, that loop's own check against
            // effective_safety_w already covers this tick, so this only
            // acts when power_target_w is None to avoid double-stepping.
            // Also skipped while autotune owns voltage -- its own block
            // below applies the same effective_safety_w check directly
            // via IPC, and this one writes voltage through a different
            // path (write_tuning_command's control-file round-trip)
            // that would otherwise race it.
            if power_target_w.is_none() && autotune_hashrate_target_ths.is_none() && power_w > effective_safety_w {
                let cur_mv = rail_current().unwrap_or(st.voltage_mv as i32);
                let pll0 = last_applied_pll_freq[0];
                match canaan::safety_trip_decide(power_w, effective_safety_w, cur_mv, pll0) {
                    canaan::FitMove::Rail(new_mv) if new_mv < cur_mv => {
                        eprintln!(
                            "[nano3s] PSU safety trip: power={power_w:.1}W exceeds ceiling={effective_safety_w:.1}W (no power-target configured) cur={cur_mv}mV -> {new_mv}mV (floor {} mV @ {pll0} MHz)",
                            canaan::min_rail_mv_for_pll0(pll0)
                        );
                        rail_request(new_mv);
                        last_applied_voltage_mv = rail_current();
                        if auto_tuner.is_enabled() {
                            auto_tuner.note_external_voltage(new_mv as u16);
                        }
                    }
                    canaan::FitMove::Clock(new_pll0) => {
                        let domains = [new_pll0, new_pll0 + 20, new_pll0 + 40, new_pll0 + 60];
                        eprintln!(
                            "[nano3s] PSU safety trip: power={power_w:.1}W exceeds ceiling={effective_safety_w:.1}W (no power-target configured) clock shed {pll0} -> {new_pll0} MHz (rail {cur_mv} mV at floor)"
                        );
                        let rc = unsafe { nano3s_ipc_set_mode(domains.as_ptr(), 0) };
                        if rc != 0 {
                            eprintln!("[nano3s] PSU safety trip: clock shed nano3s_ipc_set_mode failed");
                        } else {
                            last_applied_pll_freq = domains;
                        }
                    }
                    _ => {}
                }
            }

            last_effective_safety_w = effective_safety_w;
            last_tuner_ceiling_w = tuner_power_ceiling_w as f64;
            if let Some(target_w) = power_target_w
                && power_w > effective_safety_w
            {
                // Hard safety trip -- immediate, ignores the FIT cadence.
                let cur_mv = rail_current().unwrap_or(st.voltage_mv as i32);
                let pll0 = last_applied_pll_freq[0];
                match canaan::safety_trip_decide(power_w, effective_safety_w, cur_mv, pll0) {
                    canaan::FitMove::Rail(new_mv) if new_mv < cur_mv => {
                        eprintln!(
                            "[nano3s] power-target: SAFETY power={power_w:.1}W > {effective_safety_w:.1}W target={target_w:.1}W cur={cur_mv}mV -> {new_mv}mV (floor {} mV @ {pll0} MHz)",
                            canaan::min_rail_mv_for_pll0(pll0)
                        );
                        rail_request(new_mv);
                        last_applied_voltage_mv = rail_current();
                        next_fit = std::time::Instant::now() + canaan::FIT_INTERVAL;
                    }
                    canaan::FitMove::Clock(new_pll0) => {
                        let domains = [new_pll0, new_pll0 + 20, new_pll0 + 40, new_pll0 + 60];
                        eprintln!(
                            "[nano3s] power-target: SAFETY power={power_w:.1}W > {effective_safety_w:.1}W target={target_w:.1}W clock shed {pll0} -> {new_pll0} MHz (rail {cur_mv} mV at floor)"
                        );
                        let rc = unsafe { nano3s_ipc_set_mode(domains.as_ptr(), 0) };
                        if rc != 0 {
                            eprintln!("[nano3s] power-target: SAFETY clock shed nano3s_ipc_set_mode failed");
                        } else {
                            last_applied_pll_freq = domains;
                            next_fit = std::time::Instant::now() + canaan::FIT_INTERVAL;
                        }
                    }
                    _ => {}
                }
            }

            // Temp-target PLL frequency auto-throttle -- see
            // TEMP_TARGET_DEADBAND_C's doc comment. Composes with the PSU
            // frequency-ceiling trip just below via a single combined
            // apply (see that block's doc comment for why) instead of
            // calling nano3s_ipc_set_mode() directly here. Deliberately
            // does NOT update temp_throttle_base_freq -- only a
            // dashboard/API-commanded frequency (the `tune:` arm above)
            // moves that ceiling.
            // Paced by TEMP_TARGET_CHECK_INTERVAL (15s) to prevent analog
            // PLL desync caused by rapid back-to-back frequency shifts.
            let mut temp_candidate: Option<[u32; 4]> = None;
            let temp_now = std::time::Instant::now();
            if temp_now >= next_temp_freq_check {
                if let Some(target_c) = temp_target_c {
                    let temp_max = st.temp_max as f64;
                    if temp_max > 0.0 {
                        let step_mhz = if temp_max >= TEMP_TARGET_EMERGENCY_C {
                            // Hard safety trip -- always allowed, ignores the
                            // dead-band.
                            Some(-TEMP_TARGET_EMERGENCY_STEP_MHZ)
                        } else if temp_max > target_c + TEMP_TARGET_DEADBAND_C {
                            Some(-TEMP_TARGET_STEP_MHZ)
                        } else if temp_max < target_c - TEMP_TARGET_DEADBAND_C {
                            Some(TEMP_TARGET_STEP_MHZ)
                        } else {
                            None
                        };

                        if let Some(step_mhz) = step_mhz {
                            let mut new_freq = last_applied_pll_freq;
                            for i in 0..4 {
                                let candidate = new_freq[i] as i32 + step_mhz;
                                // Respect psu_ceiling_freq too, not just
                                // temp_throttle_base_freq -- live-verified
                                // 2026-09-16 that without this, this recovery
                                // step fights the PSU trip below every tick
                                // (each one unaware of the other's state),
                                // thrashing frequency up and down instead of
                                // settling. Recovering above the PSU ceiling
                                // is only possible once psu_ceiling_freq
                                // itself has recovered that far (see that
                                // block's own stepping).
                                let ceiling = temp_throttle_base_freq[i].min(psu_ceiling_freq[i]) as i32;
                                new_freq[i] = candidate.clamp(TEMP_TARGET_MIN_MHZ as i32, ceiling) as u32;
                            }
                            if new_freq != last_applied_pll_freq {
                                eprintln!(
                                    "[nano3s] temp-target (paced): temp_max={temp_max:.1}C target={target_c:.1}C freq={last_applied_pll_freq:?} -> {new_freq:?}"
                                );
                                temp_candidate = Some(new_freq);
                                next_temp_freq_check = temp_now + TEMP_TARGET_CHECK_INTERVAL;
                            }
                        }
                    }
                }
            }

            // PSU power-ceiling PLL frequency floor-extension -- once the
            // power-target safety trip's voltage stepping above has
            // bottomed out at POWER_TARGET_MIN_MV, voltage alone can no
            // longer bring power under effective_safety_w. Steps
            // frequency down the same way the temp-target throttle does
            // above (same step size/floor, for consistency), tracked in
            // its own psu_ceiling_freq. The temp-target block above
            // clamps its own recovery to `.min(psu_ceiling_freq)`, so it
            // can only climb back up as fast as this ceiling itself
            // recovers -- live-verified 2026-09-16 that without that
            // cross-reference, the two throttles fight every tick
            // (temp-throttle recovering toward temp_throttle_base_freq
            // with no visibility into why PSU just clamped down),
            // thrashing frequency instead of settling.
            // Canaan's rail floor is 3210 mV, far below where this chain
            // hashes, and near the top of the V/F line 26 mV barely moves
            // power (High: ~108 W at both 3808 and 3756 on test.12b). So
            // the clock steps too once three status ticks in a row (~45 s)
            // stayed over the trip despite the voltage steps.
            if power_w > effective_safety_w {
                psu_over_ticks = psu_over_ticks.saturating_add(1);
            } else {
                psu_over_ticks = 0;
            }
            let voltage_at_floor = rail_current().unwrap_or(st.voltage_mv as i32) <= canaan::FIT_MIN_MV
                || psu_over_ticks >= 3;
            let psu_freq_now = std::time::Instant::now();
            if psu_freq_now >= next_psu_freq_check {
                if voltage_at_floor && power_w > effective_safety_w {
                    for i in 0..4 {
                        let candidate = psu_ceiling_freq[i] as i32 - TEMP_TARGET_STEP_MHZ;
                        psu_ceiling_freq[i] =
                            candidate.clamp(TEMP_TARGET_MIN_MHZ as i32, temp_throttle_base_freq[i] as i32) as u32;
                    }
                    next_psu_freq_check = psu_freq_now + PSU_FREQ_CHECK_INTERVAL;
                } else if power_w < effective_safety_w - POWER_TARGET_DEADBAND_W {
                    for i in 0..4 {
                        let candidate = psu_ceiling_freq[i] as i32 + TEMP_TARGET_STEP_MHZ;
                        psu_ceiling_freq[i] =
                            candidate.clamp(TEMP_TARGET_MIN_MHZ as i32, temp_throttle_base_freq[i] as i32) as u32;
                    }
                    next_psu_freq_check = psu_freq_now + PSU_FREQ_CHECK_INTERVAL;
                }
            }
            let mut psu_candidate: Option<[u32; 4]> = None;
            {
                let mut clamped = last_applied_pll_freq;
                for i in 0..4 {
                    clamped[i] = clamped[i].min(psu_ceiling_freq[i]);
                }
                if clamped != last_applied_pll_freq {
                    eprintln!(
                        "[nano3s] PSU freq-ceiling: power={power_w:.1}W ceiling={effective_safety_w:.1}W freq={last_applied_pll_freq:?} -> {clamped:?}"
                    );
                    psu_candidate = Some(clamped);
                }
            }

            // Hashrate-mode autotune -- see AUTOTUNE_LEVEL_STEP's doc
            // comment for the full search design. Mutually exclusive
            // with power-target/temp-target (both force-disabled when
            // this is enabled -- see the autotune_hashrate: match arm,
            // and manual tune:/power_target:/temp_target: commands
            // disable this in turn), but still respects the PSU
            // frequency ceiling via the combined apply below, and its
            // own hard safety checks (the device's effective power
            // ceiling, and this level's own interpolated temp limit)
            // always override its search direction.
            let mut autotune_candidate: Option<[u32; 4]> = None;
            if let Some(target_ths) = autotune_hashrate_target_ths {
                let (_, _, limit_c) = level_to_freq_voltage_limit(autotune_level);
                let temp_max = st.temp_max as f64;
                let now = std::time::Instant::now();

                let forced_down = if now < next_autotune_forced_check {
                    false
                } else if power_w > effective_safety_w {
                    autotune_level = (autotune_level - AUTOTUNE_LEVEL_STEP).max(0.0);
                    eprintln!(
                        "[nano3s] autotune: power={power_w:.1}W exceeds {effective_safety_w:.1}W ceiling -- level -> {autotune_level:.2}"
                    );
                    true
                } else if temp_max > 0.0 && temp_max >= limit_c {
                    autotune_level = (autotune_level - AUTOTUNE_LEVEL_STEP).max(0.0);
                    eprintln!(
                        "[nano3s] autotune: temp_max={temp_max:.1}C exceeds this level's {limit_c:.1}C limit -- level -> {autotune_level:.2}"
                    );
                    true
                } else {
                    false
                };

                if forced_down {
                    next_autotune_check = now + AUTOTUNE_CHECK_INTERVAL;
                    next_autotune_forced_check = now + AUTOTUNE_FORCED_STEP_COOLDOWN;
                    persist_autotune_level(autotune_level);
                } else if now >= next_autotune_check {
                    let current_ths = st.ghsmm as f64 / 1000.0;
                    if current_ths < target_ths - AUTOTUNE_HASHRATE_DEADBAND_THS {
                        autotune_level = (autotune_level + AUTOTUNE_LEVEL_STEP).min(AUTOTUNE_LEVEL_MAX);
                        autotune_over_ticks = 0;
                        eprintln!(
                            "[nano3s] autotune: hashrate={current_ths:.2}TH/s under target={target_ths:.2}TH/s -- level -> {autotune_level:.2}"
                        );
                        persist_autotune_level(autotune_level);
                    } else if current_ths > target_ths + AUTOTUNE_HASHRATE_DEADBAND_ABOVE_THS {
                        autotune_over_ticks += 1;
                        if autotune_over_ticks >= AUTOTUNE_HASHRATE_DOWN_CONFIRM_TICKS {
                            autotune_level = (autotune_level - AUTOTUNE_LEVEL_STEP).max(0.0);
                            autotune_over_ticks = 0;
                            eprintln!(
                                "[nano3s] autotune: hashrate={current_ths:.2}TH/s comfortably over target={target_ths:.2}TH/s for {AUTOTUNE_HASHRATE_DOWN_CONFIRM_TICKS} ticks -- level -> {autotune_level:.2}"
                            );
                            persist_autotune_level(autotune_level);
                        }
                    } else {
                        autotune_over_ticks = 0;
                    }
                    next_autotune_check = now + AUTOTUNE_CHECK_INTERVAL;
                }

                let (mut new_freq, new_volt, _) = level_to_freq_voltage_limit(autotune_level);
                // Clamp against psu_ceiling_freq directly rather than
                // relying on the fold below to catch it via
                // psu_candidate -- psu_candidate only fires (Some) when
                // it differs from last_applied_pll_freq, so if autotune
                // jumps straight past a ceiling that last_applied_pll_freq
                // hadn't reached yet, psu_candidate would stay None and
                // silently fail to constrain it.
                for i in 0..4 {
                    new_freq[i] = new_freq[i].min(psu_ceiling_freq[i]);
                }
                if new_freq != last_applied_pll_freq {
                    autotune_candidate = Some(new_freq);
                }
                if Some(new_volt as i32) != last_applied_voltage_mv {
                    let rc = rail_request(new_volt as i32);
                    if rc != 0 {
                        eprintln!("[nano3s] autotune: nano3s_ipc_set_voltage_raw failed");
                    } else {
                        last_applied_voltage_mv = Some(new_volt as i32);
                    }
                }
            }

            // Combined apply -- elementwise min of whichever candidate(s)
            // fired this tick (a throttle that didn't fire this tick
            // contributes no constraint here, since its own state --
            // temp_throttle_base_freq / psu_ceiling_freq -- already
            // carries forward independently for next tick).
            let combined = [temp_candidate, psu_candidate, autotune_candidate]
                .into_iter()
                .flatten()
                .fold(None::<[u32; 4]>, |acc, cand| {
                    Some(match acc {
                        Some(mut m) => {
                            for i in 0..4 {
                                m[i] = m[i].min(cand[i]);
                            }
                            m
                        }
                        None => cand,
                    })
                });
            if let Some(new_freq) = combined
                && new_freq != last_applied_pll_freq
            {
                let rc = unsafe { nano3s_ipc_set_mode(new_freq.as_ptr(), 0) };
                if rc != 0 {
                    eprintln!("[nano3s] frequency-throttle: nano3s_ipc_set_mode failed");
                } else {
                    last_applied_pll_freq = new_freq;
                }
            }

            // Publish telemetry to the REST API's board registry. Modeled
            // as one HashThread == one ThreadTelemetry entry (the whole
            // 12-chip chain is a single HashThread).
            // AutoTune tick. Runs AFTER the PSU safety trip, temp-target,
            // PSU freq-ceiling and combined frequency apply above, so it
            // observes whatever they just did (last_applied_* are current)
            // instead of fighting it.
            if auto_tuner.is_enabled() {
                auto_tuner.set_power_ceiling(tuner_power_ceiling_w);
                // Instantaneous trip 3 % over the continuous ceiling (133.9 W
                // at 130 W), never above the PSU trip, so INA226 ripple at the
                // cap doesn't fire an emergency back-off every few ticks. The
                // override path already used 1.03x; the factory one now does too.
                auto_tuner.set_power_safety(Some((effective_safety_w as f32).min(tuner_power_ceiling_w * 1.03)));
                if auto_tuner.tick_due(std::time::Instant::now()) && status_age_ms <= 60_000 {
                    if !is_idle && !manual_pause && current_task.is_some() && st.paused != 0 {
                        consecutive_paused_ticks += 1;
                        if consecutive_paused_ticks == 8 {
                            eprintln!(
                                "[nano3s] Core 1 stuck paused ({} ticks, ~2 min) while mining -- retrying resume_from_idle()",
                                consecutive_paused_ticks
                            );
                            resume_from_idle();
                        } else if consecutive_paused_ticks >= 20 {
                            if std::time::Instant::now() >= next_recovery_attempt {
                                next_recovery_attempt = std::time::Instant::now() + Duration::from_secs(60);
                                eprintln!(
                                    "[nano3s] Core 1 permanently stuck paused ({} ticks, ~5 min) -- escalating to recovery reboot",
                                    consecutive_paused_ticks
                                );
                                request_recovery_reboot("core1_stuck_paused_5min");
                            }
                        }
                    } else {
                        consecutive_paused_ticks = 0;
                    }

                    let volt_now = last_applied_voltage_mv.map(|v| v.max(0) as u32).unwrap_or(st.voltage_mv);
                    let cmds: Vec<AutoTuneCmd> = if (st.temp_max as f64) >= auto_tune::BACKSTOP_TEMP_C {
                        let f = auto_tune::backstop_freqs(last_applied_pll_freq);
                        eprintln!(
                            "[nano3s] auto-tune: {:.1}C backstop ({:.0}C) -- emergency clock drop {last_applied_pll_freq:?} -> {f:?}",
                            st.temp_max,
                            auto_tune::BACKSTOP_TEMP_C
                        );
                        vec![AutoTuneCmd::SetMode(f)]
                    } else if !is_idle && !manual_pause && st.paused == 0 && current_task.is_some()
                        && let Some(m) = auto_tune::metrics_from_readings(
                            st.temp_max,
                            power_w,
                            st.ghsspd,
                            last_applied_pll_freq[0],
                            volt_now,
                            st.spd_dh,
                        )
                    {
                        auto_tuner.evaluate(&m)
                    } else {
                        Vec::new()
                    };
                    // Chip-temp fan loop: runs every AutoTune tick even when the
                    // tuner had no metrics (missing temp -> 100 %). It is the
                    // only source of fan writes, so at most one per tick.
                    let mut cmds = cmds;
                    sync_manual_fan_with_tuner(&mut auto_tuner);
                    let fan_temp = Some(st.temp_max).filter(|t| *t > 0.0);
                    cmds.extend(auto_tuner.fan_tick(fan_temp));
                    for cmd in cmds {
                        match cmd {
                            AutoTuneCmd::SetMode(f) if rail_rising() => {
                                // The V/F window raised the rail first; the
                                // clock follows once it has arrived.
                                pending_mode = Some(f);
                                last_applied_pll_freq = f;
                            fit_pll0_target = f[0];
                                temp_throttle_base_freq = f;
                                psu_ceiling_freq = f;
                                persist_tuning_set(Some(f), None, None, None);
                                eprintln!("[nano3s] auto-tune: SET_MODE pll_freq={f:?} queued behind the rail climb");
                            }
                            AutoTuneCmd::SetMode(f) => {
                                pending_mode = None;
                                let rc = unsafe { nano3s_ipc_set_mode(f.as_ptr(), 0) };
                                if rc != 0 {
                                    eprintln!("[nano3s] auto-tune: nano3s_ipc_set_mode failed");
                                } else {
                                    eprintln!("[nano3s] auto-tune: SET_MODE pll_freq={f:?}");
                                    last_applied_pll_freq = f;
                            fit_pll0_target = f[0];
                                    // Keep both ceilings at the new clock so
                                    // neither clamps it back to a stale one.
                                    temp_throttle_base_freq = f;
                                    psu_ceiling_freq = f;
                                    persist_tuning_set(Some(f), None, None, None);
                                }
                            }
                            AutoTuneCmd::SetVoltage(mv) => {
                                let rc = rail_request(mv);
                                if rc != 0 {
                                    eprintln!("[nano3s] auto-tune: nano3s_ipc_set_voltage_raw failed");
                                } else {
                                    eprintln!("[nano3s] auto-tune: SET_VOLTAGE_RAW target_mv={mv}");
                                    last_applied_voltage_mv = Some(mv);
                                    persist_tuning_set(None, Some(mv as u32), None, None);
                                }
                            }
                            AutoTuneCmd::Fan(t) => {
                                eprintln!("[nano3s] auto-tune: harness {t}");
                                write_harness_control(t);
                            }
                            AutoTuneCmd::FanManual(d) => {
                                eprintln!("[nano3s] auto-tune: fan:manual,{d} (temp_max {:.1}C)", st.temp_max);
                                write_harness_control(&format!("fan:manual,{d}"));
                            }
                            AutoTuneCmd::ReinitChain => {
                                eprintln!("[nano3s] auto-tune: chain re-init requested (stalled hashrate)");
                                reinit_chain!("auto-tune");
                            }
                            AutoTuneCmd::RebootRecovery => {
                                if std::time::Instant::now() >= next_recovery_attempt {
                                    next_recovery_attempt = std::time::Instant::now() + Duration::from_secs(60);
                                    eprintln!("[nano3s] auto-tune: unrecoverable warmup stall -- escalating to recovery reboot");
                                    request_recovery_reboot("warmup_stall_unresolved");
                                }
                            }
                        }
                    }
                    // Auto-engage: if AutoTune is enabled (either locked or continuous dynamic tuning is active),
                    // operating thermals have settled, and chip tuning has not been explicitly disabled,
                    // automatically instantiate the per-chip tuner if absent.
                    // Profiles and targets alike: once the tuner has locked, or
                    // all the time with continuous tuning on (Grant: continuous
                    // means "find the best per chip"). A tuner step that moves
                    // the base point interrupts the trial (chip_base below).
                    let chip_tune_allowed = auto_tuner.is_locked() || (auto_tuner.is_enabled() && persisted_tuning.continuous);
                    if chip_tuner.is_none() && chip_tune_allowed && persisted_tuning.chip_tune {
                        eprintln!("[nano3s] auto-engaging per-chip tuner (locked={} continuous={})", auto_tuner.is_locked(), persisted_tuning.continuous);
                        chip_tuner = Some(new_chip_tuner(auto_tuner.choice(), chip_offset_mhz));
                    }

                    if let Some(ct) = chip_tuner.as_mut() {
                        let base = (last_applied_pll_freq[0], last_applied_voltage_mv);
                        let ready = chip_tune_allowed && chip_base == Some(base);
                        if !ready && chip_base.is_some() {
                            ct.interrupt();
                        }
                        chip_base = chip_tune_allowed.then_some(base);
                        // A partial or zeroed status (startup, a missed read)
                        // would look like dead chips; skip the tick.
                        let complete = st.chip_count as usize >= CHIP_COUNT && st.ghsspd > 0;
                        if ready && complete {
                            ct.set_power_cap_w(auto_tuner.power_cap_w());
                            let mut m = ChipMetrics {
                                chip_ghs: [0.0; CHIP_COUNT],
                                chip_fail_pct: [0.0; CHIP_COUNT],
                                board_ths: st.ghsspd as f32 / 1000.0,
                                board_w: power_w as f32,
                                temp_max_c: st.temp_max,
                            };
                            for (i, c) in st.chips.iter().take(CHIP_COUNT).enumerate() {
                                m.chip_ghs[i] = c.ghsspd;
                                m.chip_fail_pct[i] = c.spd_dh;
                            }
                            ct.tick(&m);
                        }
                        // The firmware follows the tuner (a failed send is
                        // retried next tick); only judged offsets are
                        // persisted, so a reboot never lands on a trial.
                        // No chip across 384 MHz on a rail below the 3964 mV
                        // High floor; a capped trial just shows no gain.
                        let want = canaan::cap_offsets_for_rail(
                            last_applied_pll_freq[0],
                            ct.offsets(),
                            last_applied_voltage_mv.unwrap_or(canaan::RTOS_BRINGUP_MV),
                        );
                        send_chip_offsets(want, &mut chip_offset_mhz, ct.last_event());
                        let committed = ct.committed_offsets();
                        if committed != persisted_chip_offsets {
                            persist_chip_offsets(committed);
                            persisted_chip_offsets = committed;
                        }
                        let phase = match (ready, ct.phase()) {
                            (false, _) => "waiting",
                            (true, ChipPhase::Baseline) => "baseline",
                            (true, ChipPhase::Trial { .. }) => "trial",
                            (true, ChipPhase::Converged) => "converged",
                        };
                        auto_tuner.set_chip_status(Some(ChipTuneStatus {
                            phase: phase.to_owned(),
                            last_event: ct.last_event().to_owned(),
                            offsets_mhz: ct.offsets().to_vec(),
                        }));
                    } else if !persisted_tuning.chip_tune
                        && persisted_chip_offsets == [0i16; CHIP_COUNT]
                        && chip_offset_mhz != [0i16; CHIP_COUNT]
                    {
                        send_chip_offsets(
                            [0i16; CHIP_COUNT],
                            &mut chip_offset_mhz,
                            "retry zeroed chip offsets",
                        );
                    }
                    auto_tuner.publish(Some(TuneSetpoint {
                        frequency_mhz: last_applied_pll_freq[0] as f32,
                        core_voltage_mv: last_applied_voltage_mv.unwrap_or(st.voltage_mv as i32).max(0) as u16,
                    }));
                    let mem = auto_tuner.profile().zip(auto_tuner.memory());
                    if mem != last_auto_memory && (mem.is_some() || auto_tuner.profile().is_some()) {
                        persist_auto_memory(mem);
                        last_auto_memory = mem;
                    }
                    let tmem = auto_tuner.target().zip(auto_tuner.memory());
                    if tmem.is_some() && tmem != last_target_memory {
                        persist_target_memory(tmem);
                        last_target_memory = tmem;
                    }
                }
            }

            telemetry_tx.send_modify(|t| {
                t.threads = vec![ThreadTelemetry {
                    name: "chain".into(),
                    hashrate: (st.ghsmm as u64).saturating_mul(1_000_000_000),
                    is_active: current_task.is_some() && st.paused == 0,
                }];
                t.temperatures = vec![
                    TemperatureSensor {
                        name: "asic".into(),
                        temperature: if st.temp_avg > 0.0 {
                            Some(Temperature::from_celsius(st.temp_avg))
                        } else {
                            None
                        },
                    },
                    TemperatureSensor {
                        name: "outlet".into(),
                        temperature: read_outlet_temp_c()
                            .map(|c| Temperature::from_celsius(c as f32)),
                    },
                ];
                t.powers = vec![
                    PowerMeasurement {
                        name: "core".into(),
                        voltage_v: Some(st.voltage_mv as f32 / 1000.0),
                        current_a: if last_current_a > 0.0 {
                            Some(last_current_a as f32)
                        } else {
                            None
                        },
                        power_w: if last_power_w > 0.0 {
                            Some(last_power_w as f32)
                        } else {
                            None
                        },
                    },
                    // Real USB-C PD input rail (INA226 bus voltage) --
                    // distinct from "core" above, whose voltage_v is the
                    // ASIC core rail (~3.5V) despite sharing the same
                    // INA226 current/power reading. See
                    // pd_ceiling_w_for_voltage's doc comment for how this
                    // voltage is used to classify the PD contract.
                    PowerMeasurement {
                        name: "input".into(),
                        voltage_v: if last_bus_v > 0.0 { Some(last_bus_v as f32) } else { None },
                        current_a: if last_current_a > 0.0 {
                            Some(last_current_a as f32)
                        } else {
                            None
                        },
                        power_w: if last_power_w > 0.0 {
                            Some(last_power_w as f32)
                        } else {
                            None
                        },
                    },
                ];
                t.fans = read_fan_status().into_iter().collect();
            });

            // Full per-chip + chain-wide detail snapshot for the
            // dashboard's Info page (GET /nano3s-detail).
            let (shares_accepted, shares_rejected) =
                crate::job_source::stratum_v1::share_accept_reject_counts();
            if last_applied_pll_freq[0] != chip_targets.base_mhz {
                chip_targets.set_base(last_applied_pll_freq[0]);
            }
            let now = std::time::Instant::now();
            let chips: Vec<Nano3sChipDetail> = (0..st.chip_count as usize)
                .filter(|&i| i < NANO3S_STATUS_MAX_CHIPS)
                .map(|i| {
                    let c = &st.chips[i];
                    hw_windows[i].push(crate::board::nano3s_chip_station::ChipSample {
                        at: now,
                        fail_rate_pct: c.spd_dh,
                        nonce_data: c.nonce_data,
                        nonce_timeout: c.nonce_timeout,
                        ghsspd: c.ghsspd,
                    });
                    let theo = crate::board::nano3s_chip_station::theo_ghs(c.pll_cnt, c.pll_freq);
                    Nano3sChipDetail {
                        chip: i as u8,
                        temp_c: c.temp_c,
                        volt_mv: c.volt_mv,
                        pll_cnt: c.pll_cnt,
                        pll_freq: c.pll_freq,
                        nonce_timeout: c.nonce_timeout,
                        nonce_heartbeat: c.nonce_heartbeat,
                        nonce_data: c.nonce_data,
                        ghsspd: c.ghsspd,
                        spd_dh: c.spd_dh,
                        theo_ghs: theo,
                        hw_count: hw_windows[i].hw_count(),
                        hw_1m_rate_pct: hw_windows[i].hw_1m_rate_pct(),
                        hw_1m_count: hw_windows[i].hw_1m_count(),
                        saved_mhz: chip_targets.saved_mhz[i],
                        applied_mhz: chip_targets.applied_mhz[i],
                        dirty: chip_targets.saved_mhz[i] != chip_targets.applied_mhz[i],
                    }
                })
                .collect();
            // If the chain totals arrived as 0 but per-chip SmartSpeed is
            // populated, fill them from the chips (seen on /nano3s-detail).
            let chip_ghs: f32 = chips.iter().map(|c| c.ghsspd).sum();
            let detail_ghsspd = if st.ghsspd == 0 && chip_ghs > 0.0 {
                chip_ghs.round() as u32
            } else {
                st.ghsspd
            };
            let detail_spd_dh = if st.spd_dh == 0.0
                && !chips.is_empty()
                && chips.iter().any(|c| c.spd_dh > 0.0)
            {
                chips.iter().map(|c| c.spd_dh).sum::<f32>() / chips.len() as f32
            } else {
                st.spd_dh
            };
            let detail = Nano3sDetail {
                ipc_connected: ipc_ok,
                paused: st.paused != 0,
                asics_total: st.asics_total,
                ghsmm: st.ghsmm,
                ghsspd: detail_ghsspd,
                spd_dh: detail_spd_dh,
                temp_avg: st.temp_avg,
                temp_max: st.temp_max,
                pll_freq_commanded: st.pll_freq,
                voltage_mv_commanded: st.voltage_mv,
                chip_offset_mhz,
                err_crc: st.err_crc,
                nonce_read_err: st.nonce_read_err,
                nonce_bad_len: st.nonce_bad_len,
                nonce_overflow: st.nonce_overflow,
                regread_err: st.regread_err,
                chips,
                ina_bus_v: last_bus_v,
                ina_current_a: last_current_a,
                ina_power_w: last_power_w,
                shares_found,
                shares_accepted,
                shares_rejected,
                difficulty: current_difficulty,
                job_id: current_job_id,
                best_share_diff: *BEST_SHARE_DIFF.lock().unwrap_or_else(|e| e.into_inner()),
                dead_chip: dead_chip.status(),
                chain_stall: chain_stall.status(),
            };
            if let Ok(mut d) = NANO3S_DETAIL.lock() {
                *d = Some(detail.clone());
            }
            {
                use crate::board::nano3s_chip_station::{
                    ChipTargetRow, ChipTargetsResponse, nonce_ratio_pct, temp_headroom_c,
                };
                let rows: Vec<ChipTargetRow> = detail
                    .chips
                    .iter()
                    .map(|c| {
                        let theo = c.theo_ghs;
                        let eff_pct = (theo > 0.0).then_some((c.ghsspd / theo) * 100.0);
                        ChipTargetRow {
                            index: c.chip,
                            addr: format!("0x{:02X}", c.chip),
                            series_stage: c.chip + 1,
                            volt_mv: c.volt_mv,
                            temp_c: c.temp_c,
                            temp_headroom_c: temp_headroom_c(c.temp_c),
                            pll_cnt: c.pll_cnt,
                            pll_freq: c.pll_freq,
                            theo_ghs: theo,
                            eff_ghs: c.ghsspd,
                            eff_pct,
                            nonce_data: c.nonce_data,
                            nonce_timeout: c.nonce_timeout,
                            nonce_heartbeat: c.nonce_heartbeat,
                            nonce_ratio_pct: nonce_ratio_pct(c.nonce_data, c.nonce_timeout),
                            hw_rate_pct: c.spd_dh,
                            hw_count: c.hw_count,
                            hw_1m_rate_pct: c.hw_1m_rate_pct,
                            hw_1m_count: c.hw_1m_count,
                            active_mhz: {
                                let measured = c.pll_freq[0] as u32;
                                let applied = c.applied_mhz;
                                if applied > 0 && measured.abs_diff(applied) > 1 {
                                    applied
                                } else if measured > 0 {
                                    measured
                                } else {
                                    applied
                                }
                            },
                            target_mhz: c.applied_mhz,
                            saved_mhz: c.saved_mhz,
                            applied_mhz: c.applied_mhz,
                            dirty: c.dirty,
                            hash_spark: hw_windows[c.chip as usize].hash_spark(),
                            fail_spark: hw_windows[c.chip as usize].fail_spark(),
                        }
                    })
                    .collect();
                let eff_ghs: f32 = rows.iter().map(|c| c.eff_ghs).sum();
                let hw_count = rows.iter().map(|c| c.hw_count).sum();
                let nonces = rows.iter().map(|c| c.nonce_data).sum();
                let hw_rate = if rows.is_empty() {
                    0.0
                } else {
                    rows.iter().map(|c| c.hw_rate_pct).sum::<f32>() / rows.len() as f32
                };
                let efficiency_jth = if eff_ghs > 0.0 && last_power_w > 0.0 {
                    Some(last_power_w / (eff_ghs as f64 / 1000.0))
                } else {
                    None
                };
                let snap = ChipTargetsResponse {
                    temp_limit_c: crate::board::nano3s_chip_station::TEMP_LIMIT_C,
                    base_mhz: chip_targets.base_mhz,
                    pll_freq_commanded: last_applied_pll_freq,
                    voltage_mv_commanded: last_applied_voltage_mv.unwrap_or(0).max(0) as u32,
                    dirty: chip_targets.dirty(),
                    power_w: (last_power_w > 0.0).then_some(last_power_w),
                    efficiency_jth,
                    temp_avg_c: st.temp_avg,
                    temp_max_c: st.temp_max,
                    hw_rate_pct: hw_rate,
                    hw_count,
                    nonces,
                    chips: rows,
                };
                if let Ok(mut g) = CHIP_TARGETS_SNAP.lock() {
                    *g = Some(snap);
                }
            }
        }
        write_live_status(ipc_ok, current_job_id, shares_found, is_idle, &st, last_power_w, current_difficulty);

        {
            let ov = *LED_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
            anim.sync_effect(ov.effect);
            match ov.effect {
                LedEffect::Auto => {
                    led.set_all(if !ipc_ok {
                        led_color::FAULT
                    } else if is_idle || manual_pause {
                        led_color::IDLE
                    } else if current_task.is_some() {
                        led_color::HASHING
                    } else {
                        led_color::INITIALIZING
                    });
                }
                LedEffect::Off => led.off(),
                LedEffect::Solid => led.set_all(scale_color(ov.color, ov.brightness as f32 / 255.0)),
                _ => led.set(anim.frame(ov)),
            }
        }

        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn retired_display_pages_fall_back_to_mujina_logo() {
        use super::{is_valid_page, page_alias};
        for p in ["karpuz", "ixlogo", " karpuz\n"] {
            assert_eq!(page_alias(p), "mujina-logo", "{p:?}");
            assert!(is_valid_page(page_alias(p)));
            assert!(!is_valid_page(p), "{p:?} is no longer a page of its own");
        }
        for p in ["mujina-logo", "nano3s", "plasma", "ip"] {
            assert_eq!(page_alias(p), p);
            assert!(is_valid_page(p));
        }
    }

    use super::*;

    #[test]
    fn dynamic_extranonce2_coinbase_and_share_construction() {
        let (tx, _rx) = mpsc::channel(1);
        let cases: &[(u8, usize, u32, u32, &[u8])] = &[
            // (en2_size, expected_coinbase_len, nonce2, en2_high, expected_en2_bytes)
            (3, 42 + 0 + 3 + 42, 0x123456, 0, &[0x56, 0x34, 0x12]),
            (4, 42 + 4 + 4 + 42, 0x12345678, 0, &[0x78, 0x56, 0x34, 0x12]),
            (6, 42 + 0 + 6 + 42, 0x12345678, 0x00000001, &[0x78, 0x56, 0x34, 0x12, 0x01, 0x00]),
            (8, 42 + 4 + 8 + 42, 0x12345678, 0x9abcdef0, &[0x78, 0x56, 0x34, 0x12, 0xf0, 0xde, 0xbc, 0x9a]),
            // Stratum V2 extended channel slot wider than 8 bytes: zero pad, then the same 8-byte tail.
            (16, 42 + 4 + 16 + 42, 0x12345678, 0x9abcdef0, &[0, 0, 0, 0, 0, 0, 0, 0, 0x78, 0x56, 0x34, 0x12, 0xf0, 0xde, 0xbc, 0x9a]),
        ];

        for &(en2_size, exp_len, nonce2, en2_high, exp_bytes) in cases {
            let en1 = if en2_size == 3 || en2_size == 6 { vec![] } else { vec![0xaa, 0xbb, 0xcc, 0xdd] };
            let ctx = JobContext {
                version_base: bitcoin::block::Version::from_consensus(0x20000000),
                prev_blockhash: bitcoin::BlockHash::all_zeros(),
                bits: bitcoin::pow::CompactTarget::from_consensus(0x180222f9),
                coinbase1: vec![0x11; 42],
                coinbase2: vec![0x22; 42],
                extranonce1: en1,
                en2_size,
                en2_high,
                merkle_branches: vec![bitcoin::TxMerkleNode::all_zeros()],
                ntime: 1700000000,
                share_target: bitcoin::pow::Target::MAX,
                share_tx: tx.clone(),
                vmask_candidates: [0x20000000; 8],
            };

            // Test merkle root computation runs and does not panic
            let root = compute_merkle_root_for_nonce2(&ctx, nonce2);
            assert_ne!(root, bitcoin::TxMerkleNode::all_zeros());

            // Test share building reproduces exact Extranonce2 bytes and width
            let (share, _passed) = verify_and_build_share(&ctx, nonce2, 0x99999999, 0);
            let share_en2 = share.extranonce.expect("share must have extranonce");
            assert_eq!(share_en2.width(), en2_size as usize, "extranonce size mismatch");
            assert_eq!(Vec::<u8>::from(share_en2), exp_bytes, "serialized bytes mismatch");
        }
    }


    /// Regression: CKPool (Stratum V2) rejected every Nano share as
    /// `difficulty-too-low`. The SV2 source submitted `share.nonce`
    /// unswapped, so the pool rebuilt a different header than the chip hashed.
    /// Runs shares built exactly as the Nano builds them through the real
    /// SV2 mapping and wire encoding, then through the pool-side
    /// `ExtendedChannel::validate_share`.
    #[test]
    fn sv2_shares_validate_against_pool_side_channel() {
        use bitcoin::hashes::Hash as _;
        use stratum_apps::stratum_core::binary_sv2::{B064KOwned, Seq0255Owned, Sv2OptionOwned, U256Owned};
        use stratum_apps::stratum_core::channels_sv2::client::extended::ExtendedChannel;
        use stratum_apps::stratum_core::channels_sv2::extranonce_manager::ExtranoncePrefix;
        use stratum_apps::stratum_core::mining_sv2::{NewExtendedMiningJobOwned, SetNewPrevHashOwned};

        // Share target: top byte zero, so roughly 1 in 256 hashes qualify.
        let mut tb = [0xffu8; 32];
        tb[0] = 0;
        let pool_target = bitcoin::pow::Target::from_be_bytes(tb);

        // (rollable extranonce size, pool-assigned prefix length)
        for &(en2_size, prefix_len) in &[(4u8, 2usize), (8, 4), (8, 8), (16, 4)] {
            let prefix: Vec<u8> = (0..prefix_len as u8).map(|i| 0xa0 + i).collect();
            let prev_bytes: [u8; 32] = core::array::from_fn(|i| (i as u8).wrapping_mul(7).wrapping_add(1));
            let branches: Vec<[u8; 32]> = (0..3u8).map(|i| [0x40 + i; 32]).collect();
            let ntime = 1_700_000_000u32;
            let nbits = 0x1d00ffffu32;

            // A real coinbase transaction (the pool deserializes it):
            // version, 1 null-prevout input, scriptSig = 4-byte tag + prefix +
            // extranonce + 3-byte tag, 1 output, locktime.
            let script_len = 4 + prefix_len + en2_size as usize + 3;
            let mut coinbase1 = vec![2, 0, 0, 0, 1];
            coinbase1.extend_from_slice(&[0u8; 32]);
            coinbase1.extend_from_slice(&[0xff; 4]);
            coinbase1.push(script_len as u8);
            coinbase1.extend_from_slice(&[0x03, 0x01, 0x02, 0x03]);
            let mut coinbase2 = vec![0x2f, 0x6d, 0x2f];
            coinbase2.extend_from_slice(&[0xff; 4]);
            coinbase2.push(1);
            coinbase2.extend_from_slice(&5_000_000_000u64.to_le_bytes());
            coinbase2.push(22);
            coinbase2.extend_from_slice(&[0x00, 0x14]);
            coinbase2.extend_from_slice(&[0x77; 20]);
            coinbase2.extend_from_slice(&[0; 4]);

            let (tx, _rx) = mpsc::channel(1);
            let ctx = JobContext {
                version_base: bitcoin::block::Version::from_consensus(0x20000000),
                prev_blockhash: bitcoin::BlockHash::from_byte_array(prev_bytes),
                bits: bitcoin::pow::CompactTarget::from_consensus(nbits),
                coinbase1,
                coinbase2,
                extranonce1: prefix.clone(),
                en2_size,
                en2_high: 0x5566_7788,
                merkle_branches: branches
                    .iter()
                    .map(|b| bitcoin::TxMerkleNode::from_byte_array(*b))
                    .collect(),
                ntime,
                share_target: pool_target,
                share_tx: tx,
                vmask_candidates: [
                    0x2000_0000,
                    0x2000_2000,
                    0x2000_4000,
                    0x2000_6000,
                    0x2000_8000,
                    0x2000_a000,
                    0x2000_c000,
                    0x2000_e000,
                ],
            };

            let mut channel = ExtendedChannel::new(
                1,
                "test".to_string(),
                ExtranoncePrefix::from_wire(prefix.clone()).unwrap(),
                pool_target,
                1.0,
                true,
                en2_size as u16,
                None,
            )
            .expect("valid channel");
            channel
                .on_new_extended_mining_job(NewExtendedMiningJobOwned {
                    channel_id: 1,
                    job_id: 9,
                    min_ntime: Sv2OptionOwned::new(None),
                    version: 0x2000_0000,
                    version_rolling_allowed: true,
                    merkle_path: Seq0255Owned::new(branches.iter().copied().map(U256Owned::from).collect()).unwrap(),
                    coinbase_tx_prefix: B064KOwned::try_from(ctx.coinbase1.clone()).unwrap(),
                    coinbase_tx_suffix: B064KOwned::try_from(ctx.coinbase2.clone()).unwrap(),
                })
                .expect("future job");
            channel
                .on_set_new_prev_hash(SetNewPrevHashOwned {
                    channel_id: 1,
                    job_id: 9,
                    prev_hash: U256Owned::from(prev_bytes),
                    min_ntime: ntime,
                    nbits,
                })
                .expect("activate job");

            let mut accepted = 0;
            let mut unswapped_accepted = 0;
            let mut seq = 0u32;
            let mut nonce2 = 0x1000u32;
            for nonce in 0u32..2_000_000 {
                let mid_id = (nonce % 8) as u8;
                if nonce % 1024 == 0 {
                    nonce2 = nonce2.wrapping_add(1);
                }
                let (hw_share, passed) = verify_and_build_share(&ctx, nonce2, nonce, mid_id);
                if !passed {
                    continue;
                }
                let share = crate::job_source::Share::from((hw_share, "9".to_string()));
                let submission = crate::job_source::stratum_v2::share_to_submission(1, share.clone())
                    .expect("share maps to a submission");
                seq += 1;
                let msg = crate::stratum_v2::submit_message(submission.clone(), seq).unwrap();
                let verdict = channel.validate_share(msg);
                assert!(
                    verdict.is_ok(),
                    "en2_size={en2_size} prefix={prefix_len} nonce={nonce:#x}: pool rejected a share the chip hashed: {verdict:?}"
                );
                accepted += 1;

                // The pre-fix mapping (nonce passed through unswapped) must
                // fail pool-side validation.
                let mut raw = submission;
                raw.nonce = share.nonce;
                seq += 1;
                let msg = crate::stratum_v2::submit_message(raw, seq).unwrap();
                if channel.validate_share(msg).is_ok() {
                    unswapped_accepted += 1;
                }
                if accepted >= 6 {
                    break;
                }
            }
            assert!(accepted >= 6, "en2_size={en2_size}: found only {accepted} shares");
            assert_eq!(
                unswapped_accepted, 0,
                "en2_size={en2_size}: unswapped nonce unexpectedly validated"
            );
        }
    }


    #[test]
    fn led_effect_parse_and_as_str_roundtrip() {
        let all_effects = [
            (LedEffect::Auto, "auto"),
            (LedEffect::Off, "off"),
            (LedEffect::Solid, "solid"),
            (LedEffect::Rainbow, "rainbow"),
            (LedEffect::Colorloop, "colorloop"),
            (LedEffect::Breathe, "breathe"),
            (LedEffect::Blink, "blink"),
            (LedEffect::Chase, "chase"),
            (LedEffect::ChaseRainbow, "chase_rainbow"),
            (LedEffect::Scanner, "scanner"),
            (LedEffect::Twinkle, "twinkle"),
            (LedEffect::FireFlicker, "fire_flicker"),
            (LedEffect::SharePulse, "share_pulse"),
            (LedEffect::ShareWave, "share_wave"),
            (LedEffect::Halloween, "halloween"),
            (LedEffect::Christmas, "christmas"),
            (LedEffect::Patriotic, "patriotic"),
        ];

        for (effect, name) in all_effects {
            assert_eq!(effect.as_str(), name);
            assert_eq!(LedEffect::parse(name), Ok(effect));
        }

        assert!(LedEffect::parse("nonexistent_effect").is_err());
    }

    #[test]
    fn anim_state_on_share_and_pulse_decay() {
        let mut anim = AnimState::new();
        assert_eq!(anim.share_pulse_decay, 0.0);
        assert_eq!(anim.share_wave_pos, -1.0);

        anim.on_share();
        assert_eq!(anim.share_pulse_decay, 1.0);
        assert_eq!(anim.share_wave_pos, 0.0);

        let ov = LedOverrideState {
            effect: LedEffect::SharePulse,
            color: (255, 255, 255),
            brightness: 255,
            speed: 128,
        };

        // Frame 1 right after share: should be full brightness
        let frame1 = anim.frame(ov);
        for pixel in frame1.iter() {
            assert!(pixel.0 >= 240);
        }

        // Advance several frames: decay should lower intensity
        for _ in 0..10 {
            let _ = anim.frame(ov);
        }
        assert_eq!(anim.share_pulse_decay, 0.0);

        // At idle resting level: ~0.08 of 255 is ~20
        let idle_frame = anim.frame(ov);
        for pixel in idle_frame.iter() {
            assert_eq!(pixel.0, 20);
        }
    }

    #[test]
    fn anim_state_share_wave_propagation() {
        let mut anim = AnimState::new();
        anim.on_share();
        let ov = LedOverrideState {
            effect: LedEffect::ShareWave,
            color: (0, 0, 255),
            brightness: 255,
            speed: 128,
        };

        // First frame at wave_pos = 0.0: Center LED (index 4) should have highest blue intensity
        let frame0 = anim.frame(ov);
        assert!(frame0[4].2 > frame0[0].2);

        // Step through until wave completes (wave_pos > 4.5 -> resets to -1.0)
        for _ in 0..15 {
            let _ = anim.frame(ov);
        }
        assert_eq!(anim.share_wave_pos, -1.0);

        // Resting idle frame
        let idle_frame = anim.frame(ov);
        for pixel in idle_frame.iter() {
            assert_eq!(pixel.2, 20); // 0.08 * 255 = 20
        }
    }

    #[test]
    fn anim_state_holiday_effects_render() {
        let mut anim = AnimState::new();
        let ov_halloween = LedOverrideState {
            effect: LedEffect::Halloween,
            color: (255, 255, 255),
            brightness: 200,
            speed: 128,
        };
        let h_frame = anim.frame(ov_halloween);
        assert_eq!(h_frame.len(), WS2812_LED_COUNT);

        let ov_xmas = LedOverrideState {
            effect: LedEffect::Christmas,
            color: (255, 255, 255),
            brightness: 255,
            speed: 128,
        };
        let xmas_frame = anim.frame(ov_xmas);
        assert_eq!(xmas_frame.len(), WS2812_LED_COUNT);
        // Christmas Twinkle renders 9 non-zero RGB pixels from the 4-color holiday palette
        assert!(xmas_frame.iter().any(|&(r, g, b)| r > 0 || g > 0 || b > 0));

        let ov_patriotic = LedOverrideState {
            effect: LedEffect::Patriotic,
            color: (255, 255, 255),
            brightness: 255,
            speed: 128,
        };
        let pat_frame = anim.frame(ov_patriotic);
        assert_eq!(pat_frame.len(), WS2812_LED_COUNT);
        // Triplets: 0 = Red, 1 = White, 2 = Blue
        assert!(pat_frame[0].0 > pat_frame[0].2); // Red > Blue
        assert!(pat_frame[2].2 > pat_frame[2].0); // Blue > Red
    }

    #[test]
    fn anim_state_scanner_cylon_head_and_tail() {
        let mut anim = AnimState::new();
        let ov = LedOverrideState {
            effect: LedEffect::Scanner,
            color: (255, 0, 0),
            brightness: 255,
            speed: 128,
        };

        // Frame 0: at pos 0, dir +1 -> Head is at 0, ahead LEDs are dark
        let f0 = anim.frame(ov);
        assert_eq!(f0[0].0, 255); // Head at 100%
        assert_eq!(f0[1].0, 0);   // Ahead is dark
        assert_eq!(f0[8].0, 0);

        // Advance to pos 2 moving right (dir +1):
        // Head at 2, Tail 1 at 1 (~45%), Tail 2 at 0 (~18%), Ahead (3..8) are dark
        anim.scanner_pos = 2.0;
        anim.scanner_dir = 1.0;
        let f2 = anim.frame(ov);
        assert_eq!(f2[2].0, 255); // Head
        assert!(f2[1].0 >= 100 && f2[1].0 <= 130); // Tail 1 (45% of 255 = 114)
        assert!(f2[0].0 >= 35 && f2[0].0 <= 55);   // Tail 2 (18% of 255 = 45)
        for i in 3..WS2812_LED_COUNT {
            assert_eq!(f2[i].0, 0, "Ahead LED {i} must be dark");
        }

        // Advance moving left (dir -1) at pos 6:
        // Head at 6, Tail 1 at 7, Tail 2 at 8, Ahead (0..5) are dark
        anim.scanner_pos = 6.0;
        anim.scanner_dir = -1.0;
        let f6 = anim.frame(ov);
        assert_eq!(f6[6].0, 255); // Head
        assert!(f6[7].0 >= 100 && f6[7].0 <= 130); // Tail 1 behind head
        assert!(f6[8].0 >= 35 && f6[8].0 <= 55);   // Tail 2 behind head
        for i in 0..6 {
            assert_eq!(f6[i].0, 0, "Ahead LED {i} must be dark");
        }
    }

    #[test]
    fn anim_state_chase_rainbow_head_tail_and_spectrum() {
        let mut anim = AnimState::new();
        let ov = LedOverrideState {
            effect: LedEffect::ChaseRainbow,
            color: (255, 0, 0),
            brightness: 255,
            speed: 128,
        };

        let lum = |c: (u8, u8, u8)| c.0.max(c.1).max(c.2);

        // Frame 0 at pos 0, dir +1 -> Head at 0 full brightness, ahead LEDs dark
        anim.sync_effect(ov.effect);
        let f0 = anim.frame(ov);
        assert_eq!(lum(f0[0]), 255);
        for i in 1..WS2812_LED_COUNT {
            assert_eq!(f0[i], (0, 0, 0), "Ahead LED {i} must be dark");
        }

        // Pos 4 moving right (dir +1):
        // Head at 4 (100%), tail1 at 3 (55%), tail2 at 2 (25%), tail3 at 1 (8%), ahead dark
        anim.scanner_pos = 4.0;
        anim.scanner_dir = 1.0;
        anim.phase_deg = 0.0;
        let f4 = anim.frame(ov);
        assert_eq!(lum(f4[4]), 255);
        assert!(lum(f4[4]) > lum(f4[3]));
        assert!(lum(f4[3]) > lum(f4[2]));
        assert!(lum(f4[2]) > lum(f4[1]));
        assert!(lum(f4[1]) > 0);
        assert_eq!(f4[0], (0, 0, 0));
        for i in 5..WS2812_LED_COUNT {
            assert_eq!(f4[i], (0, 0, 0), "Ahead LED {i} must be dark");
        }

        // Rainbow spectrum across the strip: pixel 0 (hue ~0, red) vs pixel 4 (hue ~160, cyan/green)
        assert!(f4[4].1 > f4[4].0, "LED 4 should be green/cyan-dominant, got {:?}", f4[4]);

        // Reaching end of strip reverses direction cleanly
        anim.scanner_pos = (WS2812_LED_COUNT - 1) as f32;
        anim.scanner_dir = 1.0;
        let _ = anim.frame(ov);
        assert_eq!(anim.scanner_dir, -1.0);
    }

    #[test]
    fn led_config_persistence_roundtrip() {
        let tmp_dir = std::env::temp_dir().join(format!("nano3s_led_test_{}", std::process::id()));
        let path = tmp_dir.join("led.conf");
        let _ = std::fs::remove_file(&path);

        // Missing file -> default state (Auto, #ff0000, 128, 128)
        let def = load_led_conf_from(&path);
        assert_eq!(def, LedOverrideState::default());

        // Custom state
        let custom = LedOverrideState {
            effect: LedEffect::Scanner,
            color: (0x12, 0x34, 0x56),
            brightness: 200,
            speed: 42,
        };
        write_led_conf_to(&path, &custom);

        let loaded = load_led_conf_from(&path);
        assert_eq!(loaded, custom);

        // Corrupted / partial content ignores invalid lines and keeps defaults
        let corrupt_path = tmp_dir.join("corrupt_led.conf");
        std::fs::write(&corrupt_path, "effect=invalid_junk\ncolor=#bad\nbrightness=999\nspeed=77\n").unwrap();
        let loaded_corrupt = load_led_conf_from(&corrupt_path);
        assert_eq!(loaded_corrupt.effect, LedEffect::Auto);
        assert_eq!(loaded_corrupt.color, (255, 0, 0));
        assert_eq!(loaded_corrupt.brightness, 128); // 999 overflows u8
        assert_eq!(loaded_corrupt.speed, 77);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&corrupt_path);
        let _ = std::fs::remove_dir(&tmp_dir);
    }

    #[test]
    fn tuning_conf_persistence_roundtrip_and_target_memory() {
        let tmp_dir = std::env::temp_dir().join(format!("nano3s_tuning_test_{}", std::process::id()));
        let path = tmp_dir.join("tuning.conf");
        let _ = std::fs::remove_file(&path);

        let mem = SearchMemory {
            best: TuneSetpoint { frequency_mhz: 480.0, core_voltage_mv: 3828 },
            best_hashrate_ths: 6.12,
            best_j_th: 22.7,
            probe_floor_mv: 3780,
            probe_ceiling_mhz: 500.0,
        };
        let cfg = PersistedTuning {
            pll_freq_mhz: Some([210, 210, 210, 210]),
            voltage_mv: Some(3678),
            auto_tune_profile: Some(TuneChoice::Target(TuneTarget::Power(140.0))),
            target_memory: Some((TuneTarget::Power(140.0), mem)),
            chip_tune: true,
            ..Default::default()
        };
        write_tuning_conf_to(&path, &cfg);
        let loaded = load_tuning_from(&path);
        assert_eq!(loaded.auto_tune_profile, Some(TuneChoice::Target(TuneTarget::Power(140.0))));
        assert!(loaded.chip_tune);
        let (mt, loaded_mem) = loaded.target_memory.expect("target_memory roundtrip");
        assert!(auto_tune::targets_match(mt, TuneTarget::Power(140.0)));
        assert_eq!(loaded_mem, mem);

        let (pll, mv, restored) = auto_tune::resolve_target_startup(
            loaded.auto_tune_profile,
            loaded.target_memory,
            loaded.pll_freq_mhz,
            loaded.voltage_mv,
            NANO3S_PLL_FREQ_TARGET,
        );
        assert_eq!(pll, auto_tune::domain_freqs(480.0));
        assert_eq!(mv, Some(3828));
        assert_eq!(restored, Some(mem));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&tmp_dir);
    }

    #[test]
    fn profile_switch_clears_chip_offsets_and_turns_chip_tune_off() {
        let mut cfg = PersistedTuning {
            auto_tune_profile: Some(TuneChoice::Profile(TuneProfile::Balanced)),
            chip_tune: true,
            chip_offset_mhz: Some([-60; CHIP_COUNT]),
            ..Default::default()
        };

        // Switching to MaxHash without explicit per_chip defaults to chip=off
        // and clears persisted chip offsets.
        let line = build_auto_tune_directive(
            Some(Some(TuneChoice::Profile(TuneProfile::MaxHash))),
            None,
            None,
            None,
        );
        assert_eq!(line, "auto_tune:max_hash;chip=off");
        let parsed = auto_tune::parse_auto_tune_directive(line.strip_prefix("auto_tune:").unwrap())
            .expect("valid directive");
        apply_auto_tune_directive_to_conf(&mut cfg, &parsed);
        assert_eq!(cfg.auto_tune_profile, Some(TuneChoice::Profile(TuneProfile::MaxHash)));
        assert!(!cfg.chip_tune);
        assert_eq!(cfg.chip_offset_mhz, None);

        // Standalone per-chip toggle (`profile: None`) enables chip tuning
        // without changing the active profile.
        let keep_on = build_auto_tune_directive(None, None, Some(true), None);
        assert_eq!(keep_on, "auto_tune:keep;chip=on");
        let parsed_keep =
            auto_tune::parse_auto_tune_directive(keep_on.strip_prefix("auto_tune:").unwrap())
                .expect("valid keep directive");
        apply_auto_tune_directive_to_conf(&mut cfg, &parsed_keep);
        assert!(cfg.chip_tune);

        // Switching to a Target also clears offsets and disables chip tuning.
        cfg.chip_offset_mhz = Some([-40; CHIP_COUNT]);
        let target_line = build_auto_tune_directive(
            Some(Some(TuneChoice::Target(TuneTarget::Power(140.0)))),
            None,
            None,
            None,
        );
        assert_eq!(target_line, "auto_tune:power:140;chip=off");
        let parsed_target =
            auto_tune::parse_auto_tune_directive(target_line.strip_prefix("auto_tune:").unwrap())
                .expect("valid target directive");
        apply_auto_tune_directive_to_conf(&mut cfg, &parsed_target);
        assert_eq!(cfg.auto_tune_profile, Some(TuneChoice::Target(TuneTarget::Power(140.0))));
        assert!(!cfg.chip_tune);
        assert_eq!(cfg.chip_offset_mhz, None);

        // Disabling AutoTune (`auto_tune:off`) also clears persisted chip offsets
        // and disables per-chip tuning so a restart cannot send cmd=12.
        cfg.chip_offset_mhz = Some([-30; CHIP_COUNT]);
        cfg.chip_tune = true;
        let off_line = build_auto_tune_directive(Some(None), None, None, None);
        assert_eq!(off_line, "auto_tune:off;chip=off");
        let parsed_off =
            auto_tune::parse_auto_tune_directive(off_line.strip_prefix("auto_tune:").unwrap())
                .expect("valid off directive");
        apply_auto_tune_directive_to_conf(&mut cfg, &parsed_off);
        assert_eq!(cfg.auto_tune_profile, None);
        assert!(!cfg.chip_tune);
        assert_eq!(cfg.chip_offset_mhz, None);
    }
}
