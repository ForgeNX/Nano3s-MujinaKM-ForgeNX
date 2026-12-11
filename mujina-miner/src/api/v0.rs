//! API v0 endpoints.
//!
//! Version 0 signals an unstable API -- breaking changes are expected
//! until the miner reaches 1.0.

use axum::{
    Json,
    body::Body,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode, header::CONTENT_LENGTH},
};
use bytes::{Buf, Bytes};
use futures::StreamExt;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use tokio::sync::oneshot;
use utoipa_axum::{router::OpenApiRouter, routes};

use super::commands::SchedulerCommand;
use crate::board::nano3s_psu as psu;
use axum::response::{IntoResponse, Response};
use crate::board::nano3s_auto_tune::{AutoTuneRequest, AutoTuneStatus, MAX_DOMAIN_MHZ, NANO3S_ENVELOPE};
use super::server::SharedState;
use crate::api_client::types::{
    AutotuneHashrateRequest, AutotuneHashrateResponse, BoardFanRequest, BoardLedRequest,
    DisplayPatchRequest, DisplayState,
    BoardChipClocksRequest, BoardLedState, BoardPauseRequest, BoardPowerTargetRequest, BoardTelemetry,
    BoardTempTargetRequest, BoardTuningRequest, FanCurvePoint, FanCurveRequest, FanCurveResponse,
    FirmwareBundleResponse, FirmwareUploadResponse, MinerPatchRequest, MinerTelemetry,
    PoolConfigRequest, PoolConfigResponse, PoolStatus, PoolsPutRequest, PoolsResponse,
    PsuLimitsView, PsuOverrideRequest, PsuOverrideView, PsuStatusResponse, SourceTelemetry,
};

/// Upper bound on a firmware upload body -- generous headroom over the
/// real binaries (mujina-minerd ~19MB stripped, the harness ~740KB), just
/// large enough to reject obviously-wrong uploads before they hit disk.
const FIRMWARE_MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Reject anything implausibly small -- catches an empty/truncated upload
/// before it ever reaches the ELF-magic check.
const FIRMWARE_MIN_UPLOAD_BYTES: usize = 64 * 1024;
/// Free space required on the target partition beyond the upload's own
/// size, so a swap never runs the partition to 0 free the way a stacked
/// series of manual deploys did earlier in this project's history.
const FIRMWARE_FREE_SPACE_MARGIN_BYTES: u64 = 2 * 1024 * 1024;

/// Build the v0 API routes with OpenAPI metadata.
pub fn routes() -> OpenApiRouter<SharedState> {
    OpenApiRouter::new()
        .routes(routes!(health))
        .routes(routes!(get_miner, patch_miner))
        .routes(routes!(get_boards))
        .routes(routes!(get_board))
        .routes(routes!(patch_board_tuning))
        .routes(routes!(patch_board_chip_clocks))
        .routes(routes!(get_board_chip_targets, patch_board_chip_targets))
        .routes(routes!(post_board_chip_targets_save))
        .routes(routes!(post_board_chip_targets_revert))
        .routes(routes!(get_board_chip_health))
        .routes(routes!(post_board_chip_health_reset))
        .routes(routes!(get_board_chain_stall))
        .routes(routes!(patch_board_power_target))
        .routes(routes!(patch_board_temp_target))
        .routes(routes!(get_board_psu, patch_board_psu))
        .routes(routes!(get_board_autotune_hashrate, patch_board_autotune_hashrate))
        .routes(routes!(get_board_auto_tune, patch_board_auto_tune))
        .routes(routes!(get_board_tuner, patch_board_tuner))
        .routes(routes!(get_system))
        .routes(routes!(patch_board_fan))
        .routes(routes!(get_board_fan_curve, patch_board_fan_curve))
        .routes(routes!(patch_board_pause))
        .routes(routes!(get_board_led, patch_board_led))
        .routes(routes!(get_display, patch_display))
        .routes(routes!(get_night, patch_night))
        .routes(routes!(put_display_image, delete_display_image))
        .routes(routes!(post_reboot))
        .routes(routes!(get_pool, patch_pool))
        .routes(routes!(get_pools, put_pools))
        .routes(routes!(post_firmware_upload))
        .routes(routes!(post_firmware_bundle))
        .routes(routes!(get_sources))
        .routes(routes!(get_source))
        .layer(DefaultBodyLimit::max(FIRMWARE_MAX_UPLOAD_BYTES))
}

/// Health check endpoint.
#[utoipa::path(
    get,
    path = "/health",
    tag = "health",
    responses(
        (status = OK, description = "Server is running", body = String),
    ),
)]
async fn health() -> &'static str {
    "OK"
}

/// Return the current miner state snapshot.
#[utoipa::path(
    get,
    path = "/miner",
    tag = "miner",
    responses(
        (status = OK, description = "Current miner telemetry", body = MinerTelemetry),
    ),
)]
async fn get_miner(State(state): State<SharedState>) -> Json<MinerTelemetry> {
    Json(state.miner_telemetry())
}

/// Apply partial updates to the miner configuration.
#[utoipa::path(
    patch,
    path = "/miner",
    tag = "miner",
    request_body = MinerPatchRequest,
    responses(
        (status = OK, description = "Updated miner telemetry", body = MinerTelemetry),
        (status = INTERNAL_SERVER_ERROR, description = "Command channel error"),
    ),
)]
async fn patch_miner(
    State(state): State<SharedState>,
    Json(req): Json<MinerPatchRequest>,
) -> Result<Json<MinerTelemetry>, StatusCode> {
    if let Some(paused) = req.paused {
        let (tx, rx) = oneshot::channel();
        let cmd = if paused {
            SchedulerCommand::PauseMining { reply: tx }
        } else {
            SchedulerCommand::ResumeMining { reply: tx }
        };
        state
            .scheduler_cmd_tx
            .send(cmd)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        // Result layers: timeout / channel-closed / command-error.
        let Ok(Ok(Ok(()))) = tokio::time::timeout(Duration::from_secs(5), rx).await else {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        };
    }

    Ok(Json(state.miner_telemetry()))
}

/// Return all connected boards.
#[utoipa::path(
    get,
    path = "/boards",
    tag = "boards",
    responses(
        (status = OK, description = "List of connected boards", body = Vec<BoardTelemetry>),
    ),
)]
async fn get_boards(State(state): State<SharedState>) -> Json<Vec<BoardTelemetry>> {
    Json(
        state
            .board_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .boards(),
    )
}

/// Return a single board by name, or 404 if not found.
#[utoipa::path(
    get,
    path = "/boards/{name}",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Board details", body = BoardTelemetry),
        (status = NOT_FOUND, description = "Board not found"),
    ),
)]
async fn get_board(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<BoardTelemetry>, StatusCode> {
    state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .find(|b| b.name == name)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Validate a manual `PATCH /boards/{name}/tuning` request against the
/// shared Nano 3S tuner envelope (`MAX_DOMAIN_MHZ`, `NANO3S_ENVELOPE`).
fn validate_board_tuning(req: &BoardTuningRequest) -> Result<(), StatusCode> {
    if req.pll_freq_mhz.is_none()
        && req.voltage_mv.is_none()
        && req.power_target_w.is_none()
        && req.temp_target_c.is_none()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Frequency range check; the four PLL ramp domains must be non-decreasing.
    if let Some(f) = req.pll_freq_mhz {
        let in_range = f.iter().all(|&mhz| (100..=MAX_DOMAIN_MHZ).contains(&mhz));
        let non_decreasing = f[0] <= f[1] && f[1] <= f[2] && f[2] <= f[3];
        if !in_range || !non_decreasing {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    // Voltage range and forbidden grid point check.
    if let Some(v) = req.voltage_mv {
        // Hard rail range: Canaan VOL_MIN (the Low row's 3200 mV seed must
        // be accepted) up to the PSU override's 4200 mV. Above 3990 mV the
        // power-input gate (psu::gate_setpoint) also wants the override.
        let (min_mv, max_mv) = (crate::board::a3197s::RAIL_MIN_MV, psu::OVERRIDE_RAIL_LIMIT_MV);
        if !(min_mv..=max_mv).contains(&v)
            || u16::try_from(v).is_ok_and(|mv| NANO3S_ENVELOPE.forbidden_voltages_mv.contains(&mv))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    // Same range check as the dedicated power-target endpoint.
    if let Some(w) = req.power_target_w
        && !(20.0..=psu::HARD_POWER_W).contains(&w)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Same range check as the dedicated temp-target endpoint.
    if let Some(c) = req.temp_target_c
        && !(30.0..=95.0).contains(&c)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

/// Apply a live PLL frequency and/or core voltage change over IPC, no
/// reboot required.
///
/// Only implemented for the nano3s board driver (builds without the
/// `nano3s` Cargo feature return 501). At least one of `pll_freq_mhz`/
/// `voltage_mv`/`power_target_w`/`temp_target_c` must be set; values are
/// range-checked before being applied.
/// `403 {"error":"ack_required"}`: the value is above the factory
/// envelope and needs the acknowledged PSU override.
fn ack_required() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": "ack_required",
            "detail": "above the factory envelope: turn on the PSU override under Power input (typed I ACCEPT) first",
        })),
    )
        .into_response()
}

/// Checks a manual setpoint against the power-input profile.
fn gate_power_input(rail_mv: Option<u32>, base_mhz: Option<u32>, power_w: Option<f64>) -> Result<(), Response> {
    #[cfg(feature = "nano3s")]
    let pd = crate::board::nano3s::pd_contract_for_gate();
    #[cfg(not(feature = "nano3s"))]
    let pd = psu::FACTORY_W;
    match psu::gate_setpoint(&psu::current(), pd, rail_mv, base_mhz, power_w) {
        psu::Gate::Ok => Ok(()),
        psu::Gate::AckRequired => Err(ack_required()),
        psu::Gate::OutOfRange => Err(StatusCode::BAD_REQUEST.into_response()),
    }
}

/// `400 {"error":"high_floor"}`: a manual clock and rail that break the
/// 3964 mV High floor (any chip at 384 MHz or more). Missing fields are
/// taken from what is applied now. With a power target the rail is
/// FIT_POUT's and starts at the floor, so only manual setpoints are checked.
#[cfg(feature = "nano3s")]
fn check_high_floor(req: &BoardTuningRequest) -> Result<(), Response> {
    if req.power_target_w.is_some() || (req.pll_freq_mhz.is_none() && req.voltage_mv.is_none()) {
        return Ok(());
    }
    let cur = crate::board::nano3s::get_detail_snapshot();
    let pll0 = req
        .pll_freq_mhz
        .map(|f| f[0])
        .or_else(|| cur.as_ref().map(|d| d.pll_freq_commanded[0]).filter(|&f| f > 0));
    let rail = req
        .voltage_mv
        .map(|v| v as i32)
        .or_else(|| cur.as_ref().map(|d| d.voltage_mv_commanded as i32).filter(|&v| v > 0));
    let offsets = cur.map(|d| d.chip_offset_mhz).unwrap_or_default();
    match (pll0, rail) {
        (Some(p), Some(r)) => match crate::board::nano3s_canaan::high_floor_error(p, &offsets, r) {
            Some(detail) => Err(high_floor_response(detail)),
            None => Ok(()),
        },
        _ => Ok(()),
    }
}

#[cfg(feature = "nano3s")]
fn high_floor_response(detail: String) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": "high_floor", "detail": detail })),
    )
        .into_response()
}

#[utoipa::path(
    patch,
    path = "/boards/{name}/tuning",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = BoardTuningRequest,
    responses(
        (status = OK, description = "Tuning command accepted and applied"),
        (status = BAD_REQUEST, description = "No fields set, a value is outside the allowed range, or high_floor: a chip at 384 MHz or more on a rail below 3964 mV"),
        (status = FORBIDDEN, description = "ack_required: rail above 3990 mV, base above 432 MHz or a watt goal above the trip needs the PSU override"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support live tuning"),
    ),
)]
async fn patch_board_tuning(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<BoardTuningRequest>,
) -> Result<StatusCode, Response> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND.into_response());
    }

    validate_board_tuning(&req).map_err(IntoResponse::into_response)?;
    gate_power_input(req.voltage_mv, req.pll_freq_mhz.map(|f| f[0]), req.power_target_w)?;
    #[cfg(feature = "nano3s")]
    check_high_floor(&req)?;

    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_tuning_command(
            req.pll_freq_mhz,
            req.voltage_mv,
            req.power_target_w,
            req.temp_target_c,
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED.into_response())
    }
}

/// Set per-chip clock offsets (MHz), layered on the board's base clock.
///
/// `offset_mhz` must hold one in-range value per chip. Applied live with a
/// 10 MHz/s ramp and persisted across reboots. Needs an rtos_core build
/// with per-chip clock support.
#[utoipa::path(
    patch,
    path = "/boards/{name}/chip-clocks",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = BoardChipClocksRequest,
    responses(
        (status = OK, description = "Offsets queued"),
        (status = BAD_REQUEST, description = "Wrong count, or an offset outside the allowed range"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support per-chip clocks"),
    ),
)]
async fn patch_board_chip_clocks(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<BoardChipClocksRequest>,
) -> Result<StatusCode, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "nano3s")]
    {
        use crate::board::nano3s::{CHIP_COUNT, CHIP_OFFSET_RANGE_MHZ};
        let offsets: [i16; CHIP_COUNT] =
            req.offset_mhz.try_into().map_err(|_| StatusCode::BAD_REQUEST)?;
        if !offsets.iter().all(|o| CHIP_OFFSET_RANGE_MHZ.contains(o)) {
            return Err(StatusCode::BAD_REQUEST);
        }
        // High floor: no chip at 384 MHz or more on a rail below 3964 mV.
        if let Some(d) = crate::board::nano3s::get_detail_snapshot()
            && d.pll_freq_commanded[0] > 0
            && d.voltage_mv_commanded > 0
            && crate::board::nano3s_canaan::high_floor_error(
                d.pll_freq_commanded[0],
                &offsets,
                d.voltage_mv_commanded as i32,
            )
            .is_some()
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        crate::board::nano3s::write_chip_offset_command(offsets)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        let _ = req;
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}


fn board_known(state: &SharedState, name: &str) -> bool {
    state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name)
}

/// Live per-chip telemetry and saved/applied clocks for the tuning station
/// and a future auto-tuner. The tuner is not implemented in this release.
#[utoipa::path(
    get,
    path = "/boards/{name}/chip-targets",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Per-chip station snapshot", body = crate::board::nano3s_chip_station::ChipTargetsResponse),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support per-chip targets"),
    ),
)]
async fn get_board_chip_targets(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<crate::board::nano3s_chip_station::ChipTargetsResponse>, StatusCode> {
    if !board_known(&state, &name) {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(feature = "nano3s")]
    {
        Ok(Json(crate::board::nano3s::get_chip_targets_snapshot()))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Live-apply absolute per-chip target frequencies (MHz). Does not persist.
#[utoipa::path(
    patch,
    path = "/boards/{name}/chip-targets",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = crate::board::nano3s_chip_station::ChipTargetsRequest,
    responses(
        (status = OK, description = "Targets applied live"),
        (status = BAD_REQUEST, description = "Wrong count, or a target/offset outside the allowed range"),
        (status = FORBIDDEN, description = "ack_required: a per-chip clock above 432 MHz needs the PSU override"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support per-chip targets"),
    ),
)]
async fn patch_board_chip_targets(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<crate::board::nano3s_chip_station::ChipTargetsRequest>,
) -> Result<StatusCode, Response> {
    let bad = |m: &str| (StatusCode::BAD_REQUEST, m.to_string()).into_response();
    if !board_known(&state, &name) {
        return Err((StatusCode::NOT_FOUND, "board not found").into_response());
    }
    #[cfg(feature = "nano3s")]
    {
        use crate::board::nano3s::{CHIP_COUNT, CHIP_OFFSET_RANGE_MHZ, live_tmax_c};
        use crate::board::nano3s_chip_station::{
            MANUAL_MIN_MHZ, TEMP_LIMIT_C, offsets_from_abs,
        };
        if req.targets_mhz.len() != CHIP_COUNT {
            return Err(bad("targets_mhz needs 12 entries"));
        }
        let mut abs = [0u32; CHIP_COUNT];
        abs.copy_from_slice(&req.targets_mhz);
        if abs
            .iter()
            .any(|&m| !(MANUAL_MIN_MHZ..=psu::OVERRIDE_CHIP_MAX_MHZ).contains(&m))
        {
            return Err(bad("a target frequency is outside 174–516 MHz"));
        }
        if live_tmax_c().is_some_and(|t| t >= TEMP_LIMIT_C) {
            return Err(bad(
                "refusing to apply a new setpoint at or above the 90 C limit",
            ));
        }
        let snap = crate::board::nano3s::get_chip_targets_snapshot();
        let base = if snap.base_mhz > 0 {
            snap.base_mhz
        } else {
            abs[0]
        };
        let offsets = offsets_from_abs(base, abs);
        if offsets.iter().any(|o| !CHIP_OFFSET_RANGE_MHZ.contains(o)) {
            return Err(bad(
                "a per-chip offset is outside the safe window (−150 to +50 MHz from the board base clock)",
            ));
        }
        match psu::gate_chip_targets(&psu::current(), &abs) {
            psu::Gate::Ok => {}
            psu::Gate::AckRequired => return Err(ack_required()),
            psu::Gate::OutOfRange => return Err(bad("a target frequency is outside 174–516 MHz")),
        }
        if let Some(rail) = crate::board::nano3s::get_detail_snapshot()
            .map(|d| d.voltage_mv_commanded as i32)
            .filter(|&v| v > 0)
            && let Some((i, &mhz)) = abs.iter().enumerate().max_by_key(|&(_, m)| *m)
            && let Some(e) = crate::board::nano3s_canaan::high_floor_error(mhz, &[], rail)
        {
            return Err(bad(&format!("chip {i}: {e}")));
        }
        crate::board::nano3s::write_chip_targets_command(abs).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "control write failed",
            )
                .into_response()
        })?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        let _ = req;
        Err((StatusCode::NOT_IMPLEMENTED, "not supported").into_response())
    }
}

/// Persist the currently applied per-chip clocks.
#[utoipa::path(
    post,
    path = "/boards/{name}/chip-targets/save",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Applied clocks saved"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support per-chip targets"),
    ),
)]
async fn post_board_chip_targets_save(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<StatusCode, StatusCode> {
    if !board_known(&state, &name) {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_chip_targets_save()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Restore the last saved per-chip clocks and apply them live.
#[utoipa::path(
    post,
    path = "/boards/{name}/chip-targets/revert",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Saved clocks restored"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support per-chip targets"),
    ),
)]
async fn post_board_chip_targets_revert(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<StatusCode, StatusCode> {
    if !board_known(&state, &name) {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_chip_targets_revert()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Dead-chip watch: chips that stopped responding, the automatic recovery
/// state (`ok`, `watching`, `recovering`, `gave_up`) and its counters.
#[utoipa::path(
    get,
    path = "/boards/{name}/chip-health",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Dead-chip watch state", body = crate::board::nano3s_dead_chip::DeadChipStatus),
        (status = NOT_FOUND, description = "Board not found"),
        (status = SERVICE_UNAVAILABLE, description = "The board worker has not started yet"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver has no dead-chip watch"),
    ),
)]
async fn get_board_chip_health(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<crate::board::nano3s_dead_chip::DeadChipStatus>, StatusCode> {
    if !board_known(&state, &name) {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::get_dead_chip_status()
            .map(Json)
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Whole-chain stall watch: the `stalled` flag, the signals that are true
/// now and that started the last recovery step, and the re-init, restart
/// and reboot counters. `POST .../chip-health/reset` clears it as well.
#[utoipa::path(
    get,
    path = "/boards/{name}/chain-stall",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Chain-stall watch state", body = crate::board::nano3s_chain_stall::ChainStallStatus),
        (status = NOT_FOUND, description = "Board not found"),
        (status = SERVICE_UNAVAILABLE, description = "The board worker has not started yet"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver has no chain-stall watch"),
    ),
)]
async fn get_board_chain_stall(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<crate::board::nano3s_chain_stall::ChainStallStatus>, StatusCode> {
    if !board_known(&state, &name) {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::get_chain_stall_status()
            .map(Json)
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Clear the "automatic recovery stopped" flag and re-arm the dead-chip
/// watch (after a chip was dealt with by hand). Also clears the chain-stall
/// flag and its re-init budget.
#[utoipa::path(
    post,
    path = "/boards/{name}/chip-health/reset",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Flag cleared; applies on the worker's next loop"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver has no dead-chip watch"),
    ),
)]
async fn post_board_chip_health_reset(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<StatusCode, StatusCode> {
    if !board_known(&state, &name) {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_dead_chip_reset().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Live-edit the power-target voltage loop's target, no reboot required.
///
/// `target_w: null`/absent disables the loop (voltage stays wherever it
/// last was); a present value takes effect on the loop's next check.
#[utoipa::path(
    patch,
    path = "/boards/{name}/power-target",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = BoardPowerTargetRequest,
    responses(
        (status = OK, description = "Power target updated (or cleared)"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support the power-target loop"),
    ),
)]
async fn patch_board_power_target(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<BoardPowerTargetRequest>,
) -> Result<StatusCode, Response> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    // Range check before the value reaches the power-target loop.
    if let Some(w) = req.target_w
        && !(20.0..=psu::HARD_POWER_W).contains(&w)
    {
        return Err(StatusCode::BAD_REQUEST.into_response());
    }
    gate_power_input(None, None, req.target_w)?;

    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_power_target_command(req.target_w)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED.into_response())
    }
}

/// Live-edit the temp-target PLL frequency auto-throttle's target, no
/// reboot required.
///
/// `target_c: null`/absent disables the loop (frequency stays wherever it
/// last was, no automatic recovery); a present value takes effect on the
/// loop's next status refresh (~15s). Steps frequency down when the
/// hottest chip (`temp_max`) exceeds target and back up when comfortably
/// under, recovering only up to the last dashboard/API-commanded
/// frequency. Distinct from `PATCH /boards/{name}/fan`'s
/// `target_temp_c`, which drives fan duty instead and never touches
/// frequency.
#[utoipa::path(
    patch,
    path = "/boards/{name}/temp-target",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = BoardTempTargetRequest,
    responses(
        (status = OK, description = "Temp target updated (or cleared)"),
        (status = BAD_REQUEST, description = "target_c outside the allowed range"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support the temp-target loop"),
    ),
)]
async fn patch_board_temp_target(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<BoardTempTargetRequest>,
) -> Result<StatusCode, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }
    // Range check before the value reaches the temp-target loop.
    if let Some(c) = req.target_c
        && !(30.0..=95.0).contains(&c)
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_temp_target_command(req.target_c)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Read the current USB-C PD power-contract state -- live INA226 bus
/// voltage, HUSB238A attach status, the auto-detected contract ceiling,
/// any manual override, and the ceiling actually being enforced.
#[utoipa::path(
    get,
    path = "/boards/{name}/psu",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Current PSU/PD status", body = PsuStatusResponse),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support PD detection"),
    ),
)]
async fn get_board_psu(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<PsuStatusResponse>, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "nano3s")]
    {
        let s = crate::board::nano3s::read_power_input();
        Ok(Json(psu_status_response(
            s.bus_v,
            s.current_a,
            s.power_w,
            s.attached,
            s.detected_ceiling_w,
            &s.profile,
            &s.limits,
        )))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Set or clear the manual PSU power-contract override -- see
/// `PsuOverrideRequest`'s doc comment. Only ever tightens the ceiling
/// the power-target safety trip enforces, never loosens it.
#[utoipa::path(
    patch,
    path = "/boards/{name}/psu",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = PsuOverrideRequest,
    responses(
        (status = OK, description = "Power-input profile updated; returns the new status", body = PsuStatusResponse),
        (status = BAD_REQUEST, description = "Unknown psu_type, or declared_w / override_cap_w outside the range for the type"),
        (status = FORBIDDEN, description = "ack_required: override_on without a stored ack, or an ack that is not exactly I ACCEPT"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support PD detection"),
    ),
)]
async fn patch_board_psu(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<PsuOverrideRequest>,
) -> Result<Json<PsuStatusResponse>, Response> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let change = psu_change_from_request(&req).map_err(IntoResponse::into_response)?;
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let next = psu::apply_change(&psu::current(), &change, now_unix).map_err(|e| match e {
        psu::ChangeError::AckRequired => ack_required(),
        psu::ChangeError::BadRequest => StatusCode::BAD_REQUEST.into_response(),
    })?;
    let saved = psu::update(|p| *p = next).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;

    #[cfg(feature = "nano3s")]
    {
        let _ = saved;
        let s = crate::board::nano3s::read_power_input();
        Ok(Json(psu_status_response(
            s.bus_v,
            s.current_a,
            s.power_w,
            s.attached,
            s.detected_ceiling_w,
            &s.profile,
            &s.limits,
        )))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        let lim = saved.limits(psu::FACTORY_W);
        Ok(Json(psu_status_response(None, None, None, None, None, &saved, &lim)))
    }
}

/// Parses a `PATCH /psu` body, including the pre-.12 `override_max_w`.
fn psu_change_from_request(req: &PsuOverrideRequest) -> Result<psu::PsuChange, StatusCode> {
    let mut c = psu::PsuChange {
        psu_type: match &req.psu_type {
            Some(t) => Some(psu::PsuType::parse(t).ok_or(StatusCode::BAD_REQUEST)?),
            None => None,
        },
        declared_w: req.declared_w,
        override_on: req.override_on,
        override_cap_w: req.override_cap_w,
        ack_text: req.ack.clone(),
        ack_revoke: req.ack_revoke.unwrap_or(false),
    };
    let new_fields = c.psu_type.is_some()
        || c.declared_w.is_some()
        || c.override_on.is_some()
        || c.override_cap_w.is_some()
        || c.ack_text.is_some()
        || c.ack_revoke;
    if !new_fields {
        // Pre-.12 body: {"override_max_w": W} or {} / null to clear.
        match req.override_max_w {
            Some(w) if (15.0..=psu::USB_C_DECLARED_MAX_W).contains(&w) => {
                c.psu_type = Some(psu::PsuType::AftermarketUsbC);
                c.declared_w = Some(w.max(psu::DECLARED_MIN_W));
            }
            Some(_) => return Err(StatusCode::BAD_REQUEST),
            None => c.psu_type = Some(psu::PsuType::FactoryUsbC),
        }
    }
    Ok(c)
}

fn psu_status_response(
    bus_v: Option<f64>,
    current_a: Option<f64>,
    power_w: Option<f64>,
    attached: Option<bool>,
    detected_ceiling_w: Option<f64>,
    p: &psu::PsuProfile,
    l: &psu::PsuLimits,
) -> PsuStatusResponse {
    let declared = p.effective_declared_w();
    let pd_for_note = if p.psu_type.is_usb_c() { detected_ceiling_w.unwrap_or(f64::INFINITY) } else { f64::NAN };
    PsuStatusResponse {
        bus_v,
        current_a,
        power_w,
        attached: if p.psu_type.is_usb_c() { attached } else { None },
        detected_ceiling_w: if p.psu_type.is_usb_c() { detected_ceiling_w } else { None },
        override_max_w: (p.psu_type != psu::PsuType::FactoryUsbC).then_some(declared),
        effective_ceiling_w: l.cap_w,
        psu_type: p.psu_type.as_str().to_string(),
        declared_w: declared,
        limits: PsuLimitsView {
            cap_w: l.cap_w,
            trip_w: l.trip_w,
            rail_max_mv: l.rail_max_mv,
            base_max_mhz: l.base_max_mhz,
            rail_safe_max_mv: l.rail_safe_max_mv,
            base_safe_max_mhz: l.base_safe_max_mhz,
            hard_power_w: l.hard_power_w,
            hard_rail_mv: l.hard_rail_mv,
            hard_base_mhz: l.hard_base_mhz,
            backstop_temp_c: l.backstop_temp_c,
        },
        override_state: PsuOverrideView {
            on: p.override_on,
            acked: p.acked(),
            active: p.override_active(),
            cap_w: p.override_cap_w,
            acked_at: p.ack.map(|a| a.at_unix),
            last_revert: p.last_revert.map(|(r, _)| r.as_str().to_string()),
            last_revert_at: p.last_revert.map(|(_, t)| t),
        },
        limit_note: p.limit_note(pd_for_note),
    }
}

/// Read the current hashrate-mode autotune state.
#[utoipa::path(
    get,
    path = "/boards/{name}/autotune-hashrate",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Current autotune state", body = AutotuneHashrateResponse),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support autotune"),
    ),
)]
async fn get_board_autotune_hashrate(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<AutotuneHashrateResponse>, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "nano3s")]
    {
        let (enabled, target_ths, level, level_freq_mhz, level_voltage_mv) =
            crate::board::nano3s::read_autotune_hashrate_status();
        Ok(Json(AutotuneHashrateResponse {
            enabled,
            target_ths,
            level,
            level_freq_mhz,
            level_voltage_mv,
        }))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Enable/edit/disable hashrate-mode autotune -- see
/// `AutotuneHashrateRequest`'s doc comment.
#[utoipa::path(
    patch,
    path = "/boards/{name}/autotune-hashrate",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = AutotuneHashrateRequest,
    responses(
        (status = OK, description = "Autotune disabled"),
        (status = GONE, description = "retired: hashrate autotune ran on IX Tech's anchors, not Canaan's rows; only target_ths null (off) is accepted"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support autotune"),
    ),
)]
async fn patch_board_autotune_hashrate(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<AutotuneHashrateRequest>,
) -> Result<StatusCode, Response> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    // Retired in ixcanaan.13: the search interpolated IX Tech's
    // 210/338/420 MHz at 3392/3496/3704 mV anchors, not Canaan's rows.
    // Turning it off is still accepted so an old client can clear it.
    if req.target_ths.is_some() {
        return Err(autotune_hashrate_retired());
    }

    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_autotune_hashrate_command(None)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED.into_response())
    }
}

fn autotune_hashrate_retired() -> Response {
    (
        StatusCode::GONE,
        Json(serde_json::json!({
            "error": "retired",
            "detail": "hashrate autotune ran on IX Tech's mV anchors, not Canaan's rows, and is retired; use a Canaan row (Low/Mid/High) or the experimental Auto Tuner under Advanced Tuning",
        })),
    )
        .into_response()
}

/// Read AutoTune state.
#[utoipa::path(
    get,
    path = "/boards/{name}/auto-tune",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Current AutoTune state", body = AutoTuneStatus),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support AutoTune"),
    ),
)]
async fn get_board_auto_tune(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<AutoTuneStatus>, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }
    #[cfg(feature = "nano3s")]
    {
        Ok(Json(crate::board::nano3s_auto_tune::read_status()))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Enable (`quiet`/`efficient`/`balanced`/`max_hash`) or disable (`null`) the
/// AutoTune. Enabling turns off power-target, temp-target and
/// autotune-hashrate; enabling any of those, or a manual tune, turns it off.
/// Queued behind any other pending directive (the control file is a line queue).
#[utoipa::path(
    patch,
    path = "/boards/{name}/auto-tune",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = AutoTuneRequest,
    responses(
        (status = OK, description = "AutoTune directive queued"),
        (status = BAD_REQUEST, description = "chip_temp_target_c outside 60..88, or target outside 20..140 W / 0.5..12 TH/s"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support AutoTune"),
    ),
)]
async fn patch_board_auto_tune(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<AutoTuneRequest>,
) -> Result<StatusCode, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }
    if req.validate().is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_auto_tune_command(
            req.profile_change(),
            req.chip_temp_target_c,
            req.per_chip,
            req.continuous,
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        let _ = req;
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Unified-dashboard alias of `GET /boards/{name}/auto-tune`.
#[utoipa::path(
    get,
    path = "/boards/{name}/tuner",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Current AutoTune state", body = AutoTuneStatus),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support AutoTune"),
    ),
)]
async fn get_board_tuner(
    state: State<SharedState>,
    name: Path<String>,
) -> Result<Json<AutoTuneStatus>, StatusCode> {
    get_board_auto_tune(state, name).await
}

/// Unified-dashboard alias of `PATCH /boards/{name}/auto-tune`.
#[utoipa::path(
    patch,
    path = "/boards/{name}/tuner",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = AutoTuneRequest,
    responses(
        (status = OK, description = "Tuner directive queued"),
        (status = BAD_REQUEST, description = "chip_temp_target_c outside 60..88, or target outside 20..140 W / 0.5..12 TH/s"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support AutoTune"),
    ),
)]
async fn patch_board_tuner(
    state: State<SharedState>,
    name: Path<String>,
    req: Json<AutoTuneRequest>,
) -> Result<StatusCode, StatusCode> {
    patch_board_auto_tune(state, name, req).await
}

/// Capability document for the unified dashboard (docs/unified-dashboard-spec.md).
#[utoipa::path(
    get,
    path = "/system",
    tag = "system",
    responses(
        (status = OK, description = "Mode, device, power and per-board capabilities"),
    ),
)]
async fn get_system(State(state): State<SharedState>) -> Json<serde_json::Value> {
    use super::system::{BoardCaps, SystemBoard, SystemInfo, build_sha, build_system};
    let names: Vec<(String, String)> = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .map(|b| (b.name, b.model))
        .collect();
    #[cfg(feature = "nano3s")]
    let info = {
        let (_bus_v, _attached, detected_w, override_w, effective_w) = crate::board::nano3s::read_psu_status();
        let contract_w = override_w.or(detected_w);
        let ceiling = Some(effective_w);
        let chips = crate::board::nano3s::get_detail_snapshot().map(|d| d.chips.len() as u32).filter(|n| *n > 0).unwrap_or(super::system::NANO3S_CHIPS);
        SystemInfo {
            mode: "embedded",
            platform: "nano3s-k230".into(),
            version: env!("CARGO_PKG_VERSION"),
            build: build_sha(),
            update: "bundle",
            device_model: Some("Avalon Nano 3S".into()),
            can_reboot: true,
            can_restart_miner: false,
            pool_apply: "live",
            shared_rail: true,
            ceiling_w: ceiling,
            psu_contract_w: contract_w,
            boards: names
                .into_iter()
                .map(|(name, model)| SystemBoard {
                    caps: BoardCaps::nano3s(&name),
                    name,
                    model: Some(model),
                    chips,
                })
                .collect(),
        }
    };
    #[cfg(not(feature = "nano3s"))]
    let info = SystemInfo {
        mode: "host",
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        version: env!("CARGO_PKG_VERSION"),
        build: build_sha(),
        update: "none",
        device_model: None,
        can_reboot: false,
        can_restart_miner: false,
        pool_apply: "live",
        shared_rail: false,
        ceiling_w: None,
        psu_contract_w: None,
        boards: names
            .into_iter()
            .map(|(name, model)| SystemBoard { name, model: Some(model), chips: 0, caps: BoardCaps::generic() })
            .collect(),
    };
    Json(build_system(&info))
}

/// Live-edit fan control, no reboot required.
///
/// Fan commands never touch `power_en`, so they can be sent at any time
/// without affecting the mining chain.
#[utoipa::path(
    patch,
    path = "/boards/{name}/fan",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = BoardFanRequest,
    responses(
        (status = OK, description = "Fan command accepted and applied"),
        (status = BAD_REQUEST, description = "mode=\"manual\" without manual_duty_percent, an invalid mode string, or a value out of range"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support live fan control"),
    ),
)]
async fn patch_board_fan(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<BoardFanRequest>,
) -> Result<StatusCode, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }
    if req.mode.is_none() && req.manual_duty_percent.is_none() && req.chip_temp_target_c.is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(t) = req.chip_temp_target_c
        && !(40.0..=88.0).contains(&t)
    {
        return Err(StatusCode::BAD_REQUEST);
    }

    #[cfg(feature = "nano3s")]
    {
        if req.mode.is_some() || req.manual_duty_percent.is_some() {
            // Always exactly 2 comma-separated fields (mode, duty);
            // empty means "don't change". Parsed by
            // mujina_test_harness.c's control_poll_loop().
            let pct = match req.mode.as_deref() {
                Some("manual") => Some(req.manual_duty_percent.ok_or(StatusCode::BAD_REQUEST)?),
                Some("auto") => None,
                Some(_) => return Err(StatusCode::BAD_REQUEST),
                None => None,
            };
            if req.mode.as_deref() == Some("manual") && pct.is_some_and(|p| p > 100) {
                return Err(StatusCode::BAD_REQUEST);
            }
            let fields = [
                req.mode.clone().unwrap_or_default(),
                pct.map(|p| p.to_string()).unwrap_or_default(),
            ];
            crate::board::nano3s::write_fan_control_command(&format!("fan:{}", fields.join(",")))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        if let Some(t) = req.chip_temp_target_c {
            crate::board::nano3s::write_fan_control_command(&format!("fan_chip_temp_target:{t}"))
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Return the currently persisted/applied fan curve.
#[utoipa::path(
    get,
    path = "/boards/{name}/fan-curve",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Current fan curve points, sorted ascending by temp_c", body = FanCurveResponse),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support a fan curve"),
    ),
)]
async fn get_board_fan_curve(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<FanCurveResponse>, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "nano3s")]
    {
        let points = crate::board::nano3s::read_fan_curve()
            .into_iter()
            .map(|(temp_c, duty_pct)| FanCurvePoint { temp_c, duty_pct })
            .collect();
        Ok(Json(FanCurveResponse { points }))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Set the fan's outlet-temp baseline curve, no reboot required.
///
/// 2-8 points, any order (sorted by `temp_c` before being applied). This
/// is only the baseline -- it's overridden by 100% whenever the hottest
/// chip crosses the active mode's real tuning limit
/// (`PATCH /boards/{name}/temp-target`'s design), independent of outlet
/// temp. Applied live within ~1s and persisted across reboots.
#[utoipa::path(
    patch,
    path = "/boards/{name}/fan-curve",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = FanCurveRequest,
    responses(
        (status = OK, description = "Fan curve updated", body = FanCurveResponse),
        (status = BAD_REQUEST, description = "Fewer than 2 or more than 8 points, or a point outside the allowed range"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support a fan curve"),
    ),
)]
async fn patch_board_fan_curve(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<FanCurveRequest>,
) -> Result<Json<FanCurveResponse>, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }
    if req.points.len() < 2 || req.points.len() > 8 {
        return Err(StatusCode::BAD_REQUEST);
    }
    for p in &req.points {
        if !(0.0..=150.0).contains(&p.temp_c) || !(0.0..=100.0).contains(&p.duty_pct) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }

    #[cfg(feature = "nano3s")]
    {
        let points: Vec<(f64, f64)> = req.points.iter().map(|p| (p.temp_c, p.duty_pct)).collect();
        crate::board::nano3s::write_fan_curve_command(&points)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut sorted = req.points;
        sorted.sort_by(|a, b| a.temp_c.total_cmp(&b.temp_c));
        Ok(Json(FanCurveResponse { points: sorted }))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Pause or resume mining, no reboot required.
///
/// Goes through `board::nano3s::write_pause_command()`, an
/// IPC-coordinated path distinct from the generic
/// `PATCH /api/v0/miner {"paused": ...}` endpoint (which only sets a
/// scheduler flag and does not reach hardware for this board). Pause
/// idles the chain; resume reapplies its operating frequency and voltage.
#[utoipa::path(
    patch,
    path = "/boards/{name}/pause",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = BoardPauseRequest,
    responses(
        (status = OK, description = "Pause/resume command accepted"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support live pause control"),
    ),
)]
async fn patch_board_pause(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<BoardPauseRequest>,
) -> Result<StatusCode, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_pause_command(req.paused)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Return the currently commanded LED state.
#[utoipa::path(
    get,
    path = "/boards/{name}/led",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    responses(
        (status = OK, description = "Current LED state", body = BoardLedState),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support LED control"),
    ),
)]
async fn get_board_led(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<BoardLedState>, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "nano3s")]
    {
        Ok(Json(crate::board::nano3s::get_led_state()))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Live-edit the status LED strip, no reboot required.
///
/// `effect="auto"` (the default) returns the strip to automatic status
/// indication; any other effect hands it to manual control until
/// switched back. Fields left unset keep their current value.
#[utoipa::path(
    patch,
    path = "/boards/{name}/led",
    tag = "boards",
    params(
        ("name" = String, Path, description = "Board name"),
    ),
    request_body = BoardLedRequest,
    responses(
        (status = OK, description = "LED command accepted and applied"),
        (status = BAD_REQUEST, description = "Unknown effect name or malformed color"),
        (status = NOT_FOUND, description = "Board not found"),
        (status = NOT_IMPLEMENTED, description = "This build's board driver doesn't support LED control"),
    ),
)]
async fn patch_board_led(
    State(state): State<SharedState>,
    Path(name): Path<String>,
    Json(req): Json<BoardLedRequest>,
) -> Result<StatusCode, StatusCode> {
    let known = state
        .board_registry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .boards()
        .into_iter()
        .any(|b| b.name == name);
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::write_led_command(req.effect, req.color, req.brightness, req.speed)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        Ok(StatusCode::OK)
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Reboot the device.
///
/// Shells out to the system `reboot` command. Responds `OK` immediately;
/// the actual reboot is spawned after a short delay on a detached task so
/// the HTTP response reaches the client before the connection drops.
#[utoipa::path(
    post,
    path = "/reboot",
    tag = "miner",
    responses(
        (status = OK, description = "Reboot initiated"),
    ),
)]
async fn post_reboot() -> StatusCode {
    trigger_system_reboot();
    StatusCode::OK
}

/// Live path this binary is actually deployed to, and its holding
/// filesystem -- used for the pre-write free-space check.
fn firmware_target_path(target: &str) -> Option<(PathBuf, PathBuf)> {
    match target {
        "mujina-minerd" => Some((PathBuf::from("/data/mujina-minerd"), PathBuf::from("/data"))),
        "harness" => Some((
            PathBuf::from("/mntapp/release/linux/app/mujina_test_harness"),
            PathBuf::from("/mntapp"),
        )),
        // The screen and front-button programs, where
        // deploy/mujina_display_startup.sh runs them from.
        "nano3s_ui" => Some((PathBuf::from("/data/nano3s_ui"), PathBuf::from("/data"))),
        "fb_button" => Some((
            PathBuf::from("/mntapp/release/linux/app/fb_button"),
            PathBuf::from("/mntapp"),
        )),
        _ => None,
    }
}

/// Remove any orphaned `<live_path>.new` staging files left behind by an
/// interrupted or OOM-killed OTA upload so they don't consume `/data` or
/// `/mntapp` space on subsequent boots.
pub(crate) fn cleanup_stale_staged_firmware() {
    for target in BUNDLE_V2_TARGETS {
        if let Some((live_path, _)) = firmware_target_path(target) {
            let staged_path = staged_firmware_path(&live_path);
            match std::fs::remove_file(&staged_path) {
                Ok(()) => {
                    tracing::info!(path = %staged_path.display(), "Removed stale staged firmware file");
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(
                        path = %staged_path.display(),
                        error = %e,
                        "Failed to remove stale staged firmware file"
                    );
                }
            }
        }
    }
}

fn staged_firmware_path(live_path: &FsPath) -> PathBuf {
    let mut s = live_path.as_os_str().to_os_string();
    s.push(".new");
    PathBuf::from(s)
}

/// Free space on `mount_point`, in bytes, via `df -k` -- no new crate
/// dependency, consistent with this codebase's existing pattern of
/// shelling out to system tools (i2cset, reboot, etc.) for one-off system
/// queries rather than linking libc/statvfs directly.
fn free_space_bytes(mount_point: &FsPath) -> Option<u64> {
    let out = std::process::Command::new("df").arg("-k").arg(mount_point).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let fields: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    // `df -k` columns: Filesystem, 1K-blocks, Used, Available, Use%, Mounted.
    fields.get(3)?.parse::<u64>().ok().map(|kb| kb * 1024)
}

/// Drop guard that unlinks any staged `<live_path>.new` files if an upload
/// aborts or returns an error before all sections are swapped into place.
struct StagedCleanupGuard {
    paths: Vec<PathBuf>,
    active: bool,
}

impl StagedCleanupGuard {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            active: true,
        }
    }

    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for StagedCleanupGuard {
    fn drop(&mut self) {
        if self.active {
            for path in &self.paths {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Incremental byte stream reader over `axum::body::Body::into_data_stream()`
/// that never buffers the entire upload in RAM.
struct StreamReader<S> {
    stream: S,
    current: Bytes,
}

impl<S, E> StreamReader<S>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    fn new(stream: S) -> Self {
        Self {
            stream,
            current: Bytes::new(),
        }
    }

    async fn next_chunk(&mut self) -> Result<Option<Bytes>, (StatusCode, String)> {
        if !self.current.is_empty() {
            return Ok(Some(std::mem::take(&mut self.current)));
        }
        while let Some(res) = self.stream.next().await {
            let chunk = res.map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("malformed upload: stream read error: {e}"),
                )
            })?;
            if !chunk.is_empty() {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }

    fn push_back(&mut self, rest: Bytes) {
        if !rest.is_empty() {
            debug_assert!(self.current.is_empty());
            self.current = rest;
        }
    }

    /// Fill `buf` completely from the stream, returning `Ok(false)` if EOF is
    /// reached before `buf` is full.
    async fn read_exact_or_eof(&mut self, buf: &mut [u8]) -> Result<bool, (StatusCode, String)> {
        let mut filled = 0;
        while filled < buf.len() {
            let Some(mut chunk) = self.next_chunk().await? else {
                return Ok(false);
            };
            let take = (buf.len() - filled).min(chunk.len());
            buf[filled..filled + take].copy_from_slice(&chunk[..take]);
            chunk.advance(take);
            if !chunk.is_empty() {
                self.push_back(chunk);
            }
            filled += take;
        }
        Ok(true)
    }
}

/// Streaming validator for a single firmware ELF binary: verifies `\x7fELF` on
/// the first 4 bytes and, for `mujina-minerd`, scans for `nano3s_ipc_` across
/// arbitrary chunk boundaries using a 10-byte rolling tail.
struct SectionValidator<'a> {
    target: &'a str,
    elf_header: [u8; 4],
    elf_len: usize,
    check_nano3s_ipc: bool,
    found_ipc: bool,
    tail: [u8; 10],
    tail_len: usize,
}

impl<'a> SectionValidator<'a> {
    const IPC_NEEDLE: &'static [u8] = b"nano3s_ipc_";
    const TAIL_CAP: usize = 10; // IPC_NEEDLE.len() - 1

    fn new(target: &'a str) -> Self {
        Self {
            target,
            elf_header: [0; 4],
            elf_len: 0,
            check_nano3s_ipc: target == "mujina-minerd",
            found_ipc: false,
            tail: [0; Self::TAIL_CAP],
            tail_len: 0,
        }
    }

    fn feed(&mut self, data: &[u8]) -> Result<(), (StatusCode, String)> {
        if data.is_empty() {
            return Ok(());
        }
        if self.elf_len < 4 {
            let take = (4 - self.elf_len).min(data.len());
            self.elf_header[self.elf_len..self.elf_len + take].copy_from_slice(&data[..take]);
            self.elf_len += take;
            if self.elf_len == 4 && &self.elf_header != b"\x7fELF" {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("{}: not an ELF binary (bad magic)", self.target),
                ));
            }
        }

        if self.check_nano3s_ipc && !self.found_ipc {
            if self.tail_len > 0 {
                let head_take = Self::TAIL_CAP.min(data.len());
                let mut overlap = [0u8; Self::TAIL_CAP * 2];
                overlap[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
                overlap[self.tail_len..self.tail_len + head_take]
                    .copy_from_slice(&data[..head_take]);
                if overlap[..self.tail_len + head_take]
                    .windows(Self::IPC_NEEDLE.len())
                    .any(|w| w == Self::IPC_NEEDLE)
                {
                    self.found_ipc = true;
                }
            }

            if !self.found_ipc && data.len() >= Self::IPC_NEEDLE.len() {
                if data
                    .windows(Self::IPC_NEEDLE.len())
                    .any(|w| w == Self::IPC_NEEDLE)
                {
                    self.found_ipc = true;
                }
            }

            if !self.found_ipc {
                if data.len() >= Self::TAIL_CAP {
                    self.tail.copy_from_slice(&data[data.len() - Self::TAIL_CAP..]);
                    self.tail_len = Self::TAIL_CAP;
                } else {
                    let combined = self.tail_len + data.len();
                    if combined > Self::TAIL_CAP {
                        let drop = combined - Self::TAIL_CAP;
                        self.tail.copy_within(drop..self.tail_len, 0);
                        self.tail_len -= drop;
                    }
                    self.tail[self.tail_len..self.tail_len + data.len()].copy_from_slice(data);
                    self.tail_len += data.len();
                }
            }
        }

        Ok(())
    }

    fn finish(self) -> Result<(), (StatusCode, String)> {
        if self.elf_len < 4 || &self.elf_header != b"\x7fELF" {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{}: not an ELF binary (bad magic)", self.target),
            ));
        }
        if self.check_nano3s_ipc && !self.found_ipc {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "{}: no nano3s_ipc_* symbols found in this binary -- it was very likely built \
                     without the nano3s Cargo feature and would silently run with no board driver at all",
                    self.target
                ),
            ));
        }
        Ok(())
    }
}

fn check_free_space(
    target: &str,
    mount_point: &FsPath,
    needed_upload_bytes: u64,
    free_space: &(dyn Fn(&FsPath) -> Option<u64> + Sync),
) -> Result<(), (StatusCode, String)> {
    let needed = needed_upload_bytes + FIRMWARE_FREE_SPACE_MARGIN_BYTES;
    match free_space(mount_point) {
        Some(free) if free < needed => Err((
            StatusCode::INSUFFICIENT_STORAGE,
            format!(
                "{target}: not enough free space on {}: {free} bytes free, need {needed} \
                 (upload size + {FIRMWARE_FREE_SPACE_MARGIN_BYTES}-byte margin)",
                mount_point.display()
            ),
        )),
        Some(_) => Ok(()),
        None => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{target}: couldn't determine free space on {}", mount_point.display()),
        )),
    }
}

/// Process-wide mutual exclusion for firmware uploads so concurrent requests
/// (e.g. a user retry after client timeout, or a double-click) cannot unlink
/// and overwrite `<live_path>.new` while another upload is staging or swapping.
static FIRMWARE_UPLOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn finalize_staged_file(
    target: &str,
    mut file: std::fs::File,
    staged_path: &FsPath,
) -> Result<(), (StatusCode, String)> {
    file.flush().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{target}: failed to flush {}: {e}", staged_path.display()),
        )
    })?;
    file.sync_all().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{target}: failed to sync {}: {e}", staged_path.display()),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged_path, std::fs::Permissions::from_mode(0o755)).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{target}: failed to chmod {}: {e}", staged_path.display()),
            )
        })?;
    }
    Ok(())
}

async fn finalize_staged_file_async(
    target: &'static str,
    file: std::fs::File,
    staged_path: PathBuf,
) -> Result<(), (StatusCode, String)> {
    tokio::task::spawn_blocking(move || finalize_staged_file(target, file, &staged_path))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{target}: finalize task failed: {e}"),
            )
        })?
}

async fn swap_staged_files_async(
    pairs: Vec<(String, PathBuf, PathBuf)>,
) -> Result<(), (StatusCode, String)> {
    tokio::task::spawn_blocking(move || {
        for (target, live_path, staged_path) in &pairs {
            std::fs::rename(staged_path, live_path).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "{target}: staged but failed to swap in {}: {e}",
                        live_path.display()
                    ),
                )
            })?;
            if let Some(parent) = live_path.parent()
                && let Ok(dir) = std::fs::File::open(parent)
            {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("swap task failed: {e}"),
        )
    })?
}

/// Upload and apply a new `mujina-minerd` or harness binary, then reboot.
///
/// `target` is `mujina-minerd` or `harness`. Body is the raw ELF binary
/// (`application/octet-stream`), no multipart wrapper. Streams directly to
/// `<path>.new` without buffering the upload in RAM, validating ELF magic and,
/// for `mujina-minerd` specifically, the presence of `nano3s_ipc_` symbol
/// strings -- the same sanity check `build_mujina_minerd.sh` itself runs,
/// catching a build that silently compiled out the `nano3s` Cargo feature.
///
/// One-step by design: on success, the binary is already swapped in when
/// this responds, and a full device reboot is already in flight (not a
/// process-only restart -- swapping either binary in place and only
/// killing the process leaves the RT-Smart core's IPC handle stale, a
/// real, previously-hit failure mode for `mujina-minerd`; the harness
/// holds no such handle but reboots the same way for consistency and
/// because a fresh boot is the only state this endpoint has actually
/// verified working). There is no confirmation step -- a successful
/// upload commits to applying it.
#[utoipa::path(
    post,
    path = "/firmware/{target}",
    tag = "miner",
    params(
        ("target" = String, Path, description = "\"mujina-minerd\" or \"harness\""),
    ),
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = OK, description = "Binary swapped in, reboot initiated", body = FirmwareUploadResponse),
        (status = BAD_REQUEST, description = "Unknown target, empty/oversized body, bad ELF magic, or (mujina-minerd) missing nano3s feature symbols"),
        (status = INSUFFICIENT_STORAGE, description = "Not enough free space on the target partition"),
        (status = INTERNAL_SERVER_ERROR, description = "Write or rename failed"),
    ),
)]
async fn post_firmware_upload(
    Path(target): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<FirmwareUploadResponse>, (StatusCode, String)> {
    let content_length = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    handle_firmware_upload_with(
        target,
        content_length,
        body,
        &FIRMWARE_UPLOAD_LOCK,
        &firmware_target_path,
        &free_space_bytes,
        schedule_reboot,
    )
    .await
}

async fn handle_firmware_upload_with<F>(
    target: String,
    content_length: Option<u64>,
    body: Body,
    upload_lock: &tokio::sync::Mutex<()>,
    resolve_target: &(dyn Fn(&str) -> Option<(PathBuf, PathBuf)> + Sync),
    free_space: &(dyn Fn(&FsPath) -> Option<u64> + Sync),
    on_reboot: F,
) -> Result<Json<FirmwareUploadResponse>, (StatusCode, String)>
where
    F: FnOnce() + Send,
{
    let _upload_guard = upload_lock.try_lock().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "firmware update already in progress".to_string(),
        )
    })?;

    let Some((live_path, mount_point)) = resolve_target(&target) else {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "unknown target {target:?} (want \"mujina-minerd\", \"harness\", \"nano3s_ui\" or \"fb_button\")"
            ),
        ));
    };

    let staged_path = staged_firmware_path(&live_path);
    // Unlink any stale `.new` BEFORE checking free space so a previous aborted
    // or OOM-killed upload never causes a false 507 INSUFFICIENT_STORAGE.
    let _ = std::fs::remove_file(&staged_path);

    if let Some(len) = content_length {
        if len < FIRMWARE_MIN_UPLOAD_BYTES as u64 {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{target}: upload too small ({len} bytes) -- looks empty or truncated"),
            ));
        }
        if len > FIRMWARE_MAX_UPLOAD_BYTES as u64 {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{target}: upload too large ({len} bytes)"),
            ));
        }
        check_free_space(&target, &mount_point, len, free_space)?;
    } else {
        check_free_space(&target, &mount_point, FIRMWARE_MIN_UPLOAD_BYTES as u64, free_space)?;
    }

    let mut guard = StagedCleanupGuard::new();
    let mut file = std::fs::File::create(&staged_path).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{target}: failed to create {}: {e}", staged_path.display()),
        )
    })?;
    guard.track(staged_path.clone());

    let mut reader = StreamReader::new(body.into_data_stream());
    let mut validator = SectionValidator::new(&target);
    let mut total_bytes: usize = 0;

    while let Some(chunk) = reader.next_chunk().await? {
        let next_total = total_bytes.saturating_add(chunk.len());
        if next_total > FIRMWARE_MAX_UPLOAD_BYTES {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{target}: upload too large (> {FIRMWARE_MAX_UPLOAD_BYTES} bytes)"),
            ));
        }
        validator.feed(&chunk)?;
        file.write_all(&chunk).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{target}: failed to write {}: {e}", staged_path.display()),
            )
        })?;
        total_bytes = next_total;
    }

    if total_bytes < FIRMWARE_MIN_UPLOAD_BYTES {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("{target}: upload too small ({total_bytes} bytes) -- looks empty or truncated"),
        ));
    }
    if let Some(expected) = content_length
        && total_bytes as u64 != expected
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("{target}: upload truncated ({total_bytes} of {expected} bytes)"),
        ));
    }
    if content_length.is_none() {
        check_free_space(&target, &mount_point, 0, free_space)?;
    }

    validator.finish()?;
    let target_label: &'static str = BUNDLE_V2_TARGETS
        .iter()
        .copied()
        .find(|t| *t == target)
        .unwrap_or("harness");
    finalize_staged_file_async(target_label, file, staged_path.clone()).await?;
    swap_staged_files_async(vec![(target.clone(), live_path, staged_path)]).await?;
    guard.defuse();

    on_reboot();

    Ok(Json(FirmwareUploadResponse {
        ok: true,
        target,
        size: total_bytes,
        detail: "swapped in, rebooting now".to_string(),
    }))
}

fn trigger_system_reboot() {
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Signal supervisor watchdog via /sharefs
        let _ = std::fs::write("/sharefs/reboot_request", b"reboot");
        // Flush filesystem buffers
        let _ = std::process::Command::new("/bin/sync").status();
        let _ = std::process::Command::new("sync").status();
        // Execute immediate hardware reboot
        let res = std::process::Command::new("/sbin/reboot").arg("-f").status();
        if res.is_err() {
            let _ = std::process::Command::new("reboot").arg("-f").status();
        }
    });
}

fn schedule_reboot() {
    trigger_system_reboot();
}

/// Bundle format for `POST /firmware/bundle`:
/// 8-byte magic `b"MJBUNDL1"`, then for each of `mujina-minerd` and `harness`
/// in that fixed order: a 4-byte little-endian length followed by that
/// many bytes (length 0 means "not included in this bundle" -- the
/// bundle only needs to touch one binary if that's all the caller wants
/// to change, while still going through the single-reboot bundle path).
/// See `pack_firmware_bundle.py` for the matching packer.
///
/// `b"MJBUNDL2"` is the same, with two more sections after those:
/// `nano3s_ui` (the screen) and `fb_button` (the front button), so one
/// upload can update everything the web page can reach.
const BUNDLE_MAGIC: &[u8; 8] = b"MJBUNDL1";
const BUNDLE_MAGIC_V2: &[u8; 8] = b"MJBUNDL2";
const BUNDLE_V1_TARGETS: [&str; 2] = ["mujina-minerd", "harness"];
const BUNDLE_V2_TARGETS: [&str; 4] = ["mujina-minerd", "harness", "nano3s_ui", "fb_button"];

/// Upload one file that updates mujina-minerd and/or the harness in a
/// single reboot, instead of running the single-target endpoint twice
/// (which would reboot twice -- once per upload). See `pack_firmware_bundle.py`
/// for the packer that builds one from locally-built binaries.
///
/// Both included binaries are streamed directly to `<path>.new`, validated
/// incrementally (same checks as the single-target endpoint), and synced
/// *before* either is renamed into place, so a bad second binary can't leave
/// the pair mismatched -- either both apply or neither does.
#[utoipa::path(
    post,
    path = "/firmware/bundle",
    tag = "miner",
    request_body(content = Vec<u8>, content_type = "application/octet-stream"),
    responses(
        (status = OK, description = "All included binaries swapped in, reboot initiated", body = FirmwareBundleResponse),
        (status = BAD_REQUEST, description = "Malformed bundle, or a section failed the same checks the single-target endpoint runs"),
        (status = INSUFFICIENT_STORAGE, description = "Not enough free space for one of the included binaries"),
        (status = INTERNAL_SERVER_ERROR, description = "Write, chmod, or rename failed"),
    ),
)]
async fn post_firmware_bundle(body: Body) -> Result<Json<FirmwareBundleResponse>, (StatusCode, String)> {
    handle_firmware_bundle_with(
        body,
        &FIRMWARE_UPLOAD_LOCK,
        &firmware_target_path,
        &free_space_bytes,
        schedule_reboot,
    )
    .await
}

async fn handle_firmware_bundle_with<F>(
    body: Body,
    upload_lock: &tokio::sync::Mutex<()>,
    resolve_target: &(dyn Fn(&str) -> Option<(PathBuf, PathBuf)> + Sync),
    free_space: &(dyn Fn(&FsPath) -> Option<u64> + Sync),
    on_reboot: F,
) -> Result<Json<FirmwareBundleResponse>, (StatusCode, String)>
where
    F: FnOnce() + Send,
{
    let _upload_guard = upload_lock.try_lock().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "firmware update already in progress".to_string(),
        )
    })?;

    let bad = |msg: &str| (StatusCode::BAD_REQUEST, format!("malformed bundle: {msg}"));
    let mut reader = StreamReader::new(body.into_data_stream());

    let mut magic = [0u8; 8];
    if !reader.read_exact_or_eof(&mut magic).await? {
        return Err(bad("bad magic (expected \"MJBUNDL1\" or \"MJBUNDL2\") -- file is empty"));
    }
    let targets: &[&'static str] = if &magic == BUNDLE_MAGIC {
        &BUNDLE_V1_TARGETS
    } else if &magic == BUNDLE_MAGIC_V2 {
        &BUNDLE_V2_TARGETS
    } else {
        return Err(bad(
            "bad magic (expected \"MJBUNDL1\" or \"MJBUNDL2\") -- build the bundle with pack_firmware_bundle.py, don't concatenate the binaries by hand",
        ));
    };

    let mut guard = StagedCleanupGuard::new();
    let mut staged: Vec<(&'static str, PathBuf, PathBuf)> = Vec::new();

    for &target in targets {
        let mut len_bytes = [0u8; 4];
        if !reader.read_exact_or_eof(&mut len_bytes).await? {
            return Err(bad("truncated -- missing a length field"));
        }
        let len = u32::from_le_bytes(len_bytes) as usize;
        if len == 0 {
            continue;
        }

        if len < FIRMWARE_MIN_UPLOAD_BYTES {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{target}: upload too small ({len} bytes) -- looks empty or truncated"),
            ));
        }
        if len > FIRMWARE_MAX_UPLOAD_BYTES {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{target}: upload too large ({len} bytes)"),
            ));
        }

        let Some((live_path, mount_point)) = resolve_target(target) else {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("unknown target {target:?}"),
            ));
        };
        let staged_path = staged_firmware_path(&live_path);

        // Unlink any stale `.new` BEFORE checking free space so a previous
        // aborted upload doesn't cause a false 507 INSUFFICIENT_STORAGE.
        let _ = std::fs::remove_file(&staged_path);
        check_free_space(target, &mount_point, len as u64, free_space)?;

        let mut file = std::fs::File::create(&staged_path).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{target}: failed to create {}: {e}", staged_path.display()),
            )
        })?;
        guard.track(staged_path.clone());

        let mut validator = SectionValidator::new(target);
        let mut remaining = len;
        while remaining > 0 {
            let Some(mut chunk) = reader.next_chunk().await? else {
                return Err(bad("truncated -- section length runs past end of file"));
            };
            let take = remaining.min(chunk.len());
            let slice = &chunk[..take];
            validator.feed(slice)?;
            file.write_all(slice).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("{target}: failed to write {}: {e}", staged_path.display()),
                )
            })?;
            chunk.advance(take);
            if !chunk.is_empty() {
                reader.push_back(chunk);
            }
            remaining -= take;
        }

        validator.finish()?;
        finalize_staged_file_async(target, file, staged_path.clone()).await?;
        staged.push((target, live_path, staged_path));
    }

    if staged.is_empty() {
        return Err(bad("every section empty -- nothing to apply"));
    }

    if reader.next_chunk().await?.is_some() {
        return Err(bad("trailing bytes after the last section"));
    }

    let swap_pairs = staged
        .iter()
        .map(|(target, live, staged_p)| ((*target).to_string(), live.clone(), staged_p.clone()))
        .collect();
    swap_staged_files_async(swap_pairs).await?;
    guard.defuse();

    on_reboot();

    Ok(Json(FirmwareBundleResponse {
        ok: true,
        applied: staged.iter().map(|(target, _, _)| (*target).to_string()).collect(),
        detail: "swapped in, rebooting now".to_string(),
    }))
}

/// Pool 1, for clients that predate `GET /api/v0/pools`.
///
/// The password is never returned.
#[utoipa::path(
    get,
    path = "/pool",
    tag = "miner",
    responses(
        (status = OK, description = "Pool 1", body = PoolConfigResponse),
    ),
)]
async fn get_pool() -> Json<PoolConfigResponse> {
    Json(pool1_response())
}

/// Update pool 1 and apply it immediately. Other pools and their weights
/// are left as they are. A process restart is not used: it would leave
/// the Core 1 IPC handle stale.
#[utoipa::path(
    patch,
    path = "/pool",
    tag = "miner",
    request_body = PoolConfigRequest,
    responses(
        (status = OK, description = "Pool 1 saved and applied", body = PoolConfigResponse),
        (status = BAD_REQUEST, description = "No fields set, or url isn't a stratum+tcp:// \
            or valid stratum2+tcp://host:port/key URL. stratum+ssl:// is refused (no Stratum TLS)"),
        (status = INTERNAL_SERVER_ERROR, description = "Failed to write the config file"),
    ),
)]
async fn patch_pool(
    State(state): State<SharedState>,
    Json(req): Json<PoolConfigRequest>,
) -> Result<Json<PoolConfigResponse>, (StatusCode, String)> {
    if req.url.is_none() && req.user.is_none() && req.password.is_none() {
        return Err((StatusCode::BAD_REQUEST, "no fields set".to_string()));
    }
    if let Some(url) = &req.url
        && let Err(reason) = crate::pool_config::check_url(url)
    {
        return Err((StatusCode::BAD_REQUEST, reason.to_string()));
    }

    let mut pools = crate::pool_config::load_pools();
    if pools.is_empty() {
        let url = req
            .url
            .clone()
            .ok_or((StatusCode::BAD_REQUEST, "url is required".to_string()))?;
        pools.push(crate::pool_config::PoolEntry {
            url,
            user: req.user.unwrap_or_default(),
            pass: req.password.unwrap_or_default(),
            weight: 100,
        });
    } else {
        if let Some(url) = req.url {
            pools[0].url = url;
        }
        if let Some(user) = req.user {
            pools[0].user = user;
        }
        if let Some(pass) = req.password {
            pools[0].pass = pass;
        }
    }
    crate::pool_config::save_pools(&pools).map_err(save_error)?;
    let _ = state.pool_reload_tx.send(pools).await;
    Ok(Json(pool1_response()))
}

fn pool1_response() -> PoolConfigResponse {
    let pools = crate::pool_config::load_pools();
    if let Some(pool) = pools.first() {
        return PoolConfigResponse {
            url: Some(pool.url.clone()),
            user: Some(pool.user.clone()),
            password_set: !pool.pass.is_empty(),
        };
    }
    let cfg = crate::pool_config::load();
    PoolConfigResponse {
        url: cfg.url,
        user: cfg.user,
        password_set: cfg.pass.is_some(),
    }
}

fn pool_link_state(weight: u16, connected: bool, failed: bool) -> &'static str {
    if connected {
        "connected"
    } else if weight == 0 {
        "standby"
    } else if failed {
        "down"
    } else {
        "connecting"
    }
}

/// Every configured pool, plus live status. Passwords are never returned;
/// `password_set` says whether one is stored.
#[utoipa::path(
    get,
    path = "/pools",
    tag = "miner",
    responses(
        (status = OK, description = "Configured pools and live status", body = PoolsResponse),
    ),
)]
async fn get_pools(State(state): State<SharedState>) -> Json<PoolsResponse> {
    let telemetry = state.miner_telemetry();
    let pools = crate::pool_config::load_pools()
        .into_iter()
        .map(|pool| {
            let live = telemetry.sources.iter().find(|s| s.url.as_deref() == Some(pool.url.as_str()));
            let connected = live.map(|s| s.connected).unwrap_or(false);
            let sv2 = crate::pool_config::is_sv2_url(&pool.url);
            PoolStatus {
                url: pool.url,
                user: pool.user,
                password_set: !pool.pass.is_empty(),
                weight: pool.weight,
                connected,
                difficulty: live.and_then(|s| s.difficulty),
                accepted: live.map(|s| s.accepted).unwrap_or(0),
                rejected: live.map(|s| s.rejected).unwrap_or(0),
                hashrate_10m: live.map(|s| s.hashrate_10m).unwrap_or(0),
                hashrate_1h: live.map(|s| s.hashrate_1h).unwrap_or(0),
                reject_reasons: live.map(|s| s.reject_reasons.clone()).unwrap_or_default(),
                shares_low_diff: live.map(|s| s.shares_low_diff).unwrap_or(0),
                state: pool_link_state(
                    pool.weight,
                    connected,
                    live.and_then(|s| s.last_error.as_ref()).is_some(),
                )
                .to_string(),
                last_error: live.and_then(|s| s.last_error.clone()),
                protocol: if sv2 { "sv2" } else { "sv1" }.to_string(),
                encrypted: sv2,
                latency_ms: live.map(|s| s.latency_ms.clone()).unwrap_or_default(),
            }
        })
        .collect();
    Json(PoolsResponse { pools })
}

/// Replace the pool set and apply it immediately, in this process.
///
/// At most 4 pools. Weights are percents and must sum to 100. A weight of
/// 0 keeps the pool as a failover backup. URLs must be `stratum+tcp://` or
/// Stratum V2 `stratum2+tcp://host:port/<authority_key>`; `stratum+ssl://`
/// is refused until Stratum TLS is implemented (never dialed as plaintext).
/// The V2 authority key's Base58Check checksum is verified here, so a typo
/// is a 400 rather than a failed handshake later. Omitting `password` keeps
/// the stored password when the url and user are unchanged.
#[utoipa::path(
    put,
    path = "/pools",
    tag = "miner",
    request_body = PoolsPutRequest,
    responses(
        (status = OK, description = "Pools saved and applied", body = PoolsResponse),
        (status = BAD_REQUEST, description = "More than 4 pools, weights do not sum to 100, \
            a URL is not stratum+tcp:// or stratum2+tcp://host:port/key (stratum+ssl:// \
            is refused), or a Stratum V2 authority key fails its checksum"),
        (status = INTERNAL_SERVER_ERROR, description = "Failed to write the config file"),
    ),
)]
async fn put_pools(
    State(state): State<SharedState>,
    Json(req): Json<PoolsPutRequest>,
) -> Result<Json<PoolsResponse>, (StatusCode, String)> {
    let existing = crate::pool_config::load_pools();
    let mut pools = Vec::with_capacity(req.pools.len());
    for put in &req.pools {
        let pass = match &put.password {
            Some(password) => password.clone(),
            None => existing
                .iter()
                .find(|e| e.url == put.url && e.user == put.user)
                .map(|e| e.pass.clone())
                .unwrap_or_default(),
        };
        pools.push(crate::pool_config::PoolEntry {
            url: put.url.clone(),
            user: put.user.clone(),
            pass,
            weight: put.weight,
        });
    }
    if let Err(reason) = crate::pool_config::validate(&pools) {
        return Err((StatusCode::BAD_REQUEST, reason.to_string()));
    }
    crate::pool_config::save_pools(&pools).map_err(save_error)?;
    let _ = state.pool_reload_tx.send(pools).await;
    Ok(get_pools(State(state)).await)
}

/// A set `save_pools` refuses (for example a stored `stratum+ssl://` pool
/// 1 kept by a PATCH) is the caller's error, not the server's.
fn save_error(e: std::io::Error) -> (StatusCode, String) {
    let status = if e.kind() == std::io::ErrorKind::InvalidInput {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, e.to_string())
}

/// Upload a custom display image (MJIMG001 container, 240x240 RGB565,
/// at most 120 KiB). Replaces the stored image.
#[utoipa::path(
    put,
    path = "/display/image",
    tag = "miner",
    request_body(content = Vec<u8>, description = "MJIMG001 container", content_type = "application/octet-stream"),
    responses(
        (status = OK, description = "Image stored", body = DisplayState),
        (status = BAD_REQUEST, description = "Not a valid MJIMG001 container"),
        (status = TOO_MANY_REQUESTS, description = "Upload rate limit (one per 5 s)"),
        (status = INSUFFICIENT_STORAGE, description = "Storing it would eat into the OTA headroom"),
        (status = NOT_IMPLEMENTED, description = "Display controller unavailable in this build"),
    ),
)]
async fn put_display_image(body: Bytes) -> Result<Json<DisplayState>, (StatusCode, String)> {
    #[cfg(feature = "nano3s")]
    {
        use crate::board::nano3s_display_image as img;
        let free = free_space_bytes(FsPath::new("/data"));
        match img::store(&body, free) {
            Ok(_) => Ok(Json(crate::board::nano3s::get_display_state())),
            Err(e) => {
                let status = match e {
                    img::ImageError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
                    img::ImageError::NoSpace { .. } => StatusCode::INSUFFICIENT_STORAGE,
                    img::ImageError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
                    _ => StatusCode::BAD_REQUEST,
                };
                Err((status, e.to_string()))
            }
        }
    }
    #[cfg(not(feature = "nano3s"))]
    {
        let _ = body;
        Err((StatusCode::NOT_IMPLEMENTED, "display image upload unavailable".into()))
    }
}

/// Delete the custom display image. If the `custom` page is showing, the
/// panel falls back to mujina-logo.
#[utoipa::path(
    delete,
    path = "/display/image",
    tag = "miner",
    responses(
        (status = OK, description = "Image deleted (or none stored)", body = DisplayState),
        (status = NOT_IMPLEMENTED, description = "Display controller unavailable in this build"),
    ),
)]
async fn delete_display_image() -> Result<Json<DisplayState>, (StatusCode, String)> {
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s_display_image::delete().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Json(crate::board::nano3s::get_display_state()))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err((StatusCode::NOT_IMPLEMENTED, "display image upload unavailable".into()))
    }
}

/// Return the current LCD visual theme and page state.
#[utoipa::path(
    get,
    path = "/display",
    tag = "miner",
    responses(
        (status = OK, description = "Current display state", body = DisplayState),
        (status = NOT_IMPLEMENTED, description = "Display controller unavailable in this build"),
    ),
)]
async fn get_display() -> Result<Json<DisplayState>, StatusCode> {
    #[cfg(feature = "nano3s")]
    {
        Ok(Json(crate::board::nano3s::get_display_state()))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Update the LCD visual theme (and optionally active page), synced live with the unit.
#[utoipa::path(
    patch,
    path = "/display",
    tag = "miner",
    request_body = DisplayPatchRequest,
    responses(
        (status = OK, description = "Display state updated", body = DisplayState),
        (status = BAD_REQUEST, description = "Invalid theme or page name"),
        (status = INTERNAL_SERVER_ERROR, description = "Failed to persist display state"),
        (status = NOT_IMPLEMENTED, description = "Display controller unavailable in this build"),
    ),
)]
async fn patch_display(
    Json(req): Json<DisplayPatchRequest>,
) -> Result<Json<DisplayState>, StatusCode> {
    #[cfg(feature = "nano3s")]
    {
        if let Some(o) = &req.overlay {
            o.validate().map_err(|msg| {
                eprintln!("[api/display] bad overlay: {msg}");
                StatusCode::BAD_REQUEST
            })?;
            o.save().map_err(|e| {
                eprintln!("[api/display] overlay save failed: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
        }
        crate::board::nano3s::write_display_command(req.theme, req.page)
            .map(Json)
            .map_err(|e| match e {
                crate::board::nano3s::DisplayError::BadRequest(msg) => {
                    eprintln!("[api/display] bad request: {msg}");
                    StatusCode::BAD_REQUEST
                }
                crate::board::nano3s::DisplayError::Io(msg) => {
                    eprintln!("[api/display] I/O error: {msg}");
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            })
    }
    #[cfg(not(feature = "nano3s"))]
    {
        let _ = req;
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Night mode: the front lights and the screen, on or off as one.
#[utoipa::path(
    get,
    path = "/night",
    tag = "miner",
    responses(
        (status = OK, description = "Night mode now", body = crate::board::nano3s_night::NightState),
        (status = NOT_IMPLEMENTED, description = "No night mode in this build"),
    ),
)]
async fn get_night() -> Result<Json<crate::board::nano3s_night::NightState>, StatusCode> {
    #[cfg(feature = "nano3s")]
    {
        Ok(Json(crate::board::nano3s::get_night()))
    }
    #[cfg(not(feature = "nano3s"))]
    {
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Turn night mode on (lights off, screen off and its backlight with it) or
/// off (both put back as they were). Survives a restart.
#[utoipa::path(
    patch,
    path = "/night",
    tag = "miner",
    request_body = crate::board::nano3s_night::NightRequest,
    responses(
        (status = OK, description = "Night mode set", body = crate::board::nano3s_night::NightState),
        (status = INTERNAL_SERVER_ERROR, description = "The lights or the screen could not be set"),
        (status = NOT_IMPLEMENTED, description = "No night mode in this build"),
    ),
)]
async fn patch_night(
    Json(req): Json<crate::board::nano3s_night::NightRequest>,
) -> Result<Json<crate::board::nano3s_night::NightState>, StatusCode> {
    #[cfg(feature = "nano3s")]
    {
        crate::board::nano3s::set_night(req.on).map(Json).map_err(|e| {
            eprintln!("[api/night] {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })
    }
    #[cfg(not(feature = "nano3s"))]
    {
        let _ = req;
        Err(StatusCode::NOT_IMPLEMENTED)
    }
}

/// Return all registered job sources.
#[utoipa::path(
    get,
    path = "/sources",
    tag = "sources",
    responses(
        (status = OK, description = "List of job sources", body = Vec<SourceTelemetry>),
    ),
)]
async fn get_sources(State(state): State<SharedState>) -> Json<Vec<SourceTelemetry>> {
    Json(state.miner_telemetry_rx.borrow().sources.clone())
}

/// Return a single source by name, or 404 if not found.
#[utoipa::path(
    get,
    path = "/sources/{name}",
    tag = "sources",
    params(
        ("name" = String, Path, description = "Source name"),
    ),
    responses(
        (status = OK, description = "Source details", body = SourceTelemetry),
        (status = NOT_FOUND, description = "Source not found"),
    ),
)]
async fn get_source(
    State(state): State<SharedState>,
    Path(name): Path<String>,
) -> Result<Json<SourceTelemetry>, StatusCode> {
    state
        .miner_telemetry_rx
        .borrow()
        .sources
        .iter()
        .find(|s| s.name == name)
        .cloned()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mujina-v0-firmware-test-{}-{}-{id}",
                std::process::id(),
                label
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn minerd_live(&self) -> PathBuf {
            self.path.join("mujina-minerd")
        }

        fn harness_live(&self) -> PathBuf {
            self.path.join("mujina_test_harness")
        }

        fn resolver(&self) -> impl Fn(&str) -> Option<(PathBuf, PathBuf)> + '_ {
            move |target| match target {
                "mujina-minerd" => Some((self.minerd_live(), self.path.clone())),
                "harness" => Some((self.harness_live(), self.path.clone())),
                "nano3s_ui" | "fb_button" => Some((self.path.join(target), self.path.clone())),
                _ => None,
            }
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn make_elf(size: usize, marker: Option<(&[u8], usize)>) -> Vec<u8> {
        assert!(size >= 4);
        let mut buf = vec![0xAAu8; size];
        buf[..4].copy_from_slice(b"\x7fELF");
        if let Some((bytes, offset)) = marker {
            buf[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        buf
    }

    fn make_bundle(minerd: Option<&[u8]>, harness: Option<&[u8]>) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(BUNDLE_MAGIC);
        for sec in [minerd, harness] {
            match sec {
                Some(data) => {
                    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                    out.extend_from_slice(data);
                }
                None => {
                    out.extend_from_slice(&0u32.to_le_bytes());
                }
            }
        }
        out
    }

    fn chunked_body(data: Vec<u8>, chunk_size: usize) -> Body {
        let chunks: Vec<Result<Bytes, std::io::Error>> = data
            .chunks(chunk_size)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        Body::from_stream(futures::stream::iter(chunks))
    }

    fn split_at_offsets_body(data: &[u8], split_offsets: &[usize]) -> Body {
        let mut chunks = Vec::new();
        let mut prev = 0;
        for &off in split_offsets {
            if off > prev && off <= data.len() {
                chunks.push(Ok::<Bytes, std::io::Error>(Bytes::copy_from_slice(
                    &data[prev..off],
                )));
                prev = off;
            }
        }
        if prev < data.len() {
            chunks.push(Ok(Bytes::copy_from_slice(&data[prev..])));
        }
        Body::from_stream(futures::stream::iter(chunks))
    }

    #[tokio::test]
    async fn valid_streaming_bundle_stages_and_swaps() {
        let dir = TestTempDir::new("valid_bundle");
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 1024)));
        let harness = make_elf(FIRMWARE_MIN_UPLOAD_BYTES + 123, None);
        let bundle = make_bundle(Some(&minerd), Some(&harness));

        let rebooted = AtomicBool::new(false);
        let res = handle_firmware_bundle_with(
            chunked_body(bundle, 1024),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .expect("valid bundle should succeed");

        assert!(res.0.ok);
        assert_eq!(res.0.applied, vec!["mujina-minerd", "harness"]);
        assert!(rebooted.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(dir.minerd_live()).unwrap(), minerd);
        assert_eq!(std::fs::read(dir.harness_live()).unwrap(), harness);
        assert!(!staged_firmware_path(&dir.minerd_live()).exists());
        assert!(!staged_firmware_path(&dir.harness_live()).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.minerd_live())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    fn make_bundle_v2(sections: [Option<&[u8]>; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(BUNDLE_MAGIC_V2);
        for sec in sections {
            let data = sec.unwrap_or(&[]);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    #[tokio::test]
    async fn v2_bundle_updates_the_screen_and_button_programs() {
        let dir = TestTempDir::new("v2_bundle");
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 1024)));
        let ui = make_elf(FIRMWARE_MIN_UPLOAD_BYTES + 7, None);
        let button = make_elf(FIRMWARE_MIN_UPLOAD_BYTES + 9, None);
        let bundle = make_bundle_v2([Some(&minerd), None, Some(&ui), Some(&button)]);

        let rebooted = AtomicBool::new(false);
        let res = handle_firmware_bundle_with(
            chunked_body(bundle, 4096),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .expect("v2 bundle should succeed");

        assert_eq!(res.0.applied, vec!["mujina-minerd", "nano3s_ui", "fb_button"]);
        assert!(rebooted.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(dir.minerd_live()).unwrap(), minerd);
        assert_eq!(std::fs::read(dir.path.join("nano3s_ui")).unwrap(), ui);
        assert_eq!(std::fs::read(dir.path.join("fb_button")).unwrap(), button);
        assert!(!dir.harness_live().exists());
    }

    #[tokio::test]
    async fn v2_bundle_screen_program_must_be_an_elf() {
        let dir = TestTempDir::new("v2_bad_ui");
        let mut ui = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, None);
        ui[..4].copy_from_slice(b"PK\x03\x04");
        let bundle = make_bundle_v2([None, None, Some(&ui), None]);
        let err = handle_firmware_bundle_with(
            chunked_body(bundle, 4096),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || panic!("must not reboot"),
        )
        .await
        .expect_err("a non-ELF screen program is refused");
        assert!(err.1.contains("nano3s_ui"), "unexpected msg: {}", err.1);
        assert!(!dir.path.join("nano3s_ui").exists());
    }

    #[test]
    fn the_screen_and_button_programs_resolve_to_their_run_paths() {
        assert_eq!(
            firmware_target_path("nano3s_ui"),
            Some((PathBuf::from("/data/nano3s_ui"), PathBuf::from("/data")))
        );
        assert_eq!(
            firmware_target_path("fb_button"),
            Some((
                PathBuf::from("/mntapp/release/linux/app/fb_button"),
                PathBuf::from("/mntapp")
            ))
        );
        assert_eq!(firmware_target_path("ble_setup"), None);
    }

    #[tokio::test]
    async fn bundle_bad_magic_rejected() {
        let dir = TestTempDir::new("bad_magic");
        let mut bundle = make_bundle(None, Some(&make_elf(FIRMWARE_MIN_UPLOAD_BYTES, None)));
        bundle[..8].copy_from_slice(b"BADMAGIC");

        let rebooted = AtomicBool::new(false);
        let (status, msg) = handle_firmware_bundle_with(
            chunked_body(bundle, 512),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("bad magic"), "unexpected msg: {msg}");
        assert!(!rebooted.load(Ordering::SeqCst));
        assert!(!dir.harness_live().exists());
    }

    #[tokio::test]
    async fn bundle_truncated_stream_cleans_up_all_staged_files() {
        let dir = TestTempDir::new("truncated");
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 512)));
        let harness = make_elf(FIRMWARE_MIN_UPLOAD_BYTES + 1000, None);
        let mut bundle = make_bundle(Some(&minerd), Some(&harness));
        // Truncate inside section 2 after section 1 has already been staged.
        bundle.truncate(bundle.len() - 500);

        let rebooted = AtomicBool::new(false);
        let (status, msg) = handle_firmware_bundle_with(
            chunked_body(bundle, 4096),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("truncated"), "unexpected msg: {msg}");
        assert!(!rebooted.load(Ordering::SeqCst));
        assert!(!dir.minerd_live().exists());
        assert!(!dir.harness_live().exists());
        assert!(!staged_firmware_path(&dir.minerd_live()).exists());
        assert!(!staged_firmware_path(&dir.harness_live()).exists());
    }

    #[tokio::test]
    async fn bundle_trailing_bytes_rejected_and_cleaned_up() {
        let dir = TestTempDir::new("trailing");
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 512)));
        let harness = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, None);
        let mut bundle = make_bundle(Some(&minerd), Some(&harness));
        bundle.extend_from_slice(b"EXTRA_TRAILING_BYTES");

        let rebooted = AtomicBool::new(false);
        let (status, msg) = handle_firmware_bundle_with(
            chunked_body(bundle, 4096),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("trailing bytes"), "unexpected msg: {msg}");
        assert!(!rebooted.load(Ordering::SeqCst));
        assert!(!dir.minerd_live().exists());
        assert!(!dir.harness_live().exists());
        assert!(!staged_firmware_path(&dir.minerd_live()).exists());
        assert!(!staged_firmware_path(&dir.harness_live()).exists());
    }

    #[tokio::test]
    async fn bundle_missing_nano3s_ipc_rejected() {
        let dir = TestTempDir::new("missing_ipc");
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, None);
        let bundle = make_bundle(Some(&minerd), None);

        let rebooted = AtomicBool::new(false);
        let (status, msg) = handle_firmware_bundle_with(
            chunked_body(bundle, 4096),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .unwrap_err();

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("nano3s_ipc_"), "unexpected msg: {msg}");
        assert!(!rebooted.load(Ordering::SeqCst));
        assert!(!staged_firmware_path(&dir.minerd_live()).exists());
    }

    #[tokio::test]
    async fn bundle_nano3s_ipc_split_across_chunk_boundaries() {
        let dir = TestTempDir::new("split_ipc");
        // Place "nano3s_ipc_" near the middle and split right inside it,
        // plus test 1-byte / 3-byte splits around the symbol.
        let sym_offset = 1000;
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_init", sym_offset)));
        let bundle = make_bundle(Some(&minerd), None);
        // Bundle header is 8 (magic) + 4 (len) = 12 bytes before section 1.
        let abs_sym = 12 + sym_offset;
        let body = split_at_offsets_body(
            &bundle,
            &[
                3,
                10,
                abs_sym - 2,
                abs_sym + 4, // splits "nano" | "3s_ipc_init"
                abs_sym + 7, // splits "3s_" | "ipc_init"
                abs_sym + 9, // splits "ip" | "c_init"
            ],
        );

        let rebooted = AtomicBool::new(false);
        let res = handle_firmware_bundle_with(
            body,
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .expect("split nano3s_ipc_ across chunks should still be detected");

        assert!(res.0.ok);
        assert_eq!(res.0.applied, vec!["mujina-minerd"]);
        assert!(rebooted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn bundle_unlinks_stale_new_before_free_space_check() {
        let dir = TestTempDir::new("stale_new");
        let stale_path = staged_firmware_path(&dir.minerd_live());
        std::fs::write(&stale_path, vec![0u8; 1024]).unwrap();
        assert!(stale_path.exists());

        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 512)));
        let bundle = make_bundle(Some(&minerd), None);

        let rebooted = AtomicBool::new(false);
        let res = handle_firmware_bundle_with(
            chunked_body(bundle, 4096),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| {
                if stale_path.exists() {
                    // Simulate /data being too full until the orphaned .new is unlinked.
                    Some(1024)
                } else {
                    Some(FIRMWARE_MIN_UPLOAD_BYTES as u64 + FIRMWARE_FREE_SPACE_MARGIN_BYTES)
                }
            },
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .expect("stale .new should be unlinked before free_space check");

        assert!(res.0.ok);
        assert!(rebooted.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn single_upload_streams_and_rejects_bad_elf_early() {
        let dir = TestTempDir::new("single_upload");
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 512)));

        let rebooted = AtomicBool::new(false);
        let res = handle_firmware_upload_with(
            "mujina-minerd".to_string(),
            None, // chunked upload without Content-Length
            chunked_body(minerd.clone(), 1024),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || rebooted.store(true, Ordering::SeqCst),
        )
        .await
        .expect("single upload without Content-Length should succeed");

        assert!(res.0.ok);
        assert_eq!(res.0.size, minerd.len());
        assert!(rebooted.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(dir.minerd_live()).unwrap(), minerd);

        // Bad ELF magic should fail and clean up .new.
        let mut bad = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 512)));
        bad[..4].copy_from_slice(b"NOPE");
        let (status, msg) = handle_firmware_upload_with(
            "mujina-minerd".to_string(),
            Some(bad.len() as u64),
            chunked_body(bad, 1024),
            &tokio::sync::Mutex::new(()),
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || {},
        )
        .await
        .unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(msg.contains("not an ELF binary"), "unexpected msg: {msg}");
        assert!(!staged_firmware_path(&dir.minerd_live()).exists());
    }

    #[tokio::test]
    async fn concurrent_uploads_return_409_conflict() {
        let dir = TestTempDir::new("conflict_409");
        let lock = tokio::sync::Mutex::new(());
        let minerd = make_elf(FIRMWARE_MIN_UPLOAD_BYTES, Some((b"nano3s_ipc_send", 512)));
        let bundle = make_bundle(Some(&minerd), None);

        {
            let _held = lock.try_lock().expect("lock should start unlocked");

            let (status, msg) = handle_firmware_bundle_with(
                chunked_body(bundle.clone(), 1024),
                &lock,
                &dir.resolver(),
                &|_| Some(256 * 1024 * 1024),
                || {},
            )
            .await
            .unwrap_err();
            assert_eq!(status, StatusCode::CONFLICT);
            assert!(msg.contains("already in progress"), "unexpected msg: {msg}");

            let (status2, msg2) = handle_firmware_upload_with(
                "mujina-minerd".to_string(),
                Some(minerd.len() as u64),
                chunked_body(minerd.clone(), 1024),
                &lock,
                &dir.resolver(),
                &|_| Some(256 * 1024 * 1024),
                || {},
            )
            .await
            .unwrap_err();
            assert_eq!(status2, StatusCode::CONFLICT);
            assert!(msg2.contains("already in progress"), "unexpected msg: {msg2}");
        }

        // Once the first upload finishes and drops the guard, the next upload succeeds.
        let res = handle_firmware_bundle_with(
            chunked_body(bundle, 1024),
            &lock,
            &dir.resolver(),
            &|_| Some(256 * 1024 * 1024),
            || {},
        )
        .await
        .expect("upload after lock release should succeed");
        assert!(res.0.ok);
    }

    fn tuning_req(
        pll_freq_mhz: Option<[u32; 4]>,
        voltage_mv: Option<u32>,
    ) -> BoardTuningRequest {
        BoardTuningRequest {
            pll_freq_mhz,
            voltage_mv,
            power_target_w: None,
            temp_target_c: None,
        }
    }

    #[test]
    fn board_tuning_accepts_tuner_envelope_bounds() {
        // Base clock up to 520 MHz with +20/+40/+60 MHz domains reaches MAX_DOMAIN_MHZ (580 MHz).
        assert_eq!(
            validate_board_tuning(&tuning_req(Some([520, 540, 560, MAX_DOMAIN_MHZ]), None)),
            Ok(())
        );
        assert_eq!(
            validate_board_tuning(&tuning_req(Some([100, 100, 100, 100]), Some(3300))),
            Ok(())
        );
        assert_eq!(
            validate_board_tuning(&tuning_req(None, Some(crate::board::a3197s::RAIL_MAX_MV))),
            Ok(())
        );
        // Canaan Low row seed.
        assert_eq!(
            validate_board_tuning(&tuning_req(Some([174, 194, 214, 234]), Some(3200))),
            Ok(())
        );
        assert_eq!(
            validate_board_tuning(&tuning_req(None, Some(3605))),
            Ok(())
        );
    }

    #[test]
    fn autotune_hashrate_is_retired() {
        assert_eq!(autotune_hashrate_retired().status(), StatusCode::GONE);
    }

    #[cfg(feature = "nano3s")]
    #[test]
    fn manual_tuning_keeps_the_high_floor() {
        // SPEC-AUDIT 2.4: 390 MHz at 3834 mV used to be accepted.
        let e = check_high_floor(&tuning_req(Some([390, 410, 430, 450]), Some(3834))).unwrap_err();
        assert_eq!(e.status(), StatusCode::BAD_REQUEST);
        let e = check_high_floor(&tuning_req(Some([384, 404, 424, 444]), Some(3938))).unwrap_err();
        assert_eq!(e.status(), StatusCode::BAD_REQUEST);
        assert!(check_high_floor(&tuning_req(Some([390, 410, 430, 450]), Some(3964))).is_ok());
        assert!(check_high_floor(&tuning_req(Some([396, 416, 436, 456]), Some(3990))).is_ok());
        assert!(check_high_floor(&tuning_req(Some([378, 398, 418, 438]), Some(3834))).is_ok());
        assert!(check_high_floor(&tuning_req(Some([302, 322, 342, 362]), Some(3808))).is_ok());
        // Canaan High seed: 3450 mV with a power target; FIT starts at the floor.
        let mut seed = tuning_req(Some([396, 416, 436, 456]), Some(3450));
        seed.power_target_w = Some(130.0);
        assert!(check_high_floor(&seed).is_ok());
    }

    #[test]
    fn board_tuning_rejects_out_of_envelope_and_forbidden_points() {
        // Empty request.
        assert_eq!(
            validate_board_tuning(&tuning_req(None, None)),
            Err(StatusCode::BAD_REQUEST)
        );
        // Domain frequency above MAX_DOMAIN_MHZ (580 MHz) or below 100 MHz, or non-monotonic.
        assert_eq!(
            validate_board_tuning(&tuning_req(Some([520, 540, 560, MAX_DOMAIN_MHZ + 1]), None)),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            validate_board_tuning(&tuning_req(Some([99, 100, 100, 100]), None)),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            validate_board_tuning(&tuning_req(Some([500, 490, 510, 520]), None)),
            Err(StatusCode::BAD_REQUEST)
        );
        // Voltage outside the hard rail range [3200, 4200]. 3991..=4200
        // passes here; the power-input gate decides (403 without override).
        assert_eq!(
            validate_board_tuning(&tuning_req(None, Some(3199))),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(validate_board_tuning(&tuning_req(None, Some(4198))), Ok(()));
        assert_eq!(
            validate_board_tuning(&tuning_req(None, Some(psu::OVERRIDE_RAIL_LIMIT_MV + 1))),
            Err(StatusCode::BAD_REQUEST)
        );
        // Forbidden voltage grid point (3600 mV).
        for &forbidden in NANO3S_ENVELOPE.forbidden_voltages_mv {
            assert_eq!(
                validate_board_tuning(&tuning_req(None, Some(forbidden as u32))),
                Err(StatusCode::BAD_REQUEST)
            );
        }
    }

    #[test]
    fn psu_request_parses_new_and_legacy_bodies() {
        let r = PsuOverrideRequest {
            psu_type: Some("direct_dc".into()),
            declared_w: Some(150.0),
            ..Default::default()
        };
        let c = psu_change_from_request(&r).unwrap();
        assert_eq!(c.psu_type, Some(psu::PsuType::DirectDc));
        assert_eq!(c.declared_w, Some(150.0));
        let bad = PsuOverrideRequest { psu_type: Some("atx".into()), ..Default::default() };
        assert_eq!(psu_change_from_request(&bad).err(), Some(StatusCode::BAD_REQUEST));
        // Pre-.12 {"override_max_w": 120} is an Aftermarket USB-C 120 W.
        let legacy = PsuOverrideRequest { override_max_w: Some(120.0), ..Default::default() };
        let c = psu_change_from_request(&legacy).unwrap();
        assert_eq!((c.psu_type, c.declared_w), (Some(psu::PsuType::AftermarketUsbC), Some(120.0)));
        // Legacy override_max_w declares an Aftermarket USB-C rating, up to 240 W.
        let legacy = PsuOverrideRequest { override_max_w: Some(200.0), ..Default::default() };
        let c = psu_change_from_request(&legacy).unwrap();
        assert_eq!((c.psu_type, c.declared_w), (Some(psu::PsuType::AftermarketUsbC), Some(200.0)));
        let legacy = PsuOverrideRequest { override_max_w: Some(241.0), ..Default::default() };
        assert_eq!(psu_change_from_request(&legacy).err(), Some(StatusCode::BAD_REQUEST));
        // {} clears to the factory adapter.
        let c = psu_change_from_request(&PsuOverrideRequest::default()).unwrap();
        assert_eq!(c.psu_type, Some(psu::PsuType::FactoryUsbC));
    }

    #[test]
    fn psu_ack_required_is_403_with_error_code() {
        let r = ack_required();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn pools_api_rejects_a_bad_set_and_hides_the_password() {
        use http_body_util::BodyExt;
        static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!(
            "mujina-pools-api-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The config path is process-global. The mutex above keeps this
        // test from overlapping itself; nothing else reads MUJINA_USERCONFIG.
        unsafe { std::env::set_var("MUJINA_USERCONFIG", &dir) };

        let (miner_tx, miner_rx) = tokio::sync::watch::channel(MinerTelemetry::default());
        let _miner_tx = miner_tx;
        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::channel(4);
        let (reload_tx, mut reload_rx) = tokio::sync::mpsc::channel(4);
        let app = super::super::server::build_router(
            miner_rx,
            std::sync::Arc::new(std::sync::Mutex::new(super::super::registry::BoardRegistry::new())),
            cmd_tx,
            None,
            reload_tx,
        );

        let bad = serde_json::json!({
            "pools": [
                {"url": "http://nope", "user": "a.worker", "password": "secret", "weight": 100}
            ]
        });
        let resp = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/v0/pools")
                .header("content-type", "application/json")
                .body(Body::from(bad.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let five: Vec<_> = (0..5)
            .map(|i| {
                serde_json::json!({
                    "url": format!("stratum+tcp://p{i}.example:3333"),
                    "user": "a.worker",
                    "weight": 20
                })
            })
            .collect();
        let resp = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/v0/pools")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({"pools": five}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Stratum V2: a mistyped authority key fails its Base58Check checksum
        // and a URL with no key is rejected, both before anything is saved.
        const SV2_KEY: &str = "9bDuixKmZqAJnrmP746n8zU1wyAQRrus7th9dxnkPg6RzQvCnan";
        const SV2_BAD_KEY: &str = "9bDuixKmZqAJnrmP746n8zU1wyAQRrus7th9dxnkPg6RzQvCnam";
        for (url, needle) in [
            (format!("stratum2+tcp://sv2.example:3336/{SV2_BAD_KEY}"), "Base58Check"),
            ("stratum2+tcp://sv2.example:3336".to_string(), "authority key"),
            (format!("stratum2+tcp://sv2.example/{SV2_KEY}"), "host:port"),
        ] {
            let bad = serde_json::json!({"pools": [{"url": url, "user": "a.worker", "weight": 100}]});
            let resp = tower::ServiceExt::oneshot(
                app.clone(),
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/api/v0/pools")
                    .header("content-type", "application/json")
                    .body(Body::from(bad.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{url}");
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains(needle), "{url}: {text}");
        }
        // Stratum TLS is not implemented: refuse it with a reason instead
        // of saving it and dialing plaintext TCP.
        let tls = serde_json::json!({
            "pools": [
                {"url": "stratum+ssl://a.example:3333", "user": "a.worker", "password": "secret", "weight": 100}
            ]
        });
        let resp = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/v0/pools")
                .header("content-type", "application/json")
                .body(Body::from(tls.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("not supported"));
        let resp = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .method("PATCH")
                .uri("/api/v0/pool")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"url": "stratum+ssl://a.example:3333"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(
            reload_rx.try_recv().is_err(),
            "a refused set must not reach the director"
        );

        let ok = serde_json::json!({
            "pools": [
                {"url": "stratum+tcp://a.example:3333", "user": "a.worker", "password": "secret", "weight": 60},
                {"url": "stratum+tcp://b.example:3334", "user": "b.worker", "password": "other", "weight": 40}
            ]
        });
        let resp = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/v0/pools")
                .header("content-type", "application/json")
                .body(Body::from(ok.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["pools"][0].get("password").is_none());
        assert_eq!(json["pools"][0]["password_set"], true);
        assert_eq!(json["pools"][0]["weight"], 60);
        assert_eq!(json["pools"][1]["weight"], 40);
        let applied = reload_rx.recv().await.expect("director notified");
        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0].pass, "secret");

        let legacy = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .uri("/api/v0/pool")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(legacy.status(), StatusCode::OK);
        let body = legacy.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["url"], "stratum+tcp://a.example:3333");
        assert!(json.get("password").is_none());
        assert_eq!(json["password_set"], true);

        // A valid Stratum V2 pool next to a V1 pool: saved, applied, and
        // reported per pool as sv2/encrypted vs sv1/plain.
        let sv2_url = format!("stratum2+tcp://sv2.example:3336/{SV2_KEY}");
        let mixed = serde_json::json!({
            "pools": [
                {"url": sv2_url, "user": "a.worker", "weight": 50},
                {"url": "stratum+tcp://b.example:3333", "user": "b.worker", "weight": 50}
            ]
        });
        let resp = tower::ServiceExt::oneshot(
            app.clone(),
            axum::http::Request::builder()
                .method("PUT")
                .uri("/api/v0/pools")
                .header("content-type", "application/json")
                .body(Body::from(mixed.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["pools"][0]["url"], sv2_url.as_str());
        assert_eq!(json["pools"][0]["protocol"], "sv2");
        assert_eq!(json["pools"][0]["encrypted"], true);
        assert_eq!(json["pools"][1]["protocol"], "sv1");
        assert_eq!(json["pools"][1]["encrypted"], false);
        let applied = reload_rx.recv().await.expect("director notified");
        assert_eq!(applied[0].url, sv2_url);
        assert_eq!(crate::pool_config::load_pools()[0].url, sv2_url);

        unsafe { std::env::remove_var("MUJINA_USERCONFIG") };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
