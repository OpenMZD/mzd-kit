// SPDX-License-Identifier: GPL-3.0-or-later
//! Keyless/driver, body lighting/wipers, and BCM vehicle-clock wire event types.

/// Presence bitmask bits for [`KeylessDriverEvent`] (`MZD_KEYLESS_VALID_*` in `sdk/include/mzd.h`).
pub const KEYLESS_VALID_STATUS: u32 = 1 << 0;
pub const KEYLESS_VALID_START_KEY: u32 = 1 << 1;
pub const KEYLESS_VALID_DSM_MEMORY: u32 = 1 << 2;

/// Keyless status flag bits for [`KeylessDriverEvent::key_flags`] (`MZD_KEY_FLAG_*`).
pub const KEY_FLAG_GREEN: u8 = 1 << 0;
pub const KEY_FLAG_BATTERY_LOW: u8 = 1 << 1;
pub const KEY_FLAG_NOT_FOUND: u8 = 1 << 2;
pub const KEY_FLAG_POWER_NOT_OFF: u8 = 1 << 3;
pub const KEY_FLAG_BUZZER: u8 = 1 << 4;
pub const KEY_FLAG_SYSTEM_CHECK: u8 = 1 << 5;

/// Sentinel for [`KeylessDriverEvent::engine_start_key`] before any `0x0176` frame is received.
pub const KEYLESS_START_KEY_UNSEEN: u16 = 0xFFFF;

/// Normalized SmartKey / keyless entry and driver start-key identity snapshot
/// (`EvtKeylessAndDriver`, `0x0019`, fixed 20 B C-ABI `struct mzd_evt_keyless_driver`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// - `KEYLESS_VALID_STATUS`: decoded from car-observed VIP `0x0105` (`KeyLessControl_Status`).
///   Note that `transmitter_no` (`0x0105 p[11]`) is a distinct CAN `0x274` bitfield from `0x0176`
///   `Eng_StartKey` and is unused by stock DriverID.
/// - `KEYLESS_VALID_START_KEY`: decoded from statically analyzed VIP `0x0176` (`Eng_StartKey`,
///   `0 = Unknown`, `1..=5 = Driver 1..=5`, values `> 5` clamped to `0`; `0xFFFF` = unseen).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeylessDriverEvent {
    pub valid_mask: u32,
    pub engine_start_key: u16,
    pub transmitter_no: u8,
    pub door_lock_state: u8,
    pub key_flags: u8,
    pub lamp_key_red: u8,
    pub escl_display: u8,
}

impl Default for KeylessDriverEvent {
    fn default() -> Self {
        Self {
            valid_mask: 0,
            engine_start_key: KEYLESS_START_KEY_UNSEEN,
            transmitter_no: 0,
            door_lock_state: 0,
            key_flags: 0,
            lamp_key_red: 0,
            escl_display: 0,
        }
    }
}

impl KeylessDriverEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    /// Validated driver slot (`1..=5`) from `0x0176` (`Eng_StartKey`), returning `None` when
    /// unseen (`KEYLESS_VALID_START_KEY` clear or `0xFFFF`), `0` (`Unknown`), or out of range.
    #[inline]
    pub const fn driver_id(&self) -> Option<u8> {
        if (self.valid_mask & KEYLESS_VALID_START_KEY) != 0
            && self.engine_start_key >= 1
            && self.engine_start_key <= 5
        {
            Some(self.engine_start_key as u8)
        } else {
            None
        }
    }

    /// True when `0x0105` (`Key_Green_Cntrl`) indicates the SmartKey is ready to start.
    #[inline]
    pub const fn is_key_green(&self) -> bool {
        (self.valid_mask & KEYLESS_VALID_STATUS) != 0 && (self.key_flags & KEY_FLAG_GREEN) != 0
    }

    /// True when `0x0105` (`Key_Battery_Low`) indicates low key-fob battery.
    #[inline]
    pub const fn is_key_battery_low(&self) -> bool {
        (self.valid_mask & KEYLESS_VALID_STATUS) != 0
            && (self.key_flags & KEY_FLAG_BATTERY_LOW) != 0
    }

    /// True when `0x0105` (`Key_Not_Found`) indicates the SmartKey fob is absent from the cabin.
    #[inline]
    pub const fn is_key_not_found(&self) -> bool {
        (self.valid_mask & KEYLESS_VALID_STATUS) != 0 && (self.key_flags & KEY_FLAG_NOT_FOUND) != 0
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without wiping unrelated fields.
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & KEYLESS_VALID_STATUS) != 0 {
            self.transmitter_no = delta.transmitter_no;
            self.door_lock_state = delta.door_lock_state;
            self.key_flags = delta.key_flags;
            self.lamp_key_red = delta.lamp_key_red;
            self.escl_display = delta.escl_display;
        }
        if (m & KEYLESS_VALID_START_KEY) != 0 {
            self.engine_start_key = if delta.engine_start_key <= 5 {
                delta.engine_start_key
            } else {
                0
            };
        }
        self.valid_mask |= m;
    }
}

/// Presence bitmask bits for [`BodyLightingWipersEvent`] (`MZD_BODY_VALID_*` in `sdk/include/mzd.h`).
pub const BODY_VALID_DOORS: u32 = 1 << 0;
pub const BODY_VALID_LIGHTS_WIPERS: u32 = 1 << 1;
pub const BODY_VALID_STOP_HAZARD: u32 = 1 << 2;
pub const BODY_VALID_FBCM: u32 = 1 << 3;

/// Four cabin door ajar bits for [`BodyLightingWipersEvent::doors_ajar_mask`] (`MZD_DOOR_AJAR_*`).
///
/// Gen-1 Mazda VIP (`0x0122`) reports only the 4 cabin doors (driver, passenger, rear-left,
/// rear-right); trunk/liftgate and hood ajar are not exposed on Gen-1 VIP.
pub const DOOR_AJAR_DRIVER: u8 = 1 << 0;
pub const DOOR_AJAR_PASSENGER: u8 = 1 << 1;
pub const DOOR_AJAR_REAR_LEFT: u8 = 1 << 2;
pub const DOOR_AJAR_REAR_RIGHT: u8 = 1 << 3;

/// Turn signal, hazard, and ESS bits for [`BodyLightingWipersEvent::turn_hazard_mask`].
pub const TURN_HAZARD_LEFT: u8 = 1 << 0;
pub const TURN_HAZARD_RIGHT: u8 = 1 << 1;
pub const TURN_HAZARD_HAZARD: u8 = 1 << 2;
pub const TURN_HAZARD_ESS: u8 = 1 << 3;

/// Exterior lamp bits for [`BodyLightingWipersEvent::exterior_lamp_mask`].
pub const EXT_LAMP_PARK: u8 = 1 << 0;
pub const EXT_LAMP_HIGH_BEAM: u8 = 1 << 1;
pub const EXT_LAMP_FRONT_FOG: u8 = 1 << 2;
pub const EXT_LAMP_REAR_FOG: u8 = 1 << 3;
pub const EXT_LAMP_STOP: u8 = 1 << 4;
pub const EXT_LAMP_HEADLIGHT_FAULT: u8 = 1 << 5;

/// Normalized cabin doors, exterior lighting, wipers, fluids, and oil-pressure snapshot
/// (`EvtBodyLightingWipers`, `0x001A`, fixed 24 B C-ABI `struct mzd_evt_body_lighting_wipers`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Decoded from car-observed VIP `0x0122` (4 cabin doors + rear fog; no trunk/hood ajar on Gen-1),
/// `0x0101` (turn indicators, ESS, high beam, headlights, fogs, park lamps, front wiper, RLS,
/// washer/brake fluid), `0x0120` (hazard + stop lamp), and `0x0162` (rear wiper, oil pressure
/// warning, headlight fault).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BodyLightingWipersEvent {
    pub valid_mask: u32,
    pub doors_ajar_mask: u8,
    pub turn_hazard_mask: u8,
    pub exterior_lamp_mask: u8,
    pub headlight_mode: u8,
    pub rls_headlight_req: u8,
    pub front_wiper_state: u8,
    pub rls_wiper_req: u8,
    pub rear_wiper_active: u8,
    pub washer_fluid_level: u8,
    pub brake_fluid_level: u8,
    pub oil_pressure_warn: u8,
}

impl BodyLightingWipersEvent {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.valid_mask == 0
    }

    #[inline]
    pub const fn any_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0 && (self.doors_ajar_mask & 0x0F) != 0
    }

    #[inline]
    pub const fn driver_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0 && (self.doors_ajar_mask & DOOR_AJAR_DRIVER) != 0
    }

    #[inline]
    pub const fn passenger_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0
            && (self.doors_ajar_mask & DOOR_AJAR_PASSENGER) != 0
    }

    #[inline]
    pub const fn rear_left_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0
            && (self.doors_ajar_mask & DOOR_AJAR_REAR_LEFT) != 0
    }

    #[inline]
    pub const fn rear_right_door_ajar(&self) -> bool {
        (self.valid_mask & BODY_VALID_DOORS) != 0
            && (self.doors_ajar_mask & DOOR_AJAR_REAR_RIGHT) != 0
    }

    #[inline]
    pub const fn is_high_beam(&self) -> bool {
        (self.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0
            && (self.exterior_lamp_mask & EXT_LAMP_HIGH_BEAM) != 0
    }

    #[inline]
    pub const fn is_hazard_active(&self) -> bool {
        (self.valid_mask & BODY_VALID_STOP_HAZARD) != 0
            && (self.turn_hazard_mask & TURN_HAZARD_HAZARD) != 0
    }

    #[inline]
    pub const fn is_brake_lamp_on(&self) -> bool {
        (self.valid_mask & BODY_VALID_STOP_HAZARD) != 0
            && (self.exterior_lamp_mask & EXT_LAMP_STOP) != 0
    }

    #[inline]
    pub const fn is_front_wiper_active(&self) -> bool {
        (self.valid_mask & BODY_VALID_LIGHTS_WIPERS) != 0 && self.front_wiper_state != 0
    }

    /// Merge all fields covered by `delta.valid_mask` into `self` without clobbering unrelated
    /// source groups (e.g., `0x0120` hazard/stop lamp never wipes `0x0101` turn/fog lamps).
    pub fn merge_from(&mut self, delta: &Self) {
        let m = delta.valid_mask;
        if m == 0 {
            return;
        }
        if (m & BODY_VALID_DOORS) != 0 {
            self.doors_ajar_mask = delta.doors_ajar_mask & 0x0F;
            if (m & BODY_VALID_LIGHTS_WIPERS) == 0
                && (self.valid_mask & BODY_VALID_LIGHTS_WIPERS) == 0
            {
                self.exterior_lamp_mask = (self.exterior_lamp_mask & !EXT_LAMP_REAR_FOG)
                    | (delta.exterior_lamp_mask & EXT_LAMP_REAR_FOG);
            }
        }
        if (m & BODY_VALID_LIGHTS_WIPERS) != 0 {
            let th_bits = TURN_HAZARD_LEFT | TURN_HAZARD_RIGHT | TURN_HAZARD_ESS;
            self.turn_hazard_mask =
                (self.turn_hazard_mask & !th_bits) | (delta.turn_hazard_mask & th_bits);
            let lamp_bits =
                EXT_LAMP_PARK | EXT_LAMP_HIGH_BEAM | EXT_LAMP_FRONT_FOG | EXT_LAMP_REAR_FOG;
            self.exterior_lamp_mask =
                (self.exterior_lamp_mask & !lamp_bits) | (delta.exterior_lamp_mask & lamp_bits);
            self.headlight_mode = delta.headlight_mode;
            self.rls_headlight_req = delta.rls_headlight_req;
            self.front_wiper_state = delta.front_wiper_state;
            self.rls_wiper_req = delta.rls_wiper_req;
            self.washer_fluid_level = delta.washer_fluid_level;
            self.brake_fluid_level = delta.brake_fluid_level;
        }
        if (m & BODY_VALID_STOP_HAZARD) != 0 {
            self.turn_hazard_mask = (self.turn_hazard_mask & !TURN_HAZARD_HAZARD)
                | (delta.turn_hazard_mask & TURN_HAZARD_HAZARD);
            self.exterior_lamp_mask = (self.exterior_lamp_mask & !EXT_LAMP_STOP)
                | (delta.exterior_lamp_mask & EXT_LAMP_STOP);
        }
        if (m & BODY_VALID_FBCM) != 0 {
            self.exterior_lamp_mask = (self.exterior_lamp_mask & !EXT_LAMP_HEADLIGHT_FAULT)
                | (delta.exterior_lamp_mask & EXT_LAMP_HEADLIGHT_FAULT);
            self.rear_wiper_active = delta.rear_wiper_active;
            self.oil_pressure_warn = delta.oil_pressure_warn;
        }
        self.valid_mask |= m;
    }
}

/// Presence flag bits for [`VehicleClockEvent::flags`] (`MZD_VEHICLE_CLOCK_FLAG_*` in `sdk/include/mzd.h`).
pub const VEHICLE_CLOCK_FLAG_HAS_GRT: u8 = 1 << 0;
pub const VEHICLE_CLOCK_FLAG_HAS_IG_TIMER: u8 = 1 << 1;
pub const VEHICLE_CLOCK_FLAG_HAS_POWER_MODE: u8 = 1 << 2;

/// Signal-Not-Available (SNA) wire sentinels for [`VehicleClockEvent`] fields.
pub const VEHICLE_CLOCK_GRT_SNA: u32 = u32::MAX;
pub const VEHICLE_CLOCK_IG_TIMER_SNA: u16 = u16::MAX;
pub const VEHICLE_CLOCK_POWER_MODE_SNA: u8 = u8::MAX;

const VEHICLE_CLOCK_KNOWN_FLAGS: u8 = VEHICLE_CLOCK_FLAG_HAS_GRT
    | VEHICLE_CLOCK_FLAG_HAS_IG_TIMER
    | VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;

/// Normalized Mazda BCM continuous clock and ignition-on runtime snapshot (`EvtVehicleClock`,
/// `0x0025`, fixed 16 B C-ABI `struct mzd_evt_vehicle_clock`).
///
/// Delivered strictly to clients that opt in via `CmdGuestReady { caps }` with
/// [`GUEST_CAP_EXTENDED_TELEMETRY`] set.
///
/// Signals, not decisions: Layer 1 (`mzdd`) publishes raw BCM monotonic counters (`0x0123 0xC000`
/// `GlobalRealTime` in `0.1 s` deciseconds + `pwMdeExtern_D_Actl`, and `0x0123 0xBF00` `ig_OnTimer`
/// in `1 s` ticks) rate-limited during steady monotonic ticking while emitting immediately on first
/// observation, power-mode transitions, or counter discontinuities. Guests may pair
/// `global_real_time_ds` with [`crate::time_helper::GlobalRealTimeAnchor`] to reconstruct `~0.1 s`
/// UTC offline on cold boot before GNSS or CarPlay connects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VehicleClockEvent {
    /// Monotonic milliseconds (`mzdd` / `state.shm.monotonic_ms` clock domain) when the anchored
    /// `0x0123 0xC000` `GlobalRealTime` (or initial `0xBF00` before `0xC000` arrives) was observed.
    pub observed_mono_ms: u64,
    /// `0x0123 0xC000` BCM `GlobalRealTime` counter in `0.1 s` deciseconds (`u32`, ~13.619-year
    /// period). Valid strictly when `flags & VEHICLE_CLOCK_FLAG_HAS_GRT != 0` and `!= u32::MAX`.
    pub global_real_time_ds: u32,
    /// `0x0123 0xBF00` ignition-on runtime timer in `1 s` ticks (`u16`). Valid strictly when
    /// `flags & VEHICLE_CLOCK_FLAG_HAS_IG_TIMER != 0` and `!= u16::MAX`.
    pub ig_on_timer_s: u16,
    /// Presence bitmask (`VEHICLE_CLOCK_FLAG_*`).
    pub flags: u8,
    /// `0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl` raw BCM power mode (e.g. `6` = IG-ON/engine off,
    /// `7` = engine running). Valid strictly when `flags & VEHICLE_CLOCK_FLAG_HAS_POWER_MODE != 0`
    /// and `!= 0xFF`.
    pub power_mode_raw: u8,
}

impl VehicleClockEvent {
    /// Returns `true` when no known presence flags are set.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        (self.flags & VEHICLE_CLOCK_KNOWN_FLAGS) == 0
    }

    /// Validated `0x0123 0xC000` `GlobalRealTime` in `0.1 s` deciseconds (rejects `u32::MAX` SNA).
    #[inline]
    pub const fn global_real_time_ds(&self) -> Option<u32> {
        if (self.flags & VEHICLE_CLOCK_FLAG_HAS_GRT) != 0
            && self.global_real_time_ds != VEHICLE_CLOCK_GRT_SNA
        {
            Some(self.global_real_time_ds)
        } else {
            None
        }
    }

    /// Validated `0x0123 0xBF00` ignition-on timer in whole seconds (rejects `u16::MAX` SNA).
    #[inline]
    pub const fn ig_on_timer_s(&self) -> Option<u16> {
        if (self.flags & VEHICLE_CLOCK_FLAG_HAS_IG_TIMER) != 0
            && self.ig_on_timer_s != VEHICLE_CLOCK_IG_TIMER_SNA
        {
            Some(self.ig_on_timer_s)
        } else {
            None
        }
    }

    /// Validated `0x0123 0xC000 p[6]` `pwMdeExtern_D_Actl` power-mode byte (rejects `0xFF` SNA).
    #[inline]
    pub const fn power_mode_raw(&self) -> Option<u8> {
        if (self.flags & VEHICLE_CLOCK_FLAG_HAS_POWER_MODE) != 0
            && self.power_mode_raw != VEHICLE_CLOCK_POWER_MODE_SNA
        {
            Some(self.power_mode_raw)
        } else {
            None
        }
    }

    /// Merge a partial vehicle-clock delta (`0xC000` or `0xBF00`), rejecting SNA sentinels.
    ///
    /// Preserves `observed_mono_ms` anchored to the latest valid `global_real_time_ds` once `GRT`
    /// has been observed, so interleaved `0xBF00` (`ig_on_timer_s`) frames never introduce phase
    /// skew into `GlobalRealTimeAnchor` UTC projection.
    pub fn merge_from(&mut self, delta: &Self) {
        let mut updated_grt = false;
        let mut updated_other = false;
        if let Some(grt) = delta.global_real_time_ds() {
            self.global_real_time_ds = grt;
            self.flags |= VEHICLE_CLOCK_FLAG_HAS_GRT;
            updated_grt = true;
        }
        if let Some(ig_s) = delta.ig_on_timer_s() {
            self.ig_on_timer_s = ig_s;
            self.flags |= VEHICLE_CLOCK_FLAG_HAS_IG_TIMER;
            updated_other = true;
        }
        if let Some(pm) = delta.power_mode_raw() {
            self.power_mode_raw = pm;
            self.flags |= VEHICLE_CLOCK_FLAG_HAS_POWER_MODE;
            updated_other = true;
        }
        if updated_grt || (updated_other && (self.flags & VEHICLE_CLOCK_FLAG_HAS_GRT) == 0) {
            self.observed_mono_ms = delta.observed_mono_ms;
        }
    }
}
