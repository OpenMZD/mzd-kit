// SPDX-License-Identifier: GPL-3.0-or-later
//! Time observations, USB OS bundle info, powertrain telemetry, GNSS fixes, and Bluetooth peers.

/// Flag bits for [`TimeObservation`] (`MZD_TIME_FLAG_*` in `sdk/include/mzd.h`).
pub const TIME_FLAG_VALID: u8 = 1 << 0;
pub const TIME_FLAG_HAS_UTC_OFFSET: u8 = 1 << 1;
pub const TIME_FLAG_HAS_DST_OFFSET: u8 = 1 << 2;
pub const TIME_FLAG_HAS_UNCERTAINTY: u8 = 1 << 3;

/// Independent hardware/car time source (`MZD_TIME_SRC_*` in `sdk/include/mzd.h`).
///
/// Layer 1 exposes each source independently (never picking a winner); phone/CarPlay time
/// originates in `cprxd` (`/run/cprxd/control.sock` `time_observation`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TimeSource {
    #[default]
    Unknown = 0,
    Gnss = 1,
    Rtc = 2,
    VehicleBus = 3,
    Sim = 4,
}

impl TryFrom<u8> for TimeSource {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Gnss),
            2 => Ok(Self::Rtc),
            3 => Ok(Self::VehicleBus),
            4 => Ok(Self::Sim),
            other => Err(other),
        }
    }
}

/// Normalized time observation (`EvtTimeObservation`, `0x0014`, 32 B C-ABI).
///
/// Carries no opinionated year bounds (any representable `i64` Unix ms including pre-1970 or 1975
/// is valid). `observed_mono_ms` uses `CLOCK_MONOTONIC` so freshness and forward projection stay
/// immune to `CLOCK_REALTIME` steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeObservation {
    pub source: TimeSource,
    pub valid: bool,
    pub observed_mono_ms: u64,
    pub utc_ms: Option<i64>,
    pub utc_offset_min: Option<i16>,
    pub dst_offset_min: Option<i16>,
    pub uncertainty_ms: Option<u32>,
}

impl TimeObservation {
    /// Construct an explicit invalidation observation (e.g. GNSS fix lost or RTC absent).
    #[inline]
    pub const fn invalid(source: TimeSource, observed_mono_ms: u64) -> Self {
        Self {
            source,
            valid: false,
            observed_mono_ms,
            utc_ms: None,
            utc_offset_min: None,
            dst_offset_min: None,
            uncertainty_ms: None,
        }
    }

    /// Monotonic age in milliseconds relative to `now_mono_ms`.
    #[inline]
    pub const fn age_ms(&self, now_mono_ms: u64) -> u64 {
        now_mono_ms.saturating_sub(self.observed_mono_ms)
    }

    /// Project `utc_ms` forward to `now_mono_ms` via monotonic elapsed time (`None` if invalid).
    #[inline]
    pub fn projected_utc_ms(&self, now_mono_ms: u64) -> Option<i64> {
        if !self.valid {
            return None;
        }
        let base = self.utc_ms?;
        let dt = i64::try_from(self.age_ms(now_mono_ms)).ok()?;
        base.checked_add(dt)
    }
}

/// Flag bits for [`UsbBundleInfo`] (`MZD_USB_BUNDLE_FLAG_*` in `sdk/include/mzd.h`).
pub const USB_BUNDLE_FLAG_PRESENT: u8 = 1 << 0;
pub const USB_BUNDLE_FLAG_CAN_INSTALL: u8 = 1 << 1;
pub const USB_BUNDLE_FLAG_HAS_INITRAMFS: u8 = 1 << 2;

/// Verified removable USB OS bundle descriptor (`EvtUsbBundleReady`, `0x0015`, 16 B C-ABI + TLVs).
///
/// Emitted whenever Layer 1 detects and cryptographically verifies a `.mzd` OS bundle on
/// a removable USB drive (`present == true`), and again with `present == false` when unplugged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbBundleInfo {
    pub present: bool,
    pub can_install: bool,
    pub has_initramfs: bool,
    pub schema: u8,
    pub kernel_bytes: u32,
    pub initramfs_bytes: u32,
    pub total_bytes: u32,
    pub name: String,
    pub version: String,
    pub board: String,
    pub sha256: String,
    pub bundle_dir: String,
}

impl UsbBundleInfo {
    /// Construct an absent/unplugged USB OS bundle notification (`present == false`).
    #[inline]
    pub const fn absent() -> Self {
        Self {
            present: false,
            can_install: false,
            has_initramfs: false,
            schema: 0,
            kernel_bytes: 0,
            initramfs_bytes: 0,
            total_bytes: 0,
            name: String::new(),
            version: String::new(),
            board: String::new(),
            sha256: String::new(),
            bundle_dir: String::new(),
        }
    }

    /// Human-readable display label (`"<name> <version>"`, `"<name>"`, or `"<unnamed>"`).
    pub fn display_label(&self) -> String {
        let base = if self.name.is_empty() {
            "<unnamed>"
        } else {
            self.name.as_str()
        };
        if self.version.is_empty() || base.contains(self.version.as_str()) {
            base.to_owned()
        } else {
            format!("{base} {}", self.version)
        }
    }
}

/// Execution mode for `CmdUsbUpdate` (`0x0167`, `MZD_USB_UPDATE_*` in `sdk/include/mzd.h`).
///
/// An empty `0 B` wire payload defaults to [`UsbUpdateMode::Install`] for v1 backwards compatibility.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum UsbUpdateMode {
    #[default]
    Install = 0,
    Try = 1,
    ApplyStaged = 2,
}

impl TryFrom<u8> for UsbUpdateMode {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Install),
            1 => Ok(Self::Try),
            2 => Ok(Self::ApplyStaged),
            other => Err(other),
        }
    }
}

/// Presence bitmask bits for [`PowertrainTelemetry`] (`MZD_PT_VALID_*` in `sdk/include/mzd.h`).
pub const PT_VALID_RPM: u32 = 1 << 0;
pub const PT_VALID_PCM_SPEED: u32 = 1 << 1;
pub const PT_VALID_ACCEL_PEDAL: u32 = 1 << 2;
pub const PT_VALID_COOLANT_TEMP: u32 = 1 << 3;
pub const PT_VALID_BARO_KPA: u32 = 1 << 4;
pub const PT_VALID_ODOMETER_KM: u32 = 1 << 5;
pub const PT_VALID_AMBIENT_TEMP: u32 = 1 << 6;
pub const PT_VALID_CAN_BATTERY_MV: u32 = 1 << 7;
pub const PT_VALID_FUEL_LEVEL: u32 = 1 << 8;
pub const PT_VALID_STEERING_TORQUE: u32 = 1 << 9;
pub const PT_VALID_EPAS_POWER: u32 = 1 << 10;

/// Normalized vehicle powertrain, environmental, fuel, odometer, and EPAS telemetry snapshot
/// (`EvtPowertrain`, `0x0016`, fixed 32 B C-ABI `struct mzd_evt_powertrain`).
///
/// Each field is explicitly optional via the wire `valid_mask` bitmask so partial updates from
/// independent CAN/VIP frames (`0x015B`, `0x0107`, `0x0123`, `0x011B`, `0x0119`) never conflate
/// unobserved fields with zero readings (such as `0 RPM` or `0 °C`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowertrainTelemetry {
    /// Engine speed in RPM (`0x015B` `u16@3 * 2`).
    pub engine_rpm: Option<u16>,
    /// PCM vehicle speed in `0.01 km/h` (`0x015B` `u16@1`).
    pub pcm_speed_kph_x100: Option<u16>,
    /// Raw accelerator pedal position (`0x015B` `u16@5`).
    pub accel_pedal_raw: Option<u16>,
    /// Engine coolant temperature in °C (`0x0107` `b1 - 40`).
    pub coolant_temp_c: Option<i16>,
    /// Barometric pressure in kPa (`0x0107` `b4 * 2`).
    pub baro_kpa: Option<u16>,
    /// Total vehicle odometer in km (`0x0123` sub-opcode `0xC001` `u32@2`).
    pub odometer_km: Option<u32>,
    /// Outside ambient temperature in °C (`0x0123` sub-opcode `0xC001` `b6 - 40`).
    pub ambient_temp_c: Option<i16>,
    /// CAN GCC supply rail in mV (`0x0123` sub-opcode `0xC000` `b7 * 250`; coarse 250 mV steps,
    /// distinct from the calibrated 18 mV ATOD ADC rail in `EvtPower`/`state.shm`).
    pub can_battery_mv: Option<u16>,
    /// Indicated fuel tank gauge level units (`0x011B` `mask=0x04` `b1`).
    pub fuel_level_raw: Option<u8>,
    /// Signed EPAS steering column torque (`0x0119` `b2 - 128`, `0` = centered).
    pub steering_torque: Option<i8>,
    /// EPAS assist power level (`0x0119` `b1`).
    pub epas_assist_power: Option<u8>,
}

impl PowertrainTelemetry {
    /// Compute the wire `valid_mask` (`MZD_PT_VALID_*`) for all present fields.
    #[inline]
    pub const fn valid_mask(&self) -> u32 {
        let mut m = 0u32;
        if self.engine_rpm.is_some() {
            m |= PT_VALID_RPM;
        }
        if self.pcm_speed_kph_x100.is_some() {
            m |= PT_VALID_PCM_SPEED;
        }
        if self.accel_pedal_raw.is_some() {
            m |= PT_VALID_ACCEL_PEDAL;
        }
        if self.coolant_temp_c.is_some() {
            m |= PT_VALID_COOLANT_TEMP;
        }
        if self.baro_kpa.is_some() {
            m |= PT_VALID_BARO_KPA;
        }
        if self.odometer_km.is_some() {
            m |= PT_VALID_ODOMETER_KM;
        }
        if self.ambient_temp_c.is_some() {
            m |= PT_VALID_AMBIENT_TEMP;
        }
        if self.can_battery_mv.is_some() {
            m |= PT_VALID_CAN_BATTERY_MV;
        }
        if self.fuel_level_raw.is_some() {
            m |= PT_VALID_FUEL_LEVEL;
        }
        if self.steering_torque.is_some() {
            m |= PT_VALID_STEERING_TORQUE;
        }
        if self.epas_assist_power.is_some() {
            m |= PT_VALID_EPAS_POWER;
        }
        m
    }

    /// Returns `true` when no telemetry field has been observed yet.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask() == 0
    }

    /// Merge all present (`Some`) fields from `delta` into `self`.
    /// Returns `true` if any field changed value or transitioned from `None` to `Some`.
    pub fn merge_from(&mut self, delta: &Self) -> bool {
        let mut changed = false;
        macro_rules! merge_opt {
            ($field:ident) => {
                if let Some(v) = delta.$field {
                    if self.$field != Some(v) {
                        self.$field = Some(v);
                        changed = true;
                    }
                }
            };
        }
        merge_opt!(engine_rpm);
        merge_opt!(pcm_speed_kph_x100);
        merge_opt!(accel_pedal_raw);
        merge_opt!(coolant_temp_c);
        merge_opt!(baro_kpa);
        merge_opt!(odometer_km);
        merge_opt!(ambient_temp_c);
        merge_opt!(can_battery_mv);
        merge_opt!(fuel_level_raw);
        merge_opt!(steering_torque);
        merge_opt!(epas_assist_power);
        changed
    }
}

/// Presence bitmask bits for [`GnssFixObservation`] (`MZD_GNSS_VALID_*` in `sdk/include/mzd.h`).
pub const GNSS_VALID_POS: u32 = 1 << 0;
pub const GNSS_VALID_ALT: u32 = 1 << 1;
pub const GNSS_VALID_GEOID: u32 = 1 << 2;
pub const GNSS_VALID_SPEED: u32 = 1 << 3;
pub const GNSS_VALID_HEADING: u32 = 1 << 4;
pub const GNSS_VALID_HDOP: u32 = 1 << 5;
pub const GNSS_VALID_UTC: u32 = 1 << 6;

/// Maximum number of `MZD_TLV_NMEA_SENTENCE` (`0x0019`) TLVs attached to one `EvtGnssFix`.
pub const MAX_GNSS_NMEA_SENTENCES: usize = 4;
/// Maximum ASCII byte length of a single validated `MZD_TLV_NMEA_SENTENCE` (`0x0019`).
pub const MAX_GNSS_NMEA_SENTENCE_BYTES: usize = 120;

/// Normalized GNSS fix quality (`MZD_GNSS_FIX_*` in `sdk/include/mzd.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GnssFixQuality {
    #[default]
    Invalid = 0,
    Gps = 1,
    Dgps = 2,
    DeadReckoning = 3,
}

impl TryFrom<u8> for GnssFixQuality {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Invalid),
            1 => Ok(Self::Gps),
            2 => Ok(Self::Dgps),
            3 => Ok(Self::DeadReckoning),
            other => Err(other),
        }
    }
}

/// Validate a single bounded, checksum-verified NMEA-0183 sentence (`$xxGGA`/`$xxRMC`/`$xxVTG`/`$xxHDT`).
///
/// Rejects control characters (including `\r`, `\n`, `\0`), oversized lines (`> 120 B`),
/// non-ASCII bytes, unsupported proprietary formatters (e.g. `$PSTM*`), and bad `*XX` XOR checksums.
pub fn is_valid_gnss_nmea_sentence(s: &str) -> bool {
    if s.len() < 10 || s.len() > MAX_GNSS_NMEA_SENTENCE_BYTES {
        return false;
    }
    if !s.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return false;
    }
    let Some(rest) = s.strip_prefix('$') else {
        return false;
    };
    let Some((body, hex)) = rest.split_once('*') else {
        return false;
    };
    if hex.len() != 2 || body.contains('$') || body.contains('*') {
        return false;
    }
    let Some((tag, _)) = body.split_once(',') else {
        return false;
    };
    if tag.len() != 5 || !tag.bytes().all(|b| b.is_ascii_uppercase()) {
        return false;
    }
    if !matches!(&tag[2..5], "GGA" | "RMC" | "VTG" | "HDT") {
        return false;
    }
    let Ok(expected) = u8::from_str_radix(hex, 16) else {
        return false;
    };
    let actual = body.bytes().fold(0u8, |acc, b| acc ^ b);
    actual == expected
}

/// Normalized onboard vehicle GNSS fix observation (`EvtGnssFix`, `0x0017`,
/// fixed 48 B C-ABI `struct mzd_evt_gnss_fix` + optional `0..=4` `TLV_NMEA_SENTENCE` TLVs).
///
/// Layer 1 absorbs hardware UART framing, `*XX` checksum validation, and 1024-week GPS rollover
/// unfolding below the API while staying 100% OS- and CarPlay-agnostic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GnssFixObservation {
    /// `CLOCK_MONOTONIC` milliseconds when this epoch completed on the host.
    pub observed_mono_ms: u64,
    /// Signed Unix epoch milliseconds (`1970-01-01T00:00:00Z`, 1024-week GPS rollover normalized).
    pub utc_ms: Option<i64>,
    /// Fix quality (`Invalid`, `Gps`, `Dgps`, `DeadReckoning`).
    pub fix_quality: GnssFixQuality,
    /// Number of satellites used in the fix (`0..=255`).
    pub satellites: u8,
    /// Latitude in `1e-7` degrees (`-900_000_000..=900_000_000`; North positive, South negative).
    pub lat_e7: Option<i32>,
    /// Longitude in `1e-7` degrees (`-1_800_000_000..=1_800_000_000`; East positive, West negative).
    pub lon_e7: Option<i32>,
    /// Altitude above mean sea level in millimeters.
    pub alt_mm: Option<i32>,
    /// Geoid separation in millimeters.
    pub geoid_sep_mm: Option<i32>,
    /// Ground speed in centimeters per second (`0.01 m/s`).
    pub speed_cm_s: Option<u32>,
    /// True course / heading over ground in millidegrees (`0..=360_000`).
    pub heading_mdeg: Option<u32>,
    /// Horizontal dilution of precision × 100 (e.g. `125` = `1.25`).
    pub hdop_e2: Option<u16>,
    /// Optional bounded (`<= 4`), checksum-verified ASCII NMEA-0183 sentences for this epoch
    /// (`$GPGGA`, `$GPRMC`, `$GPVTG`, `$GPHDT` without trailing `\r\n`).
    pub nmea_sentences: Vec<String>,
}

impl GnssFixObservation {
    /// Compute the wire `valid_mask` (`MZD_GNSS_VALID_*`) for all present fields.
    #[inline]
    pub const fn valid_mask(&self) -> u32 {
        let mut m = 0u32;
        if self.lat_e7.is_some() && self.lon_e7.is_some() {
            m |= GNSS_VALID_POS;
        }
        if self.alt_mm.is_some() {
            m |= GNSS_VALID_ALT;
        }
        if self.geoid_sep_mm.is_some() {
            m |= GNSS_VALID_GEOID;
        }
        if self.speed_cm_s.is_some() {
            m |= GNSS_VALID_SPEED;
        }
        if self.heading_mdeg.is_some() {
            m |= GNSS_VALID_HEADING;
        }
        if self.hdop_e2.is_some() {
            m |= GNSS_VALID_HDOP;
        }
        if self.utc_ms.is_some() {
            m |= GNSS_VALID_UTC;
        }
        m
    }

    /// Returns `true` when this observation represents a usable position fix.
    #[inline]
    pub const fn has_valid_fix(&self) -> bool {
        !matches!(self.fix_quality, GnssFixQuality::Invalid)
            && self.lat_e7.is_some()
            && self.lon_e7.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub address: String,
    pub name: String,
    pub connected: bool,
    pub connecting: bool,
}
