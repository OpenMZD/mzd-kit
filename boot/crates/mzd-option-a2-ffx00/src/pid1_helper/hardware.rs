// SPDX-License-Identifier: GPL-3.0-or-later
//! Cross-platform Mazda Gen-1 board hardware protocol helpers: LVDS wake/brightness,
//! cpufreq selection, GPIO alias exports, and Renesas VIP SPI keepalive framing/state machine.

use crate::OptionA2Error;
use std::path::Path;

/// Strictly permitted VIP MCU SPI bus node (`ecspi2 @ 0x0200c000`). `spidev0.*` (SPI NOR) is
/// unconditionally rejected by [`validate_vip_spi_dev`].
pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
/// Renesas VIP SPI bus clock (`4 MHz`).
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
/// Renesas VIP SPI mode (`SPI_MODE_3`: `CPOL=1 | CPHA=1`).
pub const VIP_SPI_MODE: u8 = 3;
/// Renesas VIP SPI IRQ GPIO (`GPIO2_IO10`, falling-edge).
pub const VIP_IRQ_GPIO: u32 = 42;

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

/// Fixed Renesas VIP SPI full-duplex frame length (bytes).
pub const VIP_FRAME_LEN: usize = 20;

/// Renesas VIP SPI control frames (byte 19 is `0x00`, NOT checksummed).
pub const VIP_FRAME_IDLE: [u8; VIP_FRAME_LEN] = [0u8; VIP_FRAME_LEN];
pub const VIP_FRAME_ACK: [u8; VIP_FRAME_LEN] = [
    0xc1, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];
pub const VIP_FRAME_NACK: [u8; VIP_FRAME_LEN] = [
    0xc2, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// Verified Renesas VIP SPI keepalive MsgIDs (`10-bit` on RX, LE `u16` on wire).
pub const VIP_MSG_SYS_HELLO: u16 = 0x0002;
pub const VIP_MSG_HB_RESP: u16 = 0x0030;
pub const VIP_MSG_HB_REQ: u16 = 0x0031;
pub const VIP_MSG_POWER_HOLD: u16 = 0x0043;
pub const VIP_MSG_MAP_NORMAL_MODE: u16 = 0x0050;
pub const VIP_MSG_MAP_POWERDOWN_READY: u16 = 0x0051;
pub const VIP_MSG_ALL_BUTTONS_RELEASED: u16 = 0x008a;
pub const VIP_MSG_CMD_PUSH_ALT: u16 = 0x009e;
pub const VIP_MSG_CMD_PUSH: u16 = 0x00ab;
pub const VIP_MSG_SPI_COMM_READY: u16 = 0x0160;

/// Enforce that VIP keepalive ONLY ever opens `/dev/spidev1.0` (`ecspi2`), never `spidev0.*` (SPI NOR).
pub fn validate_vip_spi_dev(path: &str) -> Result<(), OptionA2Error> {
    if path != VIP_SPI_DEV {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-VIP SPI device `{path}` (only `{VIP_SPI_DEV}` is permitted; SPI NOR forbidden)"
        )));
    }
    Ok(())
}

/// 8-bit wrapping sum checksum over bytes `0..19` of a Renesas VIP SPI data frame.
pub fn vip_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Encode a 20-byte Renesas VIP SPI data frame (`[id_lo, id_hi, len, payload.., 0.., sum]`).
pub fn encode_vip_frame(msg_id: u16, payload: &[u8]) -> [u8; VIP_FRAME_LEN] {
    let mut frame = [0u8; VIP_FRAME_LEN];
    let id = msg_id.to_le_bytes();
    frame[0] = id[0];
    frame[1] = id[1];
    let len = payload.len().min(16);
    frame[2] = len as u8;
    frame[3..3 + len].copy_from_slice(&payload[..len]);
    frame[19] = vip_checksum(&frame[..19]);
    frame
}

/// Decoded 20-byte Renesas VIP SPI RX frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VipRxFrame {
    Idle,
    Ack,
    Nack,
    Data { msg_id: u16, len: u8 },
    BadChecksum,
}

/// Decode a 20-byte Renesas VIP SPI RX frame (matching `greenlight-hal-mazda-gen1::vip::decode_rx`).
pub fn decode_vip_rx(raw: &[u8; VIP_FRAME_LEN]) -> VipRxFrame {
    if raw[0] == 0x00 && raw[1] == 0x00 {
        return VipRxFrame::Idle;
    }
    if raw[0] == 0xc1 && raw[1] == 0x03 {
        return VipRxFrame::Ack;
    }
    if raw[0] == 0xc2 && raw[1] == 0x03 {
        return VipRxFrame::Nack;
    }
    if raw[19] != vip_checksum(&raw[..19]) {
        return VipRxFrame::BadChecksum;
    }
    let msg_id = u16::from_le_bytes([raw[0], raw[1]]) & 0x03ff;
    let len = raw[2].min(16);
    VipRxFrame::Data { msg_id, len }
}

/// Minimal, zero-dependency Renesas VIP SPI stop-and-wait keepalive state machine (`#56`).
#[derive(Debug, Default)]
pub struct VipLinkMini {
    tx_queue: std::collections::VecDeque<[u8; VIP_FRAME_LEN]>,
    in_flight: Option<[u8; VIP_FRAME_LEN]>,
    awaiting_ack: bool,
    send_count: u8,
    tx_ctrl_kind: u8, // 0=none, 1=ACK, 2=NACK
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub rx_nacks: u64,
    pub rx_bad_csum: u64,
    pub hb_queued: u64,
    pub transfers: u64,
    pub cs_change: u8,
    cs_fallback_done: bool,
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

    pub fn enqueue_frame(&mut self, frame: [u8; VIP_FRAME_LEN]) {
        if self.tx_queue.len() < 32 {
            self.tx_queue.push_back(frame);
        }
    }

    /// Queue the exact 6-frame Renesas VIP startup handshake (`0x0030` HB_RESP first!).
    pub fn enqueue_startup_handshake(&mut self) {
        self.enqueue_heartbeat();
        self.enqueue_frame(encode_vip_frame(VIP_MSG_POWER_HOLD, b"1"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_MAP_NORMAL_MODE, b"1"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_MAP_POWERDOWN_READY, b"0"));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_SYS_HELLO, &[]));
        self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
    }

    pub fn enqueue_heartbeat(&mut self) {
        self.enqueue_frame(encode_vip_frame(VIP_MSG_HB_RESP, &[]));
        self.hb_queued = self.hb_queued.saturating_add(1);
    }

    /// Select the next 20-byte TX frame and whether it is a data frame expecting ACK.
    pub fn next_tx_frame(&mut self) -> ([u8; VIP_FRAME_LEN], bool) {
        if self.tx_ctrl_kind == 1 {
            return (VIP_FRAME_ACK, false);
        }
        if self.tx_ctrl_kind == 2 {
            return (VIP_FRAME_NACK, false);
        }
        if !self.awaiting_ack {
            if self.in_flight.is_none()
                && let Some(frame) = self.tx_queue.pop_front()
            {
                self.in_flight = Some(frame);
                self.send_count = 0;
            }
            if let Some(frame) = self.in_flight {
                return (frame, true);
            }
        }
        (VIP_FRAME_IDLE, false)
    }

    /// Process a 20-byte RX frame from `SPI_IOC_MESSAGE(1)`, updating ACK/HB state and
    /// triggering automatic `cs_change = 0 -> 1` fallback if Stock `3.0.35` `spi_imx` produces
    /// zero ACKs/valid frames across the first 12 transfers.
    pub fn on_rx_frame(&mut self, raw: &[u8; VIP_FRAME_LEN], sent_data: bool) -> VipRxFrame {
        self.transfers = self.transfers.saturating_add(1);
        let decoded = decode_vip_rx(raw);
        let pop_in_flight = self.awaiting_ack
            && self.in_flight.is_some()
            && (matches!(decoded, VipRxFrame::Ack) || self.send_count > 1);

        match decoded {
            VipRxFrame::Idle => self.tx_ctrl_kind = 0,
            VipRxFrame::Ack => {
                self.rx_acks = self.rx_acks.saturating_add(1);
                self.tx_ctrl_kind = 0;
            }
            VipRxFrame::Nack => {
                self.rx_nacks = self.rx_nacks.saturating_add(1);
                self.tx_ctrl_kind = 0;
            }
            VipRxFrame::BadChecksum => {
                self.rx_bad_csum = self.rx_bad_csum.saturating_add(1);
                self.tx_ctrl_kind = 2;
            }
            VipRxFrame::Data { msg_id, len } => {
                self.rx_valid = self.rx_valid.saturating_add(1);
                self.tx_ctrl_kind = 1;
                if msg_id == VIP_MSG_HB_REQ {
                    self.enqueue_heartbeat();
                } else if msg_id == VIP_MSG_SYS_HELLO {
                    self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
                } else if msg_id == VIP_MSG_ALL_BUTTONS_RELEASED {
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
        }

        if sent_data {
            self.awaiting_ack = true;
            self.send_count = self.send_count.saturating_add(1);
        } else {
            self.awaiting_ack = false;
        }
        if pop_in_flight {
            self.in_flight = None;
            self.send_count = 0;
        }

        // Adaptive Stock 3.0.35 spi_imx fallback: if 12 transfers return 0 ACKs and 0 valid
        // frames under cs_change=0, flip to cs_change=1 (matching Stock vim_app) and re-handshake!
        if !self.cs_fallback_done && self.transfers >= 12 && self.rx_acks == 0 && self.rx_valid == 0
        {
            self.cs_fallback_done = true;
            self.cs_change = 1;
            self.in_flight = None;
            self.awaiting_ack = false;
            self.send_count = 0;
            self.tx_queue.clear();
            self.enqueue_startup_handshake();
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
