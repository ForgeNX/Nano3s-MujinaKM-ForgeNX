//! Nano 3S power input profiles and the PSU override (ixcanaan.12).
//!
//! The user picks what feeds the board:
//!
//! - **Factory USB-C (140 W)**: Canaan's 28 V / 5 A EPR adapter. 130 W
//!   continuous cap, 137 W trip. Smaller PD contracts (read from the INA226
//!   bus voltage) keep the existing 80 % rule.
//! - **Aftermarket USB-C**: the user declares the supply's continuous watts
//!   (40-240). Cap `floor(0.93 W)`, trip
//!   `floor(0.98 W)` (the 130/140 and 137/140 factory ratios).
//! - **Direct DC**: a non-USB-C supply wired to the input, declared watts
//!   40-240. Same 0.93 / 0.98 rule. No PD contract exists, so the readout is
//!   the measured INA226 V / A / W.
//!
//! The **PSU override** is an expert switch behind a typed `I ACCEPT`
//! acknowledgment stored in `psu.conf`. It unlocks a manual rail up to
//! [`OVERRIDE_RAIL_MAX_MV`], a base clock up to [`OVERRIDE_BASE_MAX_MHZ`] and
//! a user watt cap. What never unlocks: the 97 C thermal backstop, the
//! [`HARD_POWER_W`] ceiling (INA226 6 A full scale is ~165 W at 27.5 V), the
//! forbidden 3600 mV point, single 26 mV rail steps, and on USB-C types the
//! 137 W trip (PD maxes out at 28 V / 140 W; Canaan KB-01271 documents
//! connector melting under continuous high load). A power trip, the thermal
//! backstop or a chip fault while the override is on reverts to the safe
//! profile and clears the acknowledgment.
//!
//! Everything here is pure (no IPC); the nano3s worker and the API share it.

use std::path::Path;
use std::sync::Mutex;

/// Text the user must type to acknowledge the override.
pub const ACK_TEXT: &str = "I ACCEPT";
/// Bump when the override terms change so old acknowledgments stop counting.
pub const ACK_VERSION: u32 = 1;

/// Top of Canaan's rail window on the 26 mV grid (VOL_MAX 4000 -> 3990).
pub const SAFE_RAIL_MAX_MV: u32 = 3990;
/// End of Canaan's aging span: High 396 + 6 x 6 MHz.
pub const SAFE_BASE_MAX_MHZ: u32 = 432;
/// Manual rail ceiling with the override on (26 mV grid point <= 4200).
pub const OVERRIDE_RAIL_MAX_MV: u32 = 4198;
/// Typed limit shown to users; values are snapped onto the grid below it.
pub const OVERRIDE_RAIL_LIMIT_MV: u32 = 4200;
/// Base clock ceiling with the override on (PLL3 = base + 60 = 580 MHz).
pub const OVERRIDE_BASE_MAX_MHZ: u32 = 520;
/// Per-chip ceiling with the override on: last 6 MHz step at or below 520.
pub const OVERRIDE_CHIP_MAX_MHZ: u32 = 516;
/// Board power ceiling no profile or override can exceed.
pub const HARD_POWER_W: f64 = 160.0;
/// USB-C PD trip. Stays even with the override on.
pub const USB_C_TRIP_W: f64 = 137.0;
/// Factory continuous cap on the 140 W EPR adapter.
pub const FACTORY_CAP_W: f64 = 130.0;
/// Factory adapter rating.
pub const FACTORY_W: f64 = 140.0;
/// Hard thermal backstop (hottest chip), all modes.
pub const BACKSTOP_TEMP_C: f64 = 97.0;
/// Declared-watt ranges.
pub const DECLARED_MIN_W: f64 = 40.0;
/// Highest rating a user can declare, both Aftermarket USB-C and Direct DC
/// (USB PD 3.1 EPR tops out at 240 W). Declaring more than the board can
/// use is allowed; the effective cap and trip are clamped (see
/// [`PsuProfile::limits`]) and the UI says what limits them.
pub const DECLARED_MAX_W: f64 = 240.0;
pub const USB_C_DECLARED_MAX_W: f64 = DECLARED_MAX_W;
pub const DIRECT_DC_DECLARED_MAX_W: f64 = DECLARED_MAX_W;
/// Margin under a PD contract classified from the bus voltage (140 W -> 137 W).
pub const PD_CONTRACT_MARGIN_W: f64 = 3.0;
/// Override watt cap range.
pub const OVERRIDE_CAP_MIN_W: f64 = 20.0;
/// Continuous / trip fractions of a declared rating (130/140, 137/140).
pub const CAP_FRACTION: f64 = 0.93;
pub const TRIP_FRACTION: f64 = 0.98;
/// Override trip headroom above the user cap on Direct DC (130 -> 137).
pub const OVERRIDE_TRIP_HEADROOM_W: f64 = 7.0;
/// Seconds of wall time a chip fault must persist before the override
/// reverts. .12 counted worker loops (~200 ms) instead of status ticks, so
/// three loops (~0.6 s) were enough.
pub const CHIP_FAULT_HOLD_S: f64 = 45.0;
/// Fault readings needed inside the hold (rtos_core sends one status
/// every ~15 s).
pub const CHIP_FAULT_MIN_READINGS: u32 = 3;
/// Longest gap between two fault readings that still counts as the same
/// fault: one missing status (~30 s gap) is bridged, two are not.
pub const CHIP_FAULT_MAX_GAP_S: f64 = 35.0;

pub const PSU_CONF_PATH: &str = "/data/userconfig/psu.conf";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PsuType {
    FactoryUsbC,
    AftermarketUsbC,
    DirectDc,
}

impl PsuType {
    pub fn as_str(self) -> &'static str {
        match self {
            PsuType::FactoryUsbC => "factory_usb_c",
            PsuType::AftermarketUsbC => "aftermarket_usb_c",
            PsuType::DirectDc => "direct_dc",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "factory_usb_c" | "factory" => Some(PsuType::FactoryUsbC),
            "aftermarket_usb_c" | "aftermarket" => Some(PsuType::AftermarketUsbC),
            "direct_dc" | "dc" => Some(PsuType::DirectDc),
            _ => None,
        }
    }

    pub fn is_usb_c(self) -> bool {
        !matches!(self, PsuType::DirectDc)
    }

    /// Declared-watt range for this type (`None` = fixed rating).
    pub fn declared_range(self) -> Option<(f64, f64)> {
        match self {
            PsuType::FactoryUsbC => None,
            PsuType::AftermarketUsbC => Some((DECLARED_MIN_W, USB_C_DECLARED_MAX_W)),
            PsuType::DirectDc => Some((DECLARED_MIN_W, DIRECT_DC_DECLARED_MAX_W)),
        }
    }

    /// Highest override watt cap for this type.
    pub fn override_cap_max_w(self) -> f64 {
        if self.is_usb_c() { USB_C_TRIP_W } else { HARD_POWER_W }
    }
}

/// Stored acknowledgment of the override terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PsuAck {
    pub version: u32,
    pub at_unix: u64,
}

/// Why the override was turned off automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RevertReason {
    PowerTrip,
    Thermal,
    ChipFault,
}

impl RevertReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RevertReason::PowerTrip => "power_trip",
            RevertReason::Thermal => "thermal",
            RevertReason::ChipFault => "chip_fault",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "power_trip" => Some(RevertReason::PowerTrip),
            "thermal" => Some(RevertReason::Thermal),
            "chip_fault" => Some(RevertReason::ChipFault),
            _ => None,
        }
    }
}

/// Persisted power-input settings (`psu.conf`).
#[derive(Clone, Debug, PartialEq)]
pub struct PsuProfile {
    pub psu_type: PsuType,
    /// User-declared continuous watts (Aftermarket / Direct DC).
    pub declared_w: Option<f64>,
    pub override_on: bool,
    /// User watt cap while the override is on.
    pub override_cap_w: Option<f64>,
    pub ack: Option<PsuAck>,
    pub last_revert: Option<(RevertReason, u64)>,
}

impl Default for PsuProfile {
    fn default() -> Self {
        Self {
            psu_type: PsuType::FactoryUsbC,
            declared_w: None,
            override_on: false,
            override_cap_w: None,
            ack: None,
            last_revert: None,
        }
    }
}

/// Limits the firmware enforces for the current profile.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, utoipa::ToSchema)]
pub struct PsuLimits {
    /// Continuous power cap (tuner / FIT ceiling), W.
    pub cap_w: f64,
    /// Safety trip, W.
    pub trip_w: f64,
    /// Highest manual rail the API accepts now, mV.
    pub rail_max_mv: u32,
    /// Highest manual base clock (PLL0) the API accepts now, MHz.
    pub base_max_mhz: u32,
    pub rail_safe_max_mv: u32,
    pub base_safe_max_mhz: u32,
    pub hard_power_w: f64,
    pub hard_rail_mv: u32,
    pub hard_base_mhz: u32,
    pub backstop_temp_c: f64,
}

fn floor_w(w: f64) -> f64 {
    w.floor()
}

/// Highest power a USB-C input may be held to: the 137 W USB-C trip, lowered
/// further when the PD contract classified from the bus voltage is smaller
/// (contract - 3 W, the factory rule). An unreadable contract counts as the
/// 140 W factory contract.
pub fn usb_c_power_limit_w(pd_contract_w: f64) -> f64 {
    let pd = if pd_contract_w.is_finite() && pd_contract_w > 0.0 { pd_contract_w } else { FACTORY_W };
    USB_C_TRIP_W.min(pd - PD_CONTRACT_MARGIN_W)
}

impl PsuProfile {
    /// Whether the stored acknowledgment is current.
    pub fn acked(&self) -> bool {
        self.ack.is_some_and(|a| a.version == ACK_VERSION)
    }

    /// Override switched on and acknowledged.
    pub fn override_active(&self) -> bool {
        self.override_on && self.acked()
    }

    /// Declared watts after applying the type's range (factory = 140).
    pub fn effective_declared_w(&self) -> f64 {
        match self.psu_type.declared_range() {
            None => FACTORY_W,
            Some((lo, hi)) => self.declared_w.unwrap_or(hi.min(FACTORY_W)).clamp(lo, hi),
        }
    }

    /// Power cap and trip without the override. `pd_contract_w` is the
    /// INA226 bus-voltage classification (factory type only).
    fn base_power(&self, pd_contract_w: f64) -> (f64, f64) {
        match self.psu_type {
            PsuType::FactoryUsbC => {
                // Existing rule: 130/137 on the 140 W EPR contract, 80 % of
                // a smaller contract with 3 W margin on the trip.
                let pd = if pd_contract_w.is_finite() { pd_contract_w } else { FACTORY_W };
                let trip = USB_C_TRIP_W.min(pd - 3.0);
                let cap = if pd >= FACTORY_W { FACTORY_CAP_W } else { pd * 0.8 };
                (cap.min(FACTORY_CAP_W).min(trip), trip)
            }
            PsuType::AftermarketUsbC | PsuType::DirectDc => {
                let w = self.effective_declared_w();
                let mut trip = floor_w(w * TRIP_FRACTION);
                let mut cap = floor_w(w * CAP_FRACTION);
                if self.psu_type.is_usb_c() {
                    let usb = usb_c_power_limit_w(pd_contract_w);
                    trip = trip.min(usb);
                    cap = cap.min(usb);
                }
                (cap.min(trip), trip)
            }
        }
    }

    /// Limits in force for this profile.
    pub fn limits(&self, pd_contract_w: f64) -> PsuLimits {
        let (mut cap, mut trip) = self.base_power(pd_contract_w);
        let (mut rail_max, mut base_max) = (SAFE_RAIL_MAX_MV, SAFE_BASE_MAX_MHZ);
        if self.override_active() {
            rail_max = OVERRIDE_RAIL_MAX_MV;
            base_max = OVERRIDE_BASE_MAX_MHZ;
            let cap_max = self.psu_type.override_cap_max_w();
            let user_cap = self.override_cap_w.unwrap_or(cap).clamp(OVERRIDE_CAP_MIN_W, cap_max);
            cap = user_cap;
            trip = if self.psu_type.is_usb_c() {
                USB_C_TRIP_W
            } else {
                (user_cap + OVERRIDE_TRIP_HEADROOM_W).min(HARD_POWER_W)
            };
        }
        trip = trip.min(HARD_POWER_W);
        cap = cap.min(trip).max(0.0);
        PsuLimits {
            cap_w: cap,
            trip_w: trip,
            rail_max_mv: rail_max,
            base_max_mhz: base_max,
            rail_safe_max_mv: SAFE_RAIL_MAX_MV,
            base_safe_max_mhz: SAFE_BASE_MAX_MHZ,
            hard_power_w: HARD_POWER_W,
            hard_rail_mv: OVERRIDE_RAIL_MAX_MV,
            hard_base_mhz: OVERRIDE_BASE_MAX_MHZ,
            backstop_temp_c: BACKSTOP_TEMP_C,
        }
    }

    /// Plain-language note for the UI when the declared rating is above what
    /// the board will actually use. `None` when the declared rating is fully
    /// usable (or the type is the factory adapter).
    pub fn limit_note(&self, pd_contract_w: f64) -> Option<String> {
        if self.psu_type.declared_range().is_none() {
            return None;
        }
        let declared = self.effective_declared_w();
        let want_cap = floor_w(declared * CAP_FRACTION);
        let want_trip = floor_w(declared * TRIP_FRACTION);
        let l = self.limits(pd_contract_w);
        if l.cap_w >= want_cap && l.trip_w >= want_trip {
            return None;
        }
        let mut why: Vec<String> = Vec::new();
        if self.psu_type.is_usb_c() {
            let usb = usb_c_power_limit_w(pd_contract_w);
            if want_trip > usb || want_cap > usb {
                let pd = if pd_contract_w.is_finite() && pd_contract_w > 0.0 { pd_contract_w } else { FACTORY_W };
                why.push(format!(
                    "USB-C is limited to {usb:.0} W by the {pd:.0} W PD contract read from the bus voltage"
                ));
            }
        }
        if want_trip > HARD_POWER_W || want_cap > HARD_POWER_W {
            why.push(format!(
                "the {HARD_POWER_W:.0} W hard ceiling (the INA226 power monitor reads about 165 W full scale at 27.5 V)"
            ));
        }
        if self.override_active() {
            why.push("the PSU override sets its own cap".to_string());
        }
        Some(format!(
            "Declared {declared:.0} W would allow a {want_cap:.0} W cap and {want_trip:.0} W trip. Effective cap {:.0} W, trip {:.0} W: {}. The {:.0} C thermal backstop still applies.",
            l.cap_w,
            l.trip_w,
            if why.is_empty() { "limited by the board".to_string() } else { why.join("; ") },
            BACKSTOP_TEMP_C
        ))
    }

    /// Turns the override off after a fault and drops the acknowledgment so
    /// the user has to accept the terms again.
    pub fn revert(&mut self, reason: RevertReason, now_unix: u64) {
        self.override_on = false;
        self.ack = None;
        self.last_revert = Some((reason, now_unix));
    }

    pub fn to_conf(&self) -> String {
        let mut out = format!("psu_type={}\n", self.psu_type.as_str());
        if let Some(w) = self.declared_w {
            out.push_str(&format!("declared_w={w}\n"));
        }
        out.push_str(&format!("override={}\n", if self.override_on { "on" } else { "off" }));
        if let Some(w) = self.override_cap_w {
            out.push_str(&format!("override_cap_w={w}\n"));
        }
        if let Some(a) = self.ack {
            out.push_str(&format!("ack={ACK_TEXT}|v{}|{}\n", a.version, a.at_unix));
        }
        if let Some((r, t)) = self.last_revert {
            out.push_str(&format!("last_revert={}|{t}\n", r.as_str()));
        }
        out
    }

    /// Parses `psu.conf`. A pre-.12 file holding only `override_max_w=`
    /// becomes an Aftermarket USB-C profile declaring that rating.
    pub fn from_conf(text: &str) -> Self {
        let mut p = PsuProfile::default();
        let mut saw_type = false;
        let mut legacy_w: Option<f64> = None;
        let num = |v: &str| v.trim().parse::<f64>().ok().filter(|w| w.is_finite() && *w > 0.0);
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "psu_type" => {
                    if let Some(t) = PsuType::parse(v) {
                        p.psu_type = t;
                        saw_type = true;
                    }
                }
                "declared_w" => p.declared_w = num(v),
                "override" => p.override_on = v == "on",
                "override_cap_w" => p.override_cap_w = num(v),
                "override_max_w" => legacy_w = num(v),
                "ack" => {
                    let parts: Vec<&str> = v.split('|').collect();
                    if parts.len() == 3 && parts[0] == ACK_TEXT {
                        let version = parts[1].trim_start_matches('v').parse().ok();
                        let at = parts[2].parse().ok();
                        if let (Some(version), Some(at_unix)) = (version, at) {
                            p.ack = Some(PsuAck { version, at_unix });
                        }
                    }
                }
                "last_revert" => {
                    if let Some((r, t)) = v.split_once('|')
                        && let (Some(r), Ok(t)) = (RevertReason::parse(r), t.parse())
                    {
                        p.last_revert = Some((r, t));
                    }
                }
                _ => {}
            }
        }
        if !saw_type && let Some(w) = legacy_w {
            p.psu_type = PsuType::AftermarketUsbC;
            p.declared_w = Some(w.clamp(DECLARED_MIN_W, USB_C_DECLARED_MAX_W));
        }
        p
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).map(|t| Self::from_conf(&t)).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("conf.tmp");
        std::fs::write(&tmp, self.to_conf())?;
        std::fs::rename(&tmp, path)
    }
}

/// Process-wide profile, shared by the API and the board worker.
static PROFILE: Mutex<Option<PsuProfile>> = Mutex::new(None);

/// Current profile (loaded from `psu.conf` on first use).
pub fn current() -> PsuProfile {
    let mut g = PROFILE.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(|| PsuProfile::load(Path::new(PSU_CONF_PATH))).clone()
}

/// Applies `f`, persists, and returns the new profile.
pub fn update(f: impl FnOnce(&mut PsuProfile)) -> std::io::Result<PsuProfile> {
    let mut g = PROFILE.lock().unwrap_or_else(|e| e.into_inner());
    let p = g.get_or_insert_with(|| PsuProfile::load(Path::new(PSU_CONF_PATH)));
    f(p);
    let out = p.clone();
    drop(g);
    if cfg!(test) {
        return Ok(out);
    }
    out.save(Path::new(PSU_CONF_PATH)).map(|_| out)
}

/// Zone of a manual value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Zone {
    Safe,
    /// Above the factory envelope: only with the override (at your own risk).
    Caution,
    /// Above every limit; never accepted.
    Blocked,
}

pub fn rail_zone(mv: u32) -> Zone {
    if mv <= SAFE_RAIL_MAX_MV {
        Zone::Safe
    } else if mv <= OVERRIDE_RAIL_LIMIT_MV {
        Zone::Caution
    } else {
        Zone::Blocked
    }
}

pub fn base_zone(mhz: u32) -> Zone {
    if mhz <= SAFE_BASE_MAX_MHZ {
        Zone::Safe
    } else if mhz <= OVERRIDE_BASE_MAX_MHZ {
        Zone::Caution
    } else {
        Zone::Blocked
    }
}

/// Outcome of checking a manual setpoint against the profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Ok,
    /// Needs the acknowledged override (HTTP 403 `ack_required`).
    AckRequired,
    /// Outside every limit (HTTP 400).
    OutOfRange,
}

/// Checks a manual rail / base clock / power target against the profile.
pub fn gate_setpoint(p: &PsuProfile, pd_contract_w: f64, rail_mv: Option<u32>, base_mhz: Option<u32>, power_w: Option<f64>) -> Gate {
    let lim = p.limits(pd_contract_w);
    let over = p.override_active();
    let mut gate = Gate::Ok;
    let mut need = |z: Zone| match z {
        Zone::Safe => {}
        Zone::Caution if over => {}
        Zone::Caution => {
            if gate == Gate::Ok {
                gate = Gate::AckRequired;
            }
        }
        Zone::Blocked => gate = Gate::OutOfRange,
    };
    if let Some(mv) = rail_mv {
        need(rail_zone(mv));
    }
    if let Some(f) = base_mhz {
        need(base_zone(f));
    }
    if let Some(w) = power_w {
        if !(w.is_finite()) || w > HARD_POWER_W {
            gate = Gate::OutOfRange;
        } else if w > lim.trip_w {
            // A higher watt goal than this profile's trip: only the override
            // (with its own cap) can raise it, and never on USB-C past 137 W.
            let reachable = w <= p.psu_type.override_cap_max_w();
            if over || !reachable {
                gate = Gate::OutOfRange;
            } else if gate == Gate::Ok {
                gate = Gate::AckRequired;
            }
        }
    }
    gate
}

/// Gates absolute per-chip target clocks. Without the override, anything
/// above [`SAFE_BASE_MAX_MHZ`] is `AckRequired`. With it on, the ceiling
/// is [`OVERRIDE_CHIP_MAX_MHZ`] (516 MHz); above that is `OutOfRange`.
pub fn gate_chip_targets(p: &PsuProfile, targets_mhz: &[u32]) -> Gate {
    let over = p.override_active();
    let mut gate = Gate::Ok;
    for &mhz in targets_mhz {
        if mhz > OVERRIDE_CHIP_MAX_MHZ {
            return Gate::OutOfRange;
        }
        if mhz > SAFE_BASE_MAX_MHZ && !over {
            gate = Gate::AckRequired;
        }
    }
    gate
}

/// Clamps a rail request to what the profile allows (hard ceiling included).
pub fn clamp_rail_mv(p: &PsuProfile, mv: i32) -> i32 {
    let max = if p.override_active() { OVERRIDE_RAIL_MAX_MV } else { SAFE_RAIL_MAX_MV } as i32;
    mv.min(max)
}

/// Tracks chips that stopped hashing while the rest of the chain runs.
///
/// Time-based: a fault counts only after it has lasted
/// [`CHIP_FAULT_HOLD_S`] of wall time over at least
/// [`CHIP_FAULT_MIN_READINGS`] fresh status readings. One bad reading trips
/// nothing; one missing reading (stale status, a re-init, the SmartSpeed
/// window) neither trips nor resets it; a healthy reading resets it.
#[derive(Clone, Debug, Default)]
pub struct ChipFaultWatch {
    fault_since_s: Option<f64>,
    last_fault_s: f64,
    readings: u32,
}

/// What one status reading says about the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipReading {
    /// Nothing to judge (no chip reports a real rate yet).
    Unknown,
    Healthy,
    Fault,
}

/// Classifies one fresh status. `chips` is `(ghsspd, spd_dh)` per
/// enumerated chip, `expected` the chain length, and `ignore` the chips
/// the dead-chip recovery is re-initialising: their own missing
/// telemetry is that path's job, not a reason to revert the override.
pub fn classify_chips(chips: &[(f32, f32)], expected: usize, ignore: &[u8]) -> ChipReading {
    let watched = |i: usize| !ignore.contains(&(i as u8));
    // During the first SmartSpeed window every chip reports 0 GH/s and
    // 100 % fail by formula; with no real rate anywhere there is nothing
    // to judge.
    if !chips.iter().enumerate().any(|(i, &(g, _))| watched(i) && g > 0.0) {
        return ChipReading::Unknown;
    }
    let missing = !chips.is_empty() && (chips.len()..expected).any(watched);
    let dead = chips
        .iter()
        .enumerate()
        .any(|(i, &(g, f))| watched(i) && (g <= 0.0 || f >= 50.0));
    if missing || dead { ChipReading::Fault } else { ChipReading::Healthy }
}

impl ChipFaultWatch {
    /// One fresh status reading at `now_s` (monotonic seconds). Call it
    /// only when a new status has arrived, never per worker loop.
    pub fn tick(&mut self, now_s: f64, reading: ChipReading) -> bool {
        match reading {
            // Nothing to judge: keep the fault clock, trip nothing.
            ChipReading::Unknown => false,
            ChipReading::Healthy => {
                self.reset();
                false
            }
            ChipReading::Fault => {
                let continues = self
                    .fault_since_s
                    .is_some_and(|_| now_s - self.last_fault_s <= CHIP_FAULT_MAX_GAP_S);
                if !continues {
                    self.fault_since_s = Some(now_s);
                    self.readings = 0;
                }
                self.readings = self.readings.saturating_add(1);
                self.last_fault_s = now_s;
                self.tripped(now_s)
            }
        }
    }

    /// True once the fault has lasted long enough.
    pub fn tripped(&self, now_s: f64) -> bool {
        self.fault_since_s.is_some_and(|t| {
            now_s - t >= CHIP_FAULT_HOLD_S
                && self.readings >= CHIP_FAULT_MIN_READINGS
                && now_s - self.last_fault_s <= CHIP_FAULT_MAX_GAP_S
        })
    }

    /// Seconds the current fault has lasted, if any.
    pub fn fault_age_s(&self, now_s: f64) -> Option<f64> {
        self.fault_since_s.map(|t| now_s - t)
    }

    pub fn reset(&mut self) {
        self.fault_since_s = None;
        self.readings = 0;
    }
}

/// Picks the revert reason, if any, while the override is on.
pub fn revert_reason(override_active: bool, power_w: f64, trip_w: f64, temp_max_c: f64, chip_fault: bool) -> Option<RevertReason> {
    if !override_active {
        return None;
    }
    if temp_max_c >= BACKSTOP_TEMP_C {
        Some(RevertReason::Thermal)
    } else if power_w > trip_w {
        Some(RevertReason::PowerTrip)
    } else if chip_fault {
        Some(RevertReason::ChipFault)
    } else {
        None
    }
}

/// Safe clock domains after a revert: base capped at [`SAFE_BASE_MAX_MHZ`],
/// keeping the board's +20/+40/+60 spacing.
pub fn safe_domains(cur: [u32; 4]) -> [u32; 4] {
    if cur[0] <= SAFE_BASE_MAX_MHZ && cur[3] <= SAFE_BASE_MAX_MHZ + 60 {
        return cur;
    }
    let b = cur[0].min(SAFE_BASE_MAX_MHZ);
    [b, b + 20, b + 40, b + 60]
}

/// A `PATCH /psu` request, already parsed.
#[derive(Clone, Debug, Default)]
pub struct PsuChange {
    pub psu_type: Option<PsuType>,
    pub declared_w: Option<f64>,
    pub override_on: Option<bool>,
    pub override_cap_w: Option<f64>,
    pub ack_text: Option<String>,
    pub ack_revoke: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeError {
    AckRequired,
    BadRequest,
}

/// Applies a change to a copy of the profile; the caller persists it.
pub fn apply_change(cur: &PsuProfile, c: &PsuChange, now_unix: u64) -> Result<PsuProfile, ChangeError> {
    let mut p = cur.clone();
    if let Some(t) = c.psu_type {
        if t != p.psu_type {
            p.declared_w = None;
        }
        p.psu_type = t;
    }
    if let Some(w) = c.declared_w {
        let Some((lo, hi)) = p.psu_type.declared_range() else {
            return Err(ChangeError::BadRequest);
        };
        if !w.is_finite() || w < lo || w > hi {
            return Err(ChangeError::BadRequest);
        }
        p.declared_w = Some(w);
    }
    if let Some(w) = c.override_cap_w {
        if !w.is_finite() || w < OVERRIDE_CAP_MIN_W || w > p.psu_type.override_cap_max_w() {
            return Err(ChangeError::BadRequest);
        }
        p.override_cap_w = Some(w);
    } else if let Some(w) = p.override_cap_w {
        // A type change can lower the allowed cap (Direct DC -> USB-C).
        p.override_cap_w = Some(w.min(p.psu_type.override_cap_max_w()));
    }
    if let Some(text) = &c.ack_text {
        if text.trim() != ACK_TEXT {
            return Err(ChangeError::AckRequired);
        }
        p.ack = Some(PsuAck { version: ACK_VERSION, at_unix: now_unix });
    }
    if c.ack_revoke {
        p.ack = None;
        p.override_on = false;
    }
    if let Some(on) = c.override_on {
        if on && !p.acked() {
            return Err(ChangeError::AckRequired);
        }
        p.override_on = on;
        if on {
            p.last_revert = None;
        }
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prof(t: PsuType, w: Option<f64>) -> PsuProfile {
        PsuProfile { psu_type: t, declared_w: w, ..Default::default() }
    }

    fn acked(mut p: PsuProfile) -> PsuProfile {
        p.override_on = true;
        p.ack = Some(PsuAck { version: ACK_VERSION, at_unix: 1 });
        p
    }

    #[test]
    fn factory_keeps_130_137_and_the_80_percent_rule() {
        let p = PsuProfile::default();
        let l = p.limits(140.0);
        assert_eq!((l.cap_w, l.trip_w, l.rail_max_mv, l.base_max_mhz), (130.0, 137.0, 3990, 432));
        let l = p.limits(100.0);
        assert_eq!((l.cap_w, l.trip_w), (80.0, 97.0));
        let l = p.limits(f64::INFINITY);
        assert_eq!((l.cap_w, l.trip_w), (130.0, 137.0));
    }

    #[test]
    fn declared_watts_use_093_and_098() {
        let l = prof(PsuType::AftermarketUsbC, Some(140.0)).limits(140.0);
        assert_eq!((l.cap_w, l.trip_w), (130.0, 137.0));
        let l = prof(PsuType::AftermarketUsbC, Some(100.0)).limits(140.0);
        assert_eq!((l.cap_w, l.trip_w), (93.0, 98.0));
        // Declared up to 240 is accepted; USB-C is held to the PD contract
        // (137 W on the 140 W / 28 V contract), Direct DC to the 160 W ceiling.
        let l = prof(PsuType::AftermarketUsbC, Some(200.0)).limits(140.0);
        assert_eq!((l.cap_w, l.trip_w), (137.0, 137.0));
        let l = prof(PsuType::DirectDc, Some(160.0)).limits(f64::NAN);
        assert_eq!((l.cap_w, l.trip_w), (148.0, 156.0));
        let l = prof(PsuType::DirectDc, Some(250.0)).limits(f64::NAN);
        assert_eq!((l.cap_w, l.trip_w), (160.0, 160.0));
    }

    #[test]
    fn declared_range_goes_to_240_on_both_types() {
        assert_eq!(PsuType::AftermarketUsbC.declared_range(), Some((40.0, 240.0)));
        assert_eq!(PsuType::DirectDc.declared_range(), Some((40.0, 240.0)));
        let base = PsuProfile::default();
        for t in [PsuType::AftermarketUsbC, PsuType::DirectDc] {
            let c = PsuChange { psu_type: Some(t), declared_w: Some(240.0), ..Default::default() };
            assert_eq!(apply_change(&base, &c, 1).unwrap().declared_w, Some(240.0));
            let c = PsuChange { psu_type: Some(t), declared_w: Some(240.5), ..Default::default() };
            assert_eq!(apply_change(&base, &c, 1), Err(ChangeError::BadRequest));
        }
    }

    #[test]
    fn big_supplies_get_the_hardware_limited_cap_and_trip() {
        // 200 W and 240 W on USB-C with the 140 W (28 V) contract: 137 / 137.
        for d in [200.0, 240.0] {
            let l = prof(PsuType::AftermarketUsbC, Some(d)).limits(140.0);
            assert_eq!((l.cap_w, l.trip_w), (137.0, 137.0), "usb-c {d}");
        }
        // Same on USB-C with a 20 V / 100 W contract: 97 / 97.
        let l = prof(PsuType::AftermarketUsbC, Some(200.0)).limits(100.0);
        assert_eq!((l.cap_w, l.trip_w), (97.0, 97.0));
        // 200 W and 240 W on Direct DC: the 160 W hard ceiling.
        for d in [200.0, 240.0] {
            let l = prof(PsuType::DirectDc, Some(d)).limits(f64::NAN);
            assert_eq!((l.cap_w, l.trip_w), (160.0, 160.0), "dc {d}");
        }
        // Direct DC 170 W: floor(0.93*170)=158, floor(0.98*170)=166 -> 160.
        let l = prof(PsuType::DirectDc, Some(170.0)).limits(f64::NAN);
        assert_eq!((l.cap_w, l.trip_w), (158.0, 160.0));
        // Unreadable PD contract on USB-C counts as the 140 W contract.
        let l = prof(PsuType::AftermarketUsbC, Some(240.0)).limits(f64::NAN);
        assert_eq!((l.cap_w, l.trip_w), (137.0, 137.0));
    }

    #[test]
    fn limit_note_explains_effective_limits() {
        let n = prof(PsuType::AftermarketUsbC, Some(200.0)).limit_note(140.0).unwrap();
        assert!(n.contains("Declared 200 W would allow a 186 W cap and 196 W trip"), "{n}");
        assert!(n.contains("Effective cap 137 W, trip 137 W"), "{n}");
        assert!(n.contains("USB-C is limited to 137 W"), "{n}");
        assert!(n.contains("97 C thermal backstop"), "{n}");
        let n = prof(PsuType::DirectDc, Some(240.0)).limit_note(f64::NAN).unwrap();
        assert!(n.contains("Effective cap 160 W, trip 160 W"), "{n}");
        assert!(n.contains("160 W hard ceiling"), "{n}");
        // Fully usable declarations get no note.
        assert_eq!(prof(PsuType::DirectDc, Some(150.0)).limit_note(f64::NAN), None);
        assert_eq!(prof(PsuType::AftermarketUsbC, Some(140.0)).limit_note(140.0), None);
        assert_eq!(PsuProfile::default().limit_note(140.0), None);
    }

    #[test]
    fn override_needs_the_current_ack() {
        let mut p = prof(PsuType::DirectDc, Some(160.0));
        p.override_on = true;
        assert!(!p.override_active());
        assert_eq!(p.limits(f64::NAN).rail_max_mv, SAFE_RAIL_MAX_MV);
        p.ack = Some(PsuAck { version: ACK_VERSION + 1, at_unix: 5 });
        assert!(!p.override_active());
        p.ack = Some(PsuAck { version: ACK_VERSION, at_unix: 5 });
        assert!(p.override_active());
        let l = p.limits(f64::NAN);
        assert_eq!((l.rail_max_mv, l.base_max_mhz), (4198, 520));
    }

    #[test]
    fn usb_c_override_keeps_the_137_trip() {
        let mut p = acked(PsuProfile::default());
        p.override_cap_w = Some(155.0);
        let l = p.limits(140.0);
        assert_eq!((l.cap_w, l.trip_w), (137.0, 137.0));
        let mut a = acked(prof(PsuType::AftermarketUsbC, Some(100.0)));
        a.override_cap_w = Some(120.0);
        let l = a.limits(140.0);
        assert_eq!((l.cap_w, l.trip_w), (120.0, 137.0));
    }

    #[test]
    fn direct_dc_override_is_bounded_by_the_hard_ceiling() {
        let mut p = acked(prof(PsuType::DirectDc, Some(160.0)));
        p.override_cap_w = Some(150.0);
        let l = p.limits(f64::NAN);
        assert_eq!((l.cap_w, l.trip_w), (150.0, 157.0));
        p.override_cap_w = Some(400.0);
        let l = p.limits(f64::NAN);
        assert_eq!((l.cap_w, l.trip_w), (160.0, 160.0));
        assert!(l.trip_w <= HARD_POWER_W);
    }

    #[test]
    fn gate_requires_ack_above_3990_and_432() {
        let p = PsuProfile::default();
        assert_eq!(gate_setpoint(&p, 140.0, Some(3990), Some(432), None), Gate::Ok);
        assert_eq!(gate_setpoint(&p, 140.0, Some(4016), None, None), Gate::AckRequired);
        assert_eq!(gate_setpoint(&p, 140.0, None, Some(438), None), Gate::AckRequired);
        assert_eq!(gate_setpoint(&p, 140.0, Some(4224), None, None), Gate::OutOfRange);
        let o = acked(p.clone());
        assert_eq!(gate_setpoint(&o, 140.0, Some(4198), Some(520), None), Gate::Ok);
        assert_eq!(gate_setpoint(&o, 140.0, None, Some(526), None), Gate::OutOfRange);
    }

    #[test]
    fn gate_power_targets() {
        let p = PsuProfile::default();
        assert_eq!(gate_setpoint(&p, 140.0, None, None, Some(130.0)), Gate::Ok);
        assert_eq!(gate_setpoint(&p, 140.0, None, None, Some(140.0)), Gate::OutOfRange);
        let d = prof(PsuType::DirectDc, Some(100.0));
        assert_eq!(gate_setpoint(&d, 140.0, None, None, Some(120.0)), Gate::AckRequired);
        assert_eq!(gate_setpoint(&d, 140.0, None, None, Some(161.0)), Gate::OutOfRange);
    }

    #[test]
    fn conf_round_trip_and_legacy_override() {
        let mut p = acked(prof(PsuType::DirectDc, Some(150.0)));
        p.override_cap_w = Some(145.0);
        p.last_revert = Some((RevertReason::Thermal, 99));
        assert_eq!(PsuProfile::from_conf(&p.to_conf()), p);
        let legacy = PsuProfile::from_conf("override_max_w=100\n");
        assert_eq!(legacy.psu_type, PsuType::AftermarketUsbC);
        assert_eq!(legacy.declared_w, Some(100.0));
        assert!(!legacy.override_on);
        assert_eq!(PsuProfile::from_conf(""), PsuProfile::default());
        // A forged ack line without the accept text does not count.
        assert!(PsuProfile::from_conf("override=on\nack=yes|v1|5\n").ack.is_none());
    }

    #[test]
    fn revert_clears_override_and_ack() {
        let mut p = acked(PsuProfile::default());
        p.revert(RevertReason::PowerTrip, 7);
        assert!(!p.override_on && p.ack.is_none());
        assert_eq!(p.last_revert, Some((RevertReason::PowerTrip, 7)));
        assert_eq!(p.limits(140.0).rail_max_mv, SAFE_RAIL_MAX_MV);
    }

    #[test]
    fn revert_reasons_in_priority_order() {
        assert_eq!(revert_reason(false, 200.0, 137.0, 99.0, true), None);
        assert_eq!(revert_reason(true, 200.0, 137.0, 97.0, true), Some(RevertReason::Thermal));
        assert_eq!(revert_reason(true, 138.0, 137.0, 80.0, true), Some(RevertReason::PowerTrip));
        assert_eq!(revert_reason(true, 120.0, 137.0, 80.0, true), Some(RevertReason::ChipFault));
        assert_eq!(revert_reason(true, 120.0, 137.0, 80.0, false), None);
    }

    fn healthy() -> Vec<(f32, f32)> {
        vec![(510.0, 1.2); 12]
    }

    fn chip_dead(i: usize) -> Vec<(f32, f32)> {
        let mut v = healthy();
        v[i] = (0.0, 100.0);
        v
    }

    #[test]
    fn chip_readings_are_classified() {
        assert_eq!(classify_chips(&vec![(0.0, 100.0); 12], 12, &[]), ChipReading::Unknown);
        assert_eq!(classify_chips(&[], 12, &[]), ChipReading::Unknown);
        assert_eq!(classify_chips(&healthy(), 12, &[]), ChipReading::Healthy);
        assert_eq!(classify_chips(&chip_dead(4), 12, &[]), ChipReading::Fault);
        assert_eq!(classify_chips(&healthy()[..11], 12, &[]), ChipReading::Fault);
        let mut weak = healthy();
        weak[2] = (300.0, 55.0);
        assert_eq!(classify_chips(&weak, 12, &[]), ChipReading::Fault);
        // The chip the dead-chip recovery is re-initialising is not ours.
        assert_eq!(classify_chips(&chip_dead(10), 12, &[10]), ChipReading::Healthy);
        assert_eq!(classify_chips(&healthy()[..10], 12, &[10, 11]), ChipReading::Healthy);
        // Another chip failing during that recovery still counts.
        let mut two = chip_dead(10);
        two[3] = (0.0, 100.0);
        assert_eq!(classify_chips(&two, 12, &[10]), ChipReading::Fault);
    }

    #[test]
    fn chip_fault_needs_45_seconds_not_three_loops() {
        let mut w = ChipFaultWatch::default();
        let fault = classify_chips(&chip_dead(4), 12, &[]);
        // The .12 bug: three readings 200 ms apart tripped it.
        assert!(!w.tick(100.0, fault));
        assert!(!w.tick(100.2, fault));
        assert!(!w.tick(100.4, fault));
        assert!(!w.tick(130.0, fault));
        assert!(!w.tick(144.9, fault));
        assert!(w.tick(145.0, fault), "45 s of fault over 5 readings trips");
        // Status every ~15 s: trips at the 4th reading (45 s after the first).
        let mut w = ChipFaultWatch::default();
        for t in [0.0, 15.0, 30.0] {
            assert!(!w.tick(t, fault));
        }
        assert!(w.tick(45.0, fault));
    }

    #[test]
    fn one_bad_or_missing_reading_neither_trips_nor_resets() {
        let fault = ChipReading::Fault;
        // A single bad reading among healthy ones never trips.
        let mut w = ChipFaultWatch::default();
        for i in 0..20 {
            let t = i as f64 * 15.0;
            let r = if i == 7 { fault } else { ChipReading::Healthy };
            assert!(!w.tick(t, r));
        }
        // One missing status (no call, or an Unknown reading) keeps the fault going.
        let mut w = ChipFaultWatch::default();
        assert!(!w.tick(0.0, fault));
        assert!(!w.tick(15.0, ChipReading::Unknown));
        assert!(!w.tick(30.0, fault));
        assert_eq!(w.fault_age_s(30.0), Some(30.0));
        assert!(w.tick(45.0, fault));
        // Two missing statuses in a row (>35 s gap) start it over.
        let mut w = ChipFaultWatch::default();
        assert!(!w.tick(0.0, fault));
        assert!(!w.tick(15.0, fault));
        assert!(!w.tick(60.0, fault));
        assert_eq!(w.fault_age_s(60.0), Some(0.0));
        assert!(!w.tick(90.0, fault));
        assert!(w.tick(105.0, fault));
        // A healthy reading resets.
        let mut w = ChipFaultWatch::default();
        for t in [0.0, 15.0, 30.0] {
            w.tick(t, fault);
        }
        assert!(!w.tick(40.0, ChipReading::Healthy));
        assert!(!w.tick(45.0, fault));
        assert_eq!(w.fault_age_s(45.0), Some(0.0));
    }

    #[test]
    fn a_dead_chip_reinit_does_not_revert_the_override_but_power_still_does() {
        let mut w = ChipFaultWatch::default();
        let mut t = 0.0;
        // Chip 10 drops; the dead-chip watch starts its re-init at 60 s.
        for _ in 0..3 {
            assert!(!w.tick(t, classify_chips(&chip_dead(10), 12, &[])));
            t += 15.0;
        }
        // While it is being recovered its own missing telemetry is ignored,
        // through the re-enumeration (Unknown) and the warmup.
        for i in 0..20 {
            let chips = if i < 10 { vec![(0.0, 100.0); 12] } else { chip_dead(10) };
            let fault = w.tick(t, classify_chips(&chips, 12, &[10]));
            assert!(!fault);
            assert_eq!(revert_reason(true, 120.0, 137.0, 80.0, fault), None);
            t += 15.0;
        }
        // A real power or thermal trip still reverts at once, mid-recovery.
        assert_eq!(revert_reason(true, 138.0, 137.0, 80.0, false), Some(RevertReason::PowerTrip));
        assert_eq!(revert_reason(true, 120.0, 137.0, 97.5, false), Some(RevertReason::Thermal));
        // If recovery gives up the chip is no longer ignored: 45 s later it trips.
        let start = t;
        while !w.tick(t, classify_chips(&chip_dead(10), 12, &[])) {
            t += 15.0;
            assert!(t - start <= 60.0);
        }
        assert!(t - start >= CHIP_FAULT_HOLD_S);
    }

    #[test]
    fn rail_clamp_and_safe_domains() {
        let p = PsuProfile::default();
        assert_eq!(clamp_rail_mv(&p, 4198), 3990);
        assert_eq!(clamp_rail_mv(&acked(p.clone()), 4300), 4198);
        assert_eq!(safe_domains([480, 500, 520, 540]), [432, 452, 472, 492]);
        assert_eq!(safe_domains([396, 416, 436, 456]), [396, 416, 436, 456]);
    }

    #[test]
    fn zones() {
        assert_eq!(rail_zone(3990), Zone::Safe);
        assert_eq!(rail_zone(4016), Zone::Caution);
        assert_eq!(rail_zone(4198), Zone::Caution);
        assert_eq!(rail_zone(4224), Zone::Blocked);
        assert_eq!(base_zone(432), Zone::Safe);
        assert_eq!(base_zone(433), Zone::Caution);
        assert_eq!(base_zone(521), Zone::Blocked);
        // 4198 is the last grid point at or below 4200: 3600 + 23 x 26.
        assert_eq!(OVERRIDE_RAIL_MAX_MV as i32, 3600 + 23 * 26);
    }

    #[test]
    fn apply_change_needs_typed_ack_for_override() {
        let base = PsuProfile::default();
        let on = PsuChange { override_on: Some(true), ..Default::default() };
        assert_eq!(apply_change(&base, &on, 1), Err(ChangeError::AckRequired));
        let wrong = PsuChange { override_on: Some(true), ack_text: Some("i accept".into()), ..Default::default() };
        assert_eq!(apply_change(&base, &wrong, 1), Err(ChangeError::AckRequired));
        let ok = PsuChange { override_on: Some(true), ack_text: Some("I ACCEPT".into()), ..Default::default() };
        let p = apply_change(&base, &ok, 42).unwrap();
        assert!(p.override_active());
        assert_eq!(p.ack, Some(PsuAck { version: ACK_VERSION, at_unix: 42 }));
        // Stored ack: switching off and on again needs no retyping.
        let off = apply_change(&p, &PsuChange { override_on: Some(false), ..Default::default() }, 43).unwrap();
        assert!(!off.override_on && off.acked());
        assert!(apply_change(&off, &on, 44).unwrap().override_active());
        let revoked = apply_change(&p, &PsuChange { ack_revoke: true, ..Default::default() }, 45).unwrap();
        assert!(!revoked.override_on && !revoked.acked());
    }

    #[test]
    fn apply_change_validates_declared_and_cap_ranges() {
        let base = PsuProfile::default();
        let dc = PsuChange { psu_type: Some(PsuType::DirectDc), declared_w: Some(150.0), ..Default::default() };
        let p = apply_change(&base, &dc, 1).unwrap();
        assert_eq!((p.psu_type, p.declared_w), (PsuType::DirectDc, Some(150.0)));
        let usb = PsuChange { psu_type: Some(PsuType::AftermarketUsbC), declared_w: Some(150.0), ..Default::default() };
        assert_eq!(apply_change(&base, &usb, 1).unwrap().declared_w, Some(150.0));
        let usb_hi = PsuChange { psu_type: Some(PsuType::AftermarketUsbC), declared_w: Some(241.0), ..Default::default() };
        assert_eq!(apply_change(&base, &usb_hi, 1), Err(ChangeError::BadRequest));
        let factory_w = PsuChange { declared_w: Some(100.0), ..Default::default() };
        assert_eq!(apply_change(&base, &factory_w, 1), Err(ChangeError::BadRequest));
        let cap = PsuChange { override_cap_w: Some(150.0), ..Default::default() };
        assert_eq!(apply_change(&base, &cap, 1), Err(ChangeError::BadRequest));
        let mut d = p.clone();
        d.override_cap_w = Some(155.0);
        let back = apply_change(&d, &PsuChange { psu_type: Some(PsuType::FactoryUsbC), ..Default::default() }, 1).unwrap();
        assert_eq!(back.override_cap_w, Some(137.0));
        assert_eq!(back.declared_w, None);
    }

    #[test]
    fn gate_chip_targets_needs_override_above_432() {
        let safe = [432u32; 12];
        let mut over_safe = safe;
        over_safe[3] = 438;
        let at_cap = {
            let mut t = safe;
            t[0] = OVERRIDE_CHIP_MAX_MHZ;
            t
        };
        let too_high = {
            let mut t = safe;
            t[0] = OVERRIDE_CHIP_MAX_MHZ + 1;
            t
        };
        let base = PsuProfile::default();
        assert_eq!(gate_chip_targets(&base, &safe), Gate::Ok);
        assert_eq!(gate_chip_targets(&base, &over_safe), Gate::AckRequired);
        assert_eq!(gate_chip_targets(&base, &at_cap), Gate::AckRequired);
        assert_eq!(gate_chip_targets(&base, &too_high), Gate::OutOfRange);
        let mut p = base.clone();
        p.ack = Some(PsuAck { version: ACK_VERSION, at_unix: 1 });
        p.override_on = true;
        assert!(p.override_active());
        assert_eq!(gate_chip_targets(&p, &over_safe), Gate::Ok);
        assert_eq!(gate_chip_targets(&p, &at_cap), Gate::Ok);
        assert_eq!(gate_chip_targets(&p, &too_high), Gate::OutOfRange);
    }
}
