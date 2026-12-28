// SPDX-License-Identifier: GPL-3.0-or-later
//! Parking sonar (`0x001C`) and IMU/brake dynamics (`0x001D`) wire event types.

/// Source presence bits for [`ParkingSensorsEvent::valid_mask`] (`MZD_PARKING_VALID_*`).
pub const PARKING_VALID_SONAR_0114: u8 = 1 << 0;
pub const PARKING_VALID_VIEW_0102: u8 = 1 << 1;
const PARKING_VALID_KNOWN: u8 = PARKING_VALID_SONAR_0114 | PARKING_VALID_VIEW_0102;

/// Status flag bits for [`ParkingSensorsEvent::status_flags`] (`MZD_PARKING_STATUS_*`).
pub const PARKING_STATUS_ACTIVE: u8 = 1 << 0;
pub const PARKING_STATUS_ERROR: u8 = 1 << 1;
pub const PARKING_STATUS_DISP_REQ: u8 = 1 << 2;

/// Normalized 6-zone ultrasonic parking sensor & camera-view status snapshot
/// (`EvtParkingSensors`, `0x001C`, fixed 16 B C-ABI `struct mzd_evt_parking_sensors`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// `zones` is normalized to `[front_l, front_c, front_r, rear_l, rear_c, rear_r]` (`0..=7`),
/// translating Mazda's `0x0114` wire byte order (`p[5], p[3], p[4], p[8], p[6], p[7]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParkingSensorsEvent {
    pub valid_mask: u8,
    pub status_flags: u8,
    pub sys_variation: u8,
    pub zones: [u8; 6],
    pub camera_view_status: u8,
    pub view_system_status: u8,
}

impl ParkingSensorsEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & PARKING_VALID_KNOWN) == 0
    }

    #[inline]
    pub const fn has_sonar(&self) -> bool {
        (self.valid_mask & PARKING_VALID_SONAR_0114) != 0
    }

    #[inline]
    pub const fn has_view(&self) -> bool {
        (self.valid_mask & PARKING_VALID_VIEW_0102) != 0
    }

    #[inline]
    pub const fn is_active(&self) -> bool {
        self.has_sonar() && (self.status_flags & PARKING_STATUS_ACTIVE) != 0
    }

    #[inline]
    pub const fn is_error(&self) -> bool {
        self.has_sonar() && (self.status_flags & PARKING_STATUS_ERROR) != 0
    }

    #[inline]
    pub const fn is_display_requested(&self) -> bool {
        self.has_sonar() && (self.status_flags & PARKING_STATUS_DISP_REQ) != 0
    }

    /// Front three sonar zones `[front_l, front_c, front_r]` (`0..=7`), `None` if `0x0114` unseen.
    #[inline]
    pub const fn front_zones(&self) -> Option<[u8; 3]> {
        if self.has_sonar() {
            Some([self.zones[0], self.zones[1], self.zones[2]])
        } else {
            None
        }
    }

    /// Rear three sonar zones `[rear_l, rear_c, rear_r]` (`0..=7`), `None` if `0x0114` unseen.
    #[inline]
    pub const fn rear_zones(&self) -> Option<[u8; 3]> {
        if self.has_sonar() {
            Some([self.zones[3], self.zones[4], self.zones[5]])
        } else {
            None
        }
    }

    /// True when `0x0114` is valid and at least one sonar zone reports a non-zero proximity level.
    #[inline]
    pub const fn any_zone_active(&self) -> bool {
        self.has_sonar()
            && (self.zones[0] != 0
                || self.zones[1] != 0
                || self.zones[2] != 0
                || self.zones[3] != 0
                || self.zones[4] != 0
                || self.zones[5] != 0)
    }

    /// Merge all source groups covered by `delta.valid_mask` into `self` without clobbering the
    /// sibling source (`0x0114` sonar vs `0x0102` camera view).
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & PARKING_VALID_KNOWN;
        if m == 0 {
            return;
        }
        if (m & PARKING_VALID_SONAR_0114) != 0 {
            self.status_flags = delta.status_flags;
            self.sys_variation = delta.sys_variation;
            self.zones = delta.zones;
        }
        if (m & PARKING_VALID_VIEW_0102) != 0 {
            self.camera_view_status = delta.camera_view_status;
            self.view_system_status = delta.view_system_status;
        }
        self.valid_mask |= m;
    }
}

/// Sensor presence bits for [`VehicleDynamicsEvent::valid_mask`] (`MZD_DYNAMICS_VALID_*`).
pub const DYNAMICS_VALID_YAW: u32 = 1 << 0;
pub const DYNAMICS_VALID_LONG_ACCEL: u32 = 1 << 1;
pub const DYNAMICS_VALID_BRAKE_PRESSURE: u32 = 1 << 2;
pub const DYNAMICS_VALID_LAT_ACCEL: u32 = 1 << 3;
const DYNAMICS_VALID_KNOWN: u32 = DYNAMICS_VALID_YAW
    | DYNAMICS_VALID_LONG_ACCEL
    | DYNAMICS_VALID_BRAKE_PRESSURE
    | DYNAMICS_VALID_LAT_ACCEL;

/// Sentinel value (`i16::MIN == -32768`) used in calibrated [`VehicleDynamicsEvent`] fields
/// whenever the corresponding sensor is unobserved or SNA (`MZD_DYNAMICS_INVALID_I16`).
pub const DYNAMICS_INVALID_I16: i16 = i16::MIN;

/// Pure-integer round-half-away-from-zero division (`den > 0`), matching `f64::round()` verbatim.
#[inline]
const fn round_div_i64_half_away(num: i64, den: i64) -> i64 {
    if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    }
}

/// Factory-calibrated yaw rate in `0.1 deg/s` (`+CCW / Left`) from `0x0116`:
/// `round((sum / cnt - 2047.0) * 10.0 / 26.5)`.
///
/// Rejects `sample_count == 0` and SNA average `>= 4094` (`sum >= 4094 * cnt`).
#[inline]
pub const fn calibrate_yaw_rate_deg_s_x10(sum_raw: u16, sample_count: u8) -> Option<i16> {
    if sample_count == 0 {
        return None;
    }
    let cnt = sample_count as u32;
    if (sum_raw as u32) >= 4094 * cnt {
        return None;
    }
    let cnt_i = sample_count as i64;
    let num = (sum_raw as i64 - 2047 * cnt_i) * 20;
    let den = 53 * cnt_i;
    Some(round_div_i64_half_away(num, den) as i16)
}

/// Factory-calibrated longitudinal or lateral acceleration in `0.01 m/s^2` (`cm/s^2`) from
/// `0x0116` (`+Forward`) or `0x0169 0xD902` (`+Left`): `(raw as i32 - 4000)`.
///
/// Requires `qf == 3` and 13-bit range `raw <= 8191`.
#[inline]
pub const fn calibrate_accel_cm_s2(raw: u16, qf: u8) -> Option<i16> {
    if qf != 3 || raw > 8191 {
        return None;
    }
    Some((raw as i32 - 4000) as i16)
}

/// Factory-calibrated hydraulic brake line pressure in `kPa` from `0x0116`:
/// `round(raw * 32.768 - 5000.0)` (`0.032768 MPa/LSB - 5.0 MPa`, resting baseline `152 ≈ -19 kPa`).
///
/// Requires `qf == 3` and valid sensor range `raw <= 762`.
#[inline]
pub const fn calibrate_brake_pressure_kpa(raw: u16, qf: u8) -> Option<i16> {
    if qf != 3 || raw > 762 {
        return None;
    }
    let num = (raw as i64) * 32_768 - 5_000_000;
    Some(round_div_i64_half_away(num, 1_000) as i16)
}

/// Normalized factory-calibrated vehicle IMU & hydraulic brake pressure snapshot
/// (`EvtVehicleDynamics`, `0x001D`, fixed 24 B C-ABI `struct mzd_evt_vehicle_dynamics`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set, rate-limited to `<= 20 Hz` (`>= 50 ms` cadence) in
/// `mzdd-core`.
///
/// Exposes BOTH raw CAN counts/QF AND factory-calibrated fixed-point derived values (`i16::MIN`
/// when unobserved or SNA).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VehicleDynamicsEvent {
    pub valid_mask: u32,
    pub yaw_rate_sum_raw: u16,
    pub long_accel_raw: u16,
    pub brake_pressure_raw: u16,
    pub lat_accel_raw: u16,
    pub yaw_rate_deg_s_x10: i16,
    pub lat_accel_cm_s2: i16,
    pub long_accel_cm_s2: i16,
    pub brake_pressure_kpa: i16,
    pub yaw_sample_count: u8,
    pub long_accel_qf: u8,
    pub brake_pressure_qf: u8,
    pub lat_accel_qf: u8,
}

impl Default for VehicleDynamicsEvent {
    fn default() -> Self {
        Self {
            valid_mask: 0,
            yaw_rate_sum_raw: 0,
            long_accel_raw: 0,
            brake_pressure_raw: 0,
            lat_accel_raw: 0,
            yaw_rate_deg_s_x10: DYNAMICS_INVALID_I16,
            lat_accel_cm_s2: DYNAMICS_INVALID_I16,
            long_accel_cm_s2: DYNAMICS_INVALID_I16,
            brake_pressure_kpa: DYNAMICS_INVALID_I16,
            yaw_sample_count: 0,
            long_accel_qf: 0,
            brake_pressure_qf: 0,
            lat_accel_qf: 0,
        }
    }
}

impl VehicleDynamicsEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.valid_mask & DYNAMICS_VALID_KNOWN) == 0
    }

    #[inline]
    pub const fn yaw_rate_deg_s_x10(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_YAW) != 0
            && self.yaw_rate_deg_s_x10 != DYNAMICS_INVALID_I16
        {
            Some(self.yaw_rate_deg_s_x10)
        } else {
            None
        }
    }

    #[inline]
    pub const fn lat_accel_cm_s2(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_LAT_ACCEL) != 0
            && self.lat_accel_cm_s2 != DYNAMICS_INVALID_I16
        {
            Some(self.lat_accel_cm_s2)
        } else {
            None
        }
    }

    #[inline]
    pub const fn long_accel_cm_s2(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_LONG_ACCEL) != 0
            && self.long_accel_cm_s2 != DYNAMICS_INVALID_I16
        {
            Some(self.long_accel_cm_s2)
        } else {
            None
        }
    }

    #[inline]
    pub const fn brake_pressure_kpa(&self) -> Option<i16> {
        if (self.valid_mask & DYNAMICS_VALID_BRAKE_PRESSURE) != 0
            && self.brake_pressure_kpa != DYNAMICS_INVALID_I16
        {
            Some(self.brake_pressure_kpa)
        } else {
            None
        }
    }

    /// True if at least one valid calibrated sensor field is populated.
    #[inline]
    pub const fn has_any_valid_sensor(&self) -> bool {
        self.yaw_rate_deg_s_x10().is_some()
            || self.lat_accel_cm_s2().is_some()
            || self.long_accel_cm_s2().is_some()
            || self.brake_pressure_kpa().is_some()
    }

    /// Merge all valid sensors present in `delta.valid_mask` into `self` without clobbering
    /// unrelated sensors. Sensors carrying [`DYNAMICS_INVALID_I16`] are rejected fail-closed.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask & DYNAMICS_VALID_KNOWN;
        if m == 0 {
            return;
        }
        if (m & DYNAMICS_VALID_YAW) != 0 && delta.yaw_rate_deg_s_x10 != DYNAMICS_INVALID_I16 {
            self.yaw_rate_sum_raw = delta.yaw_rate_sum_raw;
            self.yaw_sample_count = delta.yaw_sample_count;
            self.yaw_rate_deg_s_x10 = delta.yaw_rate_deg_s_x10;
            self.valid_mask |= DYNAMICS_VALID_YAW;
        }
        if (m & DYNAMICS_VALID_LONG_ACCEL) != 0 && delta.long_accel_cm_s2 != DYNAMICS_INVALID_I16 {
            self.long_accel_raw = delta.long_accel_raw;
            self.long_accel_qf = delta.long_accel_qf;
            self.long_accel_cm_s2 = delta.long_accel_cm_s2;
            self.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
        }
        if (m & DYNAMICS_VALID_BRAKE_PRESSURE) != 0
            && delta.brake_pressure_kpa != DYNAMICS_INVALID_I16
        {
            self.brake_pressure_raw = delta.brake_pressure_raw;
            self.brake_pressure_qf = delta.brake_pressure_qf;
            self.brake_pressure_kpa = delta.brake_pressure_kpa;
            self.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
        }
        if (m & DYNAMICS_VALID_LAT_ACCEL) != 0 && delta.lat_accel_cm_s2 != DYNAMICS_INVALID_I16 {
            self.lat_accel_raw = delta.lat_accel_raw;
            self.lat_accel_qf = delta.lat_accel_qf;
            self.lat_accel_cm_s2 = delta.lat_accel_cm_s2;
            self.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
        }
    }

    /// Apply a live hardware frame update for all sensors owned by `source_mask` (`0x0116` owns
    /// yaw + long_accel + brake_pressure; `0x0169` owns lat_accel).
    ///
    /// Unlike [`Self::merge_from`], if a sensor inside `source_mask` drops to SNA (`qf != 3` or
    /// invalid range), its `valid_mask` bit is cleared and its calibrated field resets to
    /// [`DYNAMICS_INVALID_I16`] while keeping sensors from other source frames intact.
    pub fn apply_source_group(&mut self, delta: &Self, source_mask: u32) {
        let sm = source_mask & DYNAMICS_VALID_KNOWN;
        if sm == 0 {
            return;
        }
        if (sm & DYNAMICS_VALID_YAW) != 0 {
            self.yaw_rate_sum_raw = delta.yaw_rate_sum_raw;
            self.yaw_sample_count = delta.yaw_sample_count;
            if (delta.valid_mask & DYNAMICS_VALID_YAW) != 0
                && delta.yaw_rate_deg_s_x10 != DYNAMICS_INVALID_I16
            {
                self.yaw_rate_deg_s_x10 = delta.yaw_rate_deg_s_x10;
                self.valid_mask |= DYNAMICS_VALID_YAW;
            } else {
                self.yaw_rate_deg_s_x10 = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_YAW;
            }
        }
        if (sm & DYNAMICS_VALID_LONG_ACCEL) != 0 {
            self.long_accel_raw = delta.long_accel_raw;
            self.long_accel_qf = delta.long_accel_qf;
            if (delta.valid_mask & DYNAMICS_VALID_LONG_ACCEL) != 0
                && delta.long_accel_cm_s2 != DYNAMICS_INVALID_I16
            {
                self.long_accel_cm_s2 = delta.long_accel_cm_s2;
                self.valid_mask |= DYNAMICS_VALID_LONG_ACCEL;
            } else {
                self.long_accel_cm_s2 = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_LONG_ACCEL;
            }
        }
        if (sm & DYNAMICS_VALID_BRAKE_PRESSURE) != 0 {
            self.brake_pressure_raw = delta.brake_pressure_raw;
            self.brake_pressure_qf = delta.brake_pressure_qf;
            if (delta.valid_mask & DYNAMICS_VALID_BRAKE_PRESSURE) != 0
                && delta.brake_pressure_kpa != DYNAMICS_INVALID_I16
            {
                self.brake_pressure_kpa = delta.brake_pressure_kpa;
                self.valid_mask |= DYNAMICS_VALID_BRAKE_PRESSURE;
            } else {
                self.brake_pressure_kpa = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_BRAKE_PRESSURE;
            }
        }
        if (sm & DYNAMICS_VALID_LAT_ACCEL) != 0 {
            self.lat_accel_raw = delta.lat_accel_raw;
            self.lat_accel_qf = delta.lat_accel_qf;
            if (delta.valid_mask & DYNAMICS_VALID_LAT_ACCEL) != 0
                && delta.lat_accel_cm_s2 != DYNAMICS_INVALID_I16
            {
                self.lat_accel_cm_s2 = delta.lat_accel_cm_s2;
                self.valid_mask |= DYNAMICS_VALID_LAT_ACCEL;
            } else {
                self.lat_accel_cm_s2 = DYNAMICS_INVALID_I16;
                self.valid_mask &= !DYNAMICS_VALID_LAT_ACCEL;
            }
        }
    }
}
