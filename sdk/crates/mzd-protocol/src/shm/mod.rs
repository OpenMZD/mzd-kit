// SPDX-License-Identifier: GPL-3.0-or-later
//! `/run/mzd/state.shm`: 64-byte `MZDS` atomic seqlock snapshot (`< 50 ns` zero-syscall read).
//!
//! Layout is byte-for-byte identical to `struct mzd_state_shm` in `sdk/include/mzd.h` with
//! zero implicit padding on 32-bit ARMv7 AAPCS and 64-bit ARM64/x86_64.

mod io;
#[cfg(test)]
mod tests;

pub use io::{StateShmReader, StateShmWriter};

use std::mem::{align_of, offset_of, size_of};

pub const MZD_STATE_MAGIC: [u8; 4] = *b"MZDS";
pub const MZD_STATE_VERSION: u16 = 1;
pub const MZD_STATE_SIZE: u16 = 64;

/// Bitmask constants for [`StateSnapshot::flags`].
pub struct MzdFlags;

impl MzdFlags {
    pub const REVERSE_GPIO: u32 = 1 << 0;
    pub const REVERSE_VIP: u32 = 1 << 1;
    pub const REVERSE_ACTIVE: u32 = 1 << 2;
    pub const ACC_ON: u32 = 1 << 3;
    pub const STEALTH_DARK: u32 = 1 << 4;
    pub const NIGHT_MODE: u32 = 1 << 5;
    pub const SCREEN_OFF: u32 = 1 << 6;
    pub const MUTED: u32 = 1 << 7;
    pub const BOSE_AMP: u32 = 1 << 8;
    pub const DRM_FAILOVER: u32 = 1 << 9;
    pub const PREWAKE_ACTIVE: u32 = 1 << 10;
    pub const QUIESCING: u32 = 1 << 11;
    pub const HAL_READY: u32 = 1 << 12;
    pub const PARKING_BRAKE: u32 = 1 << 13;
    pub const DUCKED: u32 = 1 << 14;
    pub const CAMERA_LOCKED: u32 = 1 << 15;
    /// Active Guest sent `CmdGuestReady` and `/run/mzd/healthy` is armed.
    pub const GUEST_READY: u32 = 1 << 16;
    /// Bluetooth pairing window is active (radio coex forced to `bt_coex_state=1`).
    pub const BT_PAIRING_ACTIVE: u32 = 1 << 17;
    /// Crash-loop recovery banner is displayed via `mzdd` DRM failover.
    pub const CRASH_RECOVERY: u32 = 1 << 18;
    /// Layer 1 is currently asserting hardware `POWER_HOLD` (`0x0043`).
    pub const POWER_HOLD_ACTIVE: u32 = 1 << 19;
    /// `battery_mv` was observed within `BATTERY_FRESH_TTL_MS` (valid & fresh).
    pub const BATTERY_FRESH: u32 = 1 << 20;
    /// Booted in Live-USB `Try` mode (`mzd_boot.live_usb=1` in `/proc/cmdline`).
    pub const LIVE_USB: u32 = 1 << 21;
    /// `display_power_mode` (byte `40`) carries an authoritative Layer-1 [`crate::DisplayPowerMode`].
    pub const HAS_DISPLAY_POWER_MODE: u32 = 1 << 22;
    /// `AUDIO_OUTPUT_READY` (bit `24`) carries an authoritative Layer-1 external TAU/speaker readiness signal.
    pub const HAS_AUDIO_OUTPUT_READY: u32 = 1 << 23;
    /// External vehicle audio output (TAU/speakers) is online and ready for playback
    /// (authoritative iff `HAS_AUDIO_OUTPUT_READY` is set).
    pub const AUDIO_OUTPUT_READY: u32 = 1 << 24;
    /// `CmdSetMediaSource` chose the car's FM/AM tuner. Without any `MEDIA_SOURCE_*` bit it is the
    /// Guest's own media.
    pub const MEDIA_SOURCE_TUNER: u32 = 1 << 26;
    /// `CmdSetMediaSource` chose the disc in the car's CD drive.
    pub const MEDIA_SOURCE_DISC: u32 = 1 << 27;
    /// `CmdSetMediaSource` chose the car's AUX jack.
    pub const MEDIA_SOURCE_AUX: u32 = 1 << 28;
    /// Something is plugged into the AUX jack.
    pub const AUX_CONNECTED: u32 = 1 << 25;
}

/// Exact 64-byte shared-memory C-ABI layout (`struct mzd_state_shm`).
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MzdStateShm {
    pub magic: [u8; 4],
    pub version: u16,
    pub size_bytes: u16,
    pub seq: u32,
    pub flags: u32,
    pub mono_ms: u64,
    pub battery_mv: u16,
    pub speed_kph_x10: u16,
    pub steering_deg_x10: i16,
    pub backlight_pct: u8,
    pub scrim_alpha: u8,
    pub volume: u8,
    pub max_volume: u8,
    pub active_stream: u8,
    pub gear: u8,
    pub ignition: u8,
    pub camera_sig_state: u8,
    pub boot_phase: u8,
    pub power_phase: u8,
    pub display_power_mode: u8,
    pub _reserved: [u8; 23],
}

// Compile-time ABI proofs matching `sdk/include/mzd.h` byte-for-byte.
const _: () = {
    assert!(size_of::<MzdStateShm>() == 64);
    assert!(align_of::<MzdStateShm>() == 64);
    assert!(offset_of!(MzdStateShm, magic) == 0);
    assert!(offset_of!(MzdStateShm, version) == 4);
    assert!(offset_of!(MzdStateShm, size_bytes) == 6);
    assert!(offset_of!(MzdStateShm, seq) == 8);
    assert!(offset_of!(MzdStateShm, flags) == 12);
    assert!(offset_of!(MzdStateShm, mono_ms) == 16);
    assert!(offset_of!(MzdStateShm, battery_mv) == 24);
    assert!(offset_of!(MzdStateShm, speed_kph_x10) == 26);
    assert!(offset_of!(MzdStateShm, steering_deg_x10) == 28);
    assert!(offset_of!(MzdStateShm, backlight_pct) == 30);
    assert!(offset_of!(MzdStateShm, scrim_alpha) == 31);
    assert!(offset_of!(MzdStateShm, volume) == 32);
    assert!(offset_of!(MzdStateShm, max_volume) == 33);
    assert!(offset_of!(MzdStateShm, active_stream) == 34);
    assert!(offset_of!(MzdStateShm, gear) == 35);
    assert!(offset_of!(MzdStateShm, ignition) == 36);
    assert!(offset_of!(MzdStateShm, camera_sig_state) == 37);
    assert!(offset_of!(MzdStateShm, boot_phase) == 38);
    assert!(offset_of!(MzdStateShm, power_phase) == 39);
    assert!(offset_of!(MzdStateShm, display_power_mode) == 40);
    assert!(offset_of!(MzdStateShm, _reserved) == 41);
};

impl Default for MzdStateShm {
    fn default() -> Self {
        Self {
            magic: MZD_STATE_MAGIC,
            version: MZD_STATE_VERSION,
            size_bytes: MZD_STATE_SIZE,
            seq: 0,
            flags: 0,
            mono_ms: 0,
            battery_mv: 0,
            speed_kph_x10: 0,
            steering_deg_x10: 0,
            backlight_pct: 0,
            scrim_alpha: 0,
            volume: 0,
            max_volume: crate::AMP_MAX_VOLUME_STANDARD,
            active_stream: 0,
            gear: 0,
            ignition: 0,
            camera_sig_state: 0,
            boot_phase: 0,
            power_phase: 0,
            display_power_mode: 0,
            _reserved: [0; 23],
        }
    }
}

/// Safe owned snapshot read atomically from `/run/mzd/state.shm`.
pub type StateSnapshot = MzdStateShm;

impl MzdStateShm {
    #[inline]
    pub fn is_valid_header(&self) -> bool {
        self.magic == MZD_STATE_MAGIC
            && self.version == MZD_STATE_VERSION
            && self.size_bytes == MZD_STATE_SIZE
    }

    #[inline]
    pub fn has_flag(&self, bit: u32) -> bool {
        (self.flags & bit) != 0
    }

    #[inline]
    pub fn is_reverse(&self) -> bool {
        self.has_flag(MzdFlags::REVERSE_ACTIVE)
    }

    #[inline]
    pub fn is_drm_failover(&self) -> bool {
        self.has_flag(MzdFlags::DRM_FAILOVER)
    }

    #[inline]
    pub fn is_hal_ready(&self) -> bool {
        self.has_flag(MzdFlags::HAL_READY)
    }

    #[inline]
    pub fn is_acc_on(&self) -> bool {
        self.has_flag(MzdFlags::ACC_ON)
    }

    #[inline]
    pub fn is_night_mode(&self) -> bool {
        self.has_flag(MzdFlags::NIGHT_MODE)
    }

    #[inline]
    pub fn is_muted(&self) -> bool {
        self.has_flag(MzdFlags::MUTED)
    }

    #[inline]
    pub fn is_bose_amp(&self) -> bool {
        self.has_flag(MzdFlags::BOSE_AMP)
    }

    #[inline]
    pub fn is_guest_ready(&self) -> bool {
        self.has_flag(MzdFlags::GUEST_READY)
    }

    #[inline]
    pub fn is_bt_pairing_active(&self) -> bool {
        self.has_flag(MzdFlags::BT_PAIRING_ACTIVE)
    }

    #[inline]
    pub fn is_crash_recovery(&self) -> bool {
        self.has_flag(MzdFlags::CRASH_RECOVERY)
    }

    #[inline]
    pub fn is_power_hold_active(&self) -> bool {
        self.has_flag(MzdFlags::POWER_HOLD_ACTIVE)
    }

    #[inline]
    pub fn is_battery_fresh(&self) -> bool {
        self.has_flag(MzdFlags::BATTERY_FRESH)
    }

    #[inline]
    pub fn is_live_usb(&self) -> bool {
        self.has_flag(MzdFlags::LIVE_USB)
    }

    /// Authoritative normalized Layer-1 [`crate::DisplayPowerMode`], automatically falling back to
    /// legacy power-flag derivation when reading a snapshot written by an older daemon without
    /// [`MzdFlags::HAS_DISPLAY_POWER_MODE`].
    #[inline]
    pub fn display_power_mode(&self) -> crate::DisplayPowerMode {
        if self.has_flag(MzdFlags::HAS_DISPLAY_POWER_MODE) {
            if let Ok(mode) = crate::DisplayPowerMode::try_from(self.display_power_mode) {
                return mode;
            }
        }
        let phase = crate::PowerPhase::try_from(self.power_phase).unwrap_or_default();
        crate::DisplayPowerMode::derive_from_power_fields(
            self.has_flag(MzdFlags::STEALTH_DARK),
            self.has_flag(MzdFlags::QUIESCING),
            phase,
        )
    }

    #[inline]
    pub fn is_display_awake(&self) -> bool {
        self.display_power_mode().is_awake()
    }

    #[inline]
    pub fn is_media_source_tuner(&self) -> bool {
        self.has_flag(MzdFlags::MEDIA_SOURCE_TUNER)
    }

    #[inline]
    pub fn is_media_source_disc(&self) -> bool {
        self.has_flag(MzdFlags::MEDIA_SOURCE_DISC)
    }

    #[inline]
    pub fn is_media_source_aux(&self) -> bool {
        self.has_flag(MzdFlags::MEDIA_SOURCE_AUX)
    }

    #[inline]
    pub fn is_aux_connected(&self) -> bool {
        self.has_flag(MzdFlags::AUX_CONNECTED)
    }

    /// Returns `true` when external vehicle audio output (TAU / speakers) is online and ready.
    /// Automatically falls back to [`Self::is_display_awake`] when reading a snapshot written by
    /// an older daemon that did not set [`MzdFlags::HAS_AUDIO_OUTPUT_READY`].
    #[inline]
    pub fn is_audio_output_ready(&self) -> bool {
        if self.has_flag(MzdFlags::HAS_AUDIO_OUTPUT_READY) {
            self.has_flag(MzdFlags::AUDIO_OUTPUT_READY)
        } else {
            self.is_display_awake()
        }
    }

    #[inline]
    pub fn speed_kph(&self) -> f32 {
        f32::from(self.speed_kph_x10) * 0.1
    }

    #[inline]
    pub fn steering_deg(&self) -> f32 {
        f32::from(self.steering_deg_x10) * 0.1
    }

    #[inline]
    pub fn battery_mv_opt(&self) -> Option<u16> {
        (self.battery_mv > 0 && self.battery_mv <= crate::MAX_PLAUSIBLE_BATTERY_MV)
            .then_some(self.battery_mv)
    }

    /// Encode this snapshot into 16 native-endian `u32` words for UB-free atomic transport.
    #[inline]
    pub fn to_words(&self) -> [u32; 16] {
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `MzdStateShm` is `#[repr(C, align(64))]`, exactly 64 bytes with zero
            // implicit padding (proven by compile-time `size_of` + `offset_of!` assertions above),
            // and every field is a primitive integer/byte array valid for any bit pattern.
            // On little-endian targets its in-memory representation equals `[u32; 16]` verbatim.
            unsafe { std::mem::transmute::<Self, [u32; 16]>(*self) }
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut bytes = [0u8; 64];
            bytes[0..4].copy_from_slice(&self.magic);
            bytes[4..6].copy_from_slice(&self.version.to_le_bytes());
            bytes[6..8].copy_from_slice(&self.size_bytes.to_le_bytes());
            bytes[8..12].copy_from_slice(&self.seq.to_le_bytes());
            bytes[12..16].copy_from_slice(&self.flags.to_le_bytes());
            bytes[16..24].copy_from_slice(&self.mono_ms.to_le_bytes());
            bytes[24..26].copy_from_slice(&self.battery_mv.to_le_bytes());
            bytes[26..28].copy_from_slice(&self.speed_kph_x10.to_le_bytes());
            bytes[28..30].copy_from_slice(&self.steering_deg_x10.to_le_bytes());
            bytes[30] = self.backlight_pct;
            bytes[31] = self.scrim_alpha;
            bytes[32] = self.volume;
            bytes[33] = self.max_volume;
            bytes[34] = self.active_stream;
            bytes[35] = self.gear;
            bytes[36] = self.ignition;
            bytes[37] = self.camera_sig_state;
            bytes[38] = self.boot_phase;
            bytes[39] = self.power_phase;
            bytes[40] = self.display_power_mode;
            bytes[41..64].copy_from_slice(&self._reserved);
            let mut words = [0u32; 16];
            for (i, chunk) in bytes.chunks_exact(4).enumerate() {
                words[i] = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
            words
        }
    }

    /// Decode 16 native-endian `u32` words copied from shared memory with zero stack copies.
    #[inline]
    pub fn from_words(words: &[u32; 16]) -> Self {
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `MzdStateShm` is `#[repr(C, align(64))]`, exactly 64 bytes with zero
            // implicit padding (proven by compile-time `size_of` + `offset_of!` assertions above),
            // and every field accepts all bit patterns.
            unsafe { std::mem::transmute::<[u32; 16], Self>(*words) }
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut bytes = [0u8; 64];
            for (i, w) in words.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
            }
            let mut reserved = [0u8; 23];
            reserved.copy_from_slice(&bytes[41..64]);
            Self {
                magic: [bytes[0], bytes[1], bytes[2], bytes[3]],
                version: u16::from_le_bytes([bytes[4], bytes[5]]),
                size_bytes: u16::from_le_bytes([bytes[6], bytes[7]]),
                seq: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
                flags: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
                mono_ms: u64::from_le_bytes([
                    bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                    bytes[23],
                ]),
                battery_mv: u16::from_le_bytes([bytes[24], bytes[25]]),
                speed_kph_x10: u16::from_le_bytes([bytes[26], bytes[27]]),
                steering_deg_x10: i16::from_le_bytes([bytes[28], bytes[29]]),
                backlight_pct: bytes[30],
                scrim_alpha: bytes[31],
                volume: bytes[32],
                max_volume: bytes[33],
                active_stream: bytes[34],
                gear: bytes[35],
                ignition: bytes[36],
                camera_sig_state: bytes[37],
                boot_phase: bytes[38],
                power_phase: bytes[39],
                display_power_mode: bytes[40],
                _reserved: reserved,
            }
        }
    }
}
