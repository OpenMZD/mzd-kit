// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform Mazda Gen-1 board hardware protocol helpers: LVDS wake/brightness,
//! cpufreq selection, GPIO alias exports, and Renesas VIP SPI keepalive framing/state machine.

use crate::OptionA2Error;
use std::path::Path;

/// Canonical Renesas VIP SPI protocol constants, frame codec, and stop-and-wait link owned by
/// `mzd-boot-kexec::vip`.
pub use mzd_boot_kexec::vip::{
    VIP_FRAME_ACK, VIP_FRAME_IDLE, VIP_FRAME_LEN, VIP_FRAME_NACK, VIP_IRQ_GPIO, VIP_MSG_HB_REQ,
    VIP_MSG_HB_RESP, VIP_MSG_MAP_NORMAL_MODE, VIP_MSG_MAP_POWERDOWN_READY, VIP_MSG_POWER_HOLD,
    VIP_MSG_SPI_COMM_READY, VIP_MSG_SYS_HELLO, VIP_SPI_DEV, VIP_SPI_MODE, VIP_SPI_SPEED_HZ,
    VipRxFrame, VipSpiLink, decode_vip_rx, encode_vip_frame, vip_checksum,
};

/// Single-source Mazda Gen-1 Stock `3.0.35` / Linux `7.x` board GPIO definitions, post-export
/// alias resolver, write-only LVDS wake/brightness codecs, Stock `74.00.324A` Day/Night PWM
/// curves, and VIP `0x00E0` / `0x0118` illumination tracker (all owned by
/// `mzd-boot-menu::hw_linux`).
pub use mzd_boot_menu::hw_linux::{
    HW_WDI_ALIASES, HW_WDI_DISABLE_ALIASES, HW_WDI_DISABLE_GPIO, HW_WDI_GPIO, LVDS_BRIGHTNESS_DAY,
    LVDS_BRIGHTNESS_DAY_MIN, LVDS_BRIGHTNESS_NIGHT_DEFAULT, LVDS_BRIGHTNESS_NIGHT_MAX,
    LVDS_BRIGHTNESS_NIGHT_MIN, LVDS_BRIGHTNESS_WAKE_SAFE, LVDS_DESER_AUTO_RESET_CMD,
    LVDS_DESER_HDCP_OFF_CMD, LVDS_GMSL_SETTLE_MS, LVDS_NORMAL_MODE_CMD, LVDS_PWRDWN_ALIASES,
    LVDS_PWRDWN_GPIO, LVDS_SER_HDCP_OFF_CMD, STOCK_DAY_CURVE, STOCK_NIGHT_CURVE,
    USB_HOST1_PWR_ALIASES, USB_HOST1_PWR_GPIO, USB_OTG_PWR_ALIASES, USB_OTG_PWR_GPIO,
    VIP_MSG_CAN_DAY_MODE, VIP_MSG_HEC_ILLUMINATION_STATUS, VipIlluminationState,
    compute_lvds_brightness_level, encode_lvds_brightness_cmd, find_exported_sysfs_gpio_dir,
    percent_to_stock_boot_pwm, set_lvds_pwrdwn_gpio, set_sysfs_gpio_output,
    set_sysfs_gpio_output_at,
};

/// Stock `3.0.35` pre-exported sysfs GPIO link name for `HW_WDI_GPIO` (`gpio84`).
pub const HW_WDI_ALIAS: &str = HW_WDI_ALIASES[0];
/// Stock `3.0.35` pre-exported sysfs GPIO link name for `HW_WDI_DISABLE_GPIO` (`gpio87`).
pub const HW_WDI_DISABLE_ALIAS: &str = HW_WDI_DISABLE_ALIASES[0];
/// Stock `3.0.35` USB Host1 hub VBUS enable alias (`gpio95`).
pub const USB_HOST1_PWR_ALIAS: &str = USB_HOST1_PWR_ALIASES[0];
/// Stock `3.0.35` USB OTG hub VBUS enable alias (`gpio111`).
pub const USB_OTG_PWR_ALIAS: &str = USB_OTG_PWR_ALIASES[0];
/// Primary Stock `3.0.35` sysfs GPIO link name created when `148` is written to
/// `/sys/class/gpio/export` (with a space; verified from `/jci/lvds/lvds_service`).
pub const LVDS_PWRDWN_ALIAS: &str = LVDS_PWRDWN_ALIASES[0];

/// Inter-frame delay between individual UART frames on `/dev/ttymxc0` (`230400 8E1`).
pub const LVDS_FRAME_GAP_MS: u64 = 10;
/// Retry delay between Pass 1 and Pass 2 of the HDCP-off wake sequence (matches `mzd-boot`'s
/// silicon-proven `150 ms` retry so direct `mzd_boot.stock_pid1=1` Resume from warm Stock
/// `74.00.324A` (`HdcpModeStatus = 1`) never exhibits MAX9259 HDCP confetti snow).
pub const LVDS_WAKE_RETRY_DELAY_MS: u64 = 150;
/// Minimum `DO_LVDS_PWRDWN` (`gpio148` = MAX9259 `PWDNB`) LOW reset pulse duration (ms) used when
/// `wake_lvds_display_best_effort()` was not preceded by `blank_lvds_display_best_effort()`,
/// ensuring MAX9259 hardware-resets cleanly out of Stock `74.00.324A`'s latched HDCP cipher state.
pub const LVDS_PWRDWN_RESET_PULSE_MS: u64 = 30;
/// Number of complete 37-byte LVDS wake passes sent after `DO_LVDS_PWRDWN` release.
pub const LVDS_WAKE_PASSES: usize = 2;

/// Return `true` iff `wanted` appears as an exact whitespace-delimited token in
/// `/sys/devices/system/cpu/cpu0/cpufreq/scaling_available_governors`.
pub fn cpufreq_governor_supported(available_raw: &str, wanted: &str) -> bool {
    available_raw.split_whitespace().any(|tok| tok == wanted)
}

/// Best-effort configure i.MX6Q CPU frequency scaling under `cpufreq_dir` for full-clock Stage 2
/// rendering, SHA-256 verification, and RelFS backup/restore:
/// - Prefers the `performance` governor when supported (Linux 7 / generic kernels).
/// - On Stock `3.0.35` (`scaling_available_governors == "userspace"`), selects `userspace` and
///   writes `scaling_max_freq` (falling back to `cpuinfo_max_freq`) into `scaling_setspeed`.
/// - Returns a concise diagnostic status suffix logged after `GL_FLASH_HELPER_CPUFREQ: `.
pub fn configure_cpufreq_at(cpufreq_dir: &Path) -> String {
    let avail_path = cpufreq_dir.join("scaling_available_governors");
    let gov_path = cpufreq_dir.join("scaling_governor");
    let avail = std::fs::read_to_string(&avail_path).ok();

    if let Some(ref avail_str) = avail
        && !cpufreq_governor_supported(avail_str, "performance")
    {
        if !cpufreq_governor_supported(avail_str, "userspace") {
            return format!("none (unsupported; available={})", avail_str.trim());
        }
        // Stock 3.0.35 exposes only `userspace`; ensure it is active, then pin `scaling_setspeed`
        // to the highest advertised kHz (`scaling_max_freq`, fallback `cpuinfo_max_freq`).
        let cur_gov = std::fs::read_to_string(&gov_path).ok();
        if cur_gov.as_deref().map(str::trim) != Some("userspace")
            && let Err(e) = std::fs::write(&gov_path, b"userspace\n")
        {
            return format!("userspace warn=governor: {e}");
        }
        let max_khz = ["scaling_max_freq", "cpuinfo_max_freq"]
            .iter()
            .find_map(|name| {
                std::fs::read_to_string(cpufreq_dir.join(name))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .filter(|&khz| khz > 0)
            });
        let Some(khz) = max_khz else {
            return "userspace warn=max_freq unavailable".to_string();
        };
        let setspeed_path = cpufreq_dir.join("scaling_setspeed");
        return match std::fs::write(&setspeed_path, format!("{khz}\n")) {
            Ok(()) => format!("userspace (setspeed={khz} kHz)"),
            Err(e) => format!("userspace warn=setspeed({khz}): {e}"),
        };
    }

    match std::fs::write(&gov_path, b"performance\n") {
        Ok(()) => "performance".to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "none".to_string(),
        Err(e) => format!("warn={e}"),
    }
}

/// Execute the silicon-proven two-pass write-only MAX9259/MAX9260 LVDS HDCP-off + brightness
/// wake sequence (`100 ms` GMSL lock settle -> Pass 1 `37 B` -> `150 ms` retry delay -> Pass 2
/// `37 B`). Pure cross-platform helper so unit tests can assert exact bytes and timing.
pub fn run_lvds_wake_passes<W, S>(brightness: u16, mut write_frame: W, mut sleep_ms: S) -> bool
where
    W: FnMut(&[u8]) -> bool,
    S: FnMut(u64),
{
    let bright = encode_lvds_brightness_cmd(brightness);
    let frames: [&[u8]; 5] = [
        &LVDS_SER_HDCP_OFF_CMD,
        &LVDS_DESER_HDCP_OFF_CMD,
        &LVDS_DESER_AUTO_RESET_CMD,
        &LVDS_NORMAL_MODE_CMD,
        &bright,
    ];
    sleep_ms(LVDS_GMSL_SETTLE_MS);
    for pass in 0..LVDS_WAKE_PASSES {
        if pass > 0 {
            sleep_ms(LVDS_WAKE_RETRY_DELAY_MS);
        }
        for frame in frames {
            if !write_frame(frame) {
                return false;
            }
            sleep_ms(LVDS_FRAME_GAP_MS);
        }
    }
    true
}

/// Commander-knob OK press / release MsgIDs decoded alongside canonical `VipSpiLink` keepalive.
pub const VIP_MSG_ALL_BUTTONS_RELEASED: u16 = 0x008a;
pub const VIP_MSG_CMD_PUSH_ALT: u16 = 0x009e;
pub const VIP_MSG_CMD_PUSH: u16 = 0x00ab;

/// Enforce that VIP keepalive ONLY ever opens `/dev/spidev1.0` (`ecspi2`), never `spidev0.*` (SPI NOR).
pub fn validate_vip_spi_dev(path: &str) -> Result<(), OptionA2Error> {
    mzd_boot_kexec::vip::validate_vip_spi_dev(path).map_err(OptionA2Error::ForbiddenTarget)
}

/// PID-1 keepalive wrapper around canonical [`VipSpiLink`], adding Commander `OK` edge counting
/// (`0x009e`/`0x00ab`/`0x008a`) and live CAN/HEC illumination tracking (`0x00E0`/`0x0118`).
#[derive(Debug, Default)]
pub struct VipLinkMini {
    pub link: VipSpiLink,
    ok_held: bool,
    pub ok_presses: u64,
    pub illumination: VipIlluminationState,
}

impl VipLinkMini {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed_illumination(&mut self, state: VipIlluminationState) {
        self.illumination = state;
    }

    pub fn enqueue_startup_handshake(&mut self) {
        self.link.enqueue_startup_handshake();
    }

    pub fn enqueue_heartbeat(&mut self) {
        self.link.enqueue_heartbeat();
    }

    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        self.link.next_tx_frame()
    }

    pub fn on_rx_frame(&mut self, raw: &[u8; VIP_FRAME_LEN], sent_data: bool) -> VipRxFrame {
        let decoded = self.link.on_rx_frame(raw, sent_data);
        if let VipRxFrame::Data { msg_id, len } = decoded {
            if msg_id == VIP_MSG_ALL_BUTTONS_RELEASED {
                self.ok_held = false;
            } else if msg_id == VIP_MSG_CMD_PUSH || msg_id == VIP_MSG_CMD_PUSH_ALT {
                let pressed = if len > 0 { raw[3] != 0 } else { true };
                if pressed {
                    if !self.ok_held {
                        self.ok_held = true;
                        self.ok_presses = self.ok_presses.saturating_add(1);
                    }
                } else {
                    self.ok_held = false;
                }
            } else {
                let payload = &raw[3..3 + usize::from(len)];
                let _ = self.illumination.on_vip_msg(msg_id, payload);
            }
        }
        decoded
    }
}

/// Summary counters and latest VIP illumination state returned when `VipKeepaliveGuard` joins.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VipKeepaliveStats {
    pub transfers: u64,
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub rx_nacks: u64,
    pub hb_queued: u64,
    pub wdi_kicks: u64,
    pub cs_change: u8,
    pub illumination: VipIlluminationState,
    pub last_lvds_brightness: u16,
}
