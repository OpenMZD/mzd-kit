// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical Renesas VIP MCU SPI (`/dev/spidev1.0`) frame codec, stop-and-wait link state
//! machine, Linux `spidev` transport, and RAII `0x0030` + `DO_WDI` keepalive guard.
//!
//! Strictly permits ONLY `/dev/spidev1.0` (`ecspi2 @ 0x0200c000`); refuses `spidev0.*` (SPI-NOR).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Strictly permitted Renesas VIP MCU SPI bus (`ecspi2 @ 0x0200c000`).
pub const VIP_SPI_DEV: &str = "/dev/spidev1.0";
/// Renesas VIP SPI bus clock (`4 MHz`).
pub const VIP_SPI_SPEED_HZ: u32 = 4_000_000;
/// Renesas VIP SPI mode (`SPI_MODE_3`: `CPOL=1 | CPHA=1`).
pub const VIP_SPI_MODE: u8 = 3;
/// Fixed Renesas VIP SPI full-duplex frame length (bytes).
pub const VIP_FRAME_LEN: usize = 20;
/// Periodic `0x0030` heartbeat & `DO_WDI` keepalive interval (ms).
pub const VIP_HEARTBEAT_INTERVAL_MS: u64 = 400;
/// Minimum inter-frame delay (ms) between blind-polled VIP SPI transfers (`2 ms` DMA pacing).
pub const VIP_BLIND_POLL_INTER_FRAME_DELAY_MS: u64 = 2;
/// Renesas VIP SPI IRQ GPIO (`GPIO2_IO10`, active-LOW / falling-edge).
pub const VIP_IRQ_GPIO: u32 = 42;
/// Ordered `/sys/class/gpio/<name>` aliases for `VIP_IRQ_GPIO` (`gpio42`).
pub const VIP_IRQ_ALIASES: [&str; 3] = ["VIP Interrupt", "SPI Interrupt", "gpio42"];
/// Hardware watchdog interrupt output GPIO (`DO_WDI`, `gpio84`: `1 -> 300 us -> 0`).
pub const HW_WDI_GPIO: u32 = 84;
/// Ordered `/sys/class/gpio/<name>` aliases for `HW_WDI_GPIO` (`gpio84`).
pub const HW_WDI_ALIASES: [&str; 2] = ["Watchdog Interrupt", "gpio84"];
/// Hardware watchdog disable output GPIO (`DO_WDI_DISABLE`, `gpio87`).
pub const HW_WDI_DISABLE_GPIO: u32 = 87;
/// Ordered `/sys/class/gpio/<name>` aliases for `HW_WDI_DISABLE_GPIO` (`gpio87`).
pub const HW_WDI_DISABLE_ALIASES: [&str; 2] = ["Watchdog Disable", "gpio87"];

/// Find an already-exported sysfs GPIO directory under `sys_gpio_root`, checking each named
/// alias in order and falling back to numeric `gpio{gpio}`.
pub fn find_exported_sysfs_gpio_dir(
    sys_gpio_root: &Path,
    aliases: &[&str],
    gpio: u32,
) -> Option<PathBuf> {
    for alias in aliases {
        if alias.is_empty() {
            continue;
        }
        let dir = sys_gpio_root.join(alias);
        if dir.join("value").exists() {
            return Some(dir);
        }
    }
    let numeric = sys_gpio_root.join(format!("gpio{gpio}"));
    if numeric.join("value").exists() {
        return Some(numeric);
    }
    None
}

/// Write bytes to an existing non-symlink sysfs attribute (`O_WRONLY | O_NOFOLLOW | O_CLOEXEC`).
pub fn write_existing_sysfs_attr(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::fs::OpenOptions;
    use std::io::Write;
    let sym =
        std::fs::symlink_metadata(path).map_err(|e| format!("lstat {}: {e}", path.display()))?;
    if sym.file_type().is_symlink() {
        return Err(format!("refusing symlink {}", path.display()));
    }
    let mut opts = OpenOptions::new();
    opts.write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("open {} rw: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Pulse the external Mazda Gen-1 `DO_WDI` hardware watchdog (`gpio84` / `"Watchdog Interrupt"`):
/// ensures exported output direction and drives `1 -> 300 us -> 0`, failing loudly on errors.
pub fn kick_hw_wdi_at(sys_gpio_root: &Path) -> Result<(), String> {
    let dir = match find_exported_sysfs_gpio_dir(sys_gpio_root, &HW_WDI_ALIASES, HW_WDI_GPIO) {
        Some(d) => d,
        None => {
            let export_path = sys_gpio_root.join("export");
            let payload = format!("{HW_WDI_GPIO}\n");
            let _ = write_existing_sysfs_attr(&export_path, payload.as_bytes());
            find_exported_sysfs_gpio_dir(sys_gpio_root, &HW_WDI_ALIASES, HW_WDI_GPIO).ok_or_else(
                || {
                    format!(
                        "DO_WDI gpio{HW_WDI_GPIO} missing under {}",
                        sys_gpio_root.display()
                    )
                },
            )?
        }
    };
    let dir_attr = dir.join("direction");
    if dir_attr.exists() {
        let _ = write_existing_sysfs_attr(&dir_attr, b"out\n");
    }
    let val_path = dir.join("value");
    write_existing_sysfs_attr(&val_path, b"1\n")?;
    std::thread::sleep(std::time::Duration::from_micros(300));
    write_existing_sysfs_attr(&val_path, b"0\n")
}

/// Pre-opened sysfs GPIO input pin for `VIP_IRQ` (`gpio42`), reading via zero-alloc `pread`
/// (`FileExt::read_at` at offset 0) with zero `open()`/`close()` syscalls per SPI frame.
///
/// Degrades cleanly to `is_asserted() == false` (0 syscalls) when Stock `3.0.35` leaves `gpio42`
/// unexported, while honoring sibling `active_low` polarity if a named alias or Linux 7 sysfs
/// node is present.
#[cfg(unix)]
pub struct VipIrqPin {
    file: Option<std::fs::File>,
    asserted_byte: u8,
}

#[cfg(unix)]
impl VipIrqPin {
    /// Resolve (exporting once if needed), configure `direction = in`, and pre-open `value` under
    /// `sys_gpio_root`. Logs `MZD_BOOT_GPIO_IN_WARN` once if missing or unreadable.
    pub fn open_at(sys_gpio_root: &Path, gpio: u32, aliases: &[&str]) -> Self {
        Self::open_at_with_edge(sys_gpio_root, gpio, aliases, false)
    }

    /// Resolve `VIP_IRQ`, configure `direction = in` and assertion `edge` (`"falling"` when
    /// `active_low = 0`, `"rising"` when `active_low = 1`), and pre-open `value` under
    /// `sys_gpio_root` for `POLLPRI` edge wakeup. Fails over cleanly to blind-poll
    /// (`is_open() == false`) if `edge` is absent or unwritable (Zero-Brick Invariant #5).
    pub fn open_falling_edge_at(sys_gpio_root: &Path, gpio: u32, aliases: &[&str]) -> Self {
        Self::open_at_with_edge(sys_gpio_root, gpio, aliases, true)
    }

    fn open_at_with_edge(
        sys_gpio_root: &Path,
        gpio: u32,
        aliases: &[&str],
        falling_edge: bool,
    ) -> Self {
        let dir = match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
            Some(d) => d,
            None => {
                let payload = format!("{gpio}\n");
                let _ =
                    write_existing_sysfs_attr(&sys_gpio_root.join("export"), payload.as_bytes());
                match find_exported_sysfs_gpio_dir(sys_gpio_root, aliases, gpio) {
                    Some(d) => d,
                    None => {
                        eprintln!("MZD_BOOT_GPIO_IN_WARN: gpio{gpio} missing after export");
                        return Self {
                            file: None,
                            asserted_byte: b'0',
                        };
                    }
                }
            }
        };
        let dir_attr = dir.join("direction");
        if dir_attr.exists() {
            if let Err(e) = write_existing_sysfs_attr(&dir_attr, b"in\n") {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: {}: {e}", dir.display());
                if falling_edge
                    && !matches!(
                        std::fs::read_to_string(&dir_attr).as_deref().map(str::trim),
                        Ok("in")
                    )
                {
                    return Self {
                        file: None,
                        asserted_byte: b'0',
                    };
                }
            }
        }
        // Raw hardware `GPIO42` (`VIP_IRQ`) is active-LOW (`0` = asserted). If a boardfile alias
        // sets sysfs `active_low = 1`, the kernel inverts both `value` (`1` = asserted) and `edge`
        // (`"rising"` triggers on physical HIGH -> LOW assertion).
        let active_low = std::fs::read_to_string(dir.join("active_low"))
            .ok()
            .is_some_and(|s| s.trim() == "1");
        let asserted_byte = if active_low { b'1' } else { b'0' };
        if falling_edge {
            let edge_attr = dir.join("edge");
            let edge_val: &[u8] = if active_low {
                b"rising\n"
            } else {
                b"falling\n"
            };
            if let Err(e) = write_existing_sysfs_attr(&edge_attr, edge_val) {
                // Zero-Brick Invariant #5: never keep `file: Some(_)` without a verified edge
                // trigger, or `wait_falling_or_poll()` will sleep on POLLPRI without waking and
                // starve the Renesas VIP 0x0030 watchdog while VIP_IRQ is idle.
                eprintln!(
                    "MZD_BOOT_GPIO_EDGE_WARN: {} (falling back to blind poll): {e}",
                    edge_attr.display()
                );
                return Self {
                    file: None,
                    asserted_byte,
                };
            }
        }
        let val_path = dir.join("value");
        if std::fs::symlink_metadata(&val_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            eprintln!(
                "MZD_BOOT_GPIO_IN_WARN: refusing symlink {}",
                val_path.display()
            );
            return Self {
                file: None,
                asserted_byte,
            };
        }
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&val_path)
        {
            Ok(file) => {
                if falling_edge {
                    use std::os::unix::fs::FileExt;
                    let mut dummy = [0u8; 8];
                    let _ = file.read_at(&mut dummy, 0);
                }
                Self {
                    file: Some(file),
                    asserted_byte,
                }
            }
            Err(e) => {
                eprintln!("MZD_BOOT_GPIO_IN_WARN: open {}: {e}", val_path.display());
                Self {
                    file: None,
                    asserted_byte,
                }
            }
        }
    }

    /// Block up to `timeout_ms` waiting for a falling edge (`POLLPRI | POLLERR`) on the cached
    /// sysfs GPIO fd, or sleep `timeout_ms` and return `true` (blind-poll fallback) when `GPIO42`
    /// sysfs is unavailable.
    #[cfg(target_os = "linux")]
    pub fn wait_falling_or_poll(&self, timeout_ms: i32) -> bool {
        use std::os::unix::fs::FileExt;
        use std::os::unix::io::AsRawFd;
        let Some(ref f) = self.file else {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.max(1) as u64));
            return true;
        };
        let mut pfd = libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLPRI | libc::POLLERR,
            revents: 0,
        };
        // SAFETY: Valid `pollfd` pointer for 1 open fd.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            let mut buf = [0u8; 8];
            let _ = f.read_at(&mut buf, 0);
            return true;
        }
        if rc == 0 {
            return self.is_asserted();
        }
        false
    }

    /// Return `true` iff the cached sysfs `value` file is present and reads as asserted.
    #[inline]
    pub fn is_asserted(&self) -> bool {
        use std::os::unix::fs::FileExt;
        let Some(ref f) = self.file else {
            return false;
        };
        let mut buf = [0u8; 8];
        f.read_at(&mut buf, 0)
            .ok()
            .is_some_and(|n| n > 0 && buf[0] == self.asserted_byte)
    }

    /// Return `true` iff a live sysfs `value` fd is cached.
    #[inline]
    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }
}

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
pub const VIP_MSG_SPI_COMM_READY: u16 = 0x0160;

/// Enforce that VIP keepalive ONLY ever opens `/dev/spidev1.0` (`ecspi2`), never `spidev0.*` (SPI-NOR).
pub fn validate_vip_spi_dev(path: &str) -> Result<(), String> {
    if path != VIP_SPI_DEV {
        return Err(format!(
            "refusing non-VIP SPI device `{path}` (only `{VIP_SPI_DEV}` is permitted)"
        ));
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

/// Decode a 20-byte Renesas VIP SPI RX frame.
pub fn decode_vip_rx(raw: &[u8; VIP_FRAME_LEN]) -> VipRxFrame {
    if raw[0] == 0x00 && raw[1] == 0x00 && raw[2] == 0x00 {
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

/// Canonical stop-and-wait Renesas VIP SPI link state machine.
///
/// Handles TX queueing, ACK/NACK pacing, automatic `0x0031` -> `0x0030` heartbeat &
/// `0x0002` -> `0x0160` handshake replies, and Stock `3.0.35` `spi_imx` adaptive
/// `cs_change = 0 -> 1` fallback after 12 idle transfers with 0 ACKs and 0 valid frames.
#[derive(Debug, Default)]
pub struct VipSpiLink {
    tx_queue: VecDeque<[u8; VIP_FRAME_LEN]>,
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
}

impl VipSpiLink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue_frame(&mut self, frame: [u8; VIP_FRAME_LEN]) {
        if self.tx_queue.len() < 32 {
            self.tx_queue.push_back(frame);
        }
    }

    /// Queue immediate `0x0030` HB_RESP first, followed by the 5-frame active-mode power-hold
    /// handshake (`0x0043`, `0x0050`, `0x0051`, `0x0002`, `0x0160`).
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

    /// Pending control reply (`0` = none, `1` = `ACK`, `2` = `NACK`).
    #[inline]
    pub const fn tx_ctrl_kind(&self) -> u8 {
        self.tx_ctrl_kind
    }

    /// True iff the stop-and-wait link needs another SPI transfer to flush an ACK/NACK,
    /// transmit a queued frame, or clock out VIP's ACK for an in-flight frame.
    pub fn has_pending_tx(&self) -> bool {
        self.tx_ctrl_kind != 0
            || self.awaiting_ack
            || self.in_flight.is_some()
            || !self.tx_queue.is_empty()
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
            if self.in_flight.is_none() {
                if let Some(frame) = self.tx_queue.pop_front() {
                    self.in_flight = Some(frame);
                    self.send_count = 0;
                }
            }
            if let Some(frame) = self.in_flight {
                return (frame, true);
            }
        }
        (VIP_FRAME_IDLE, false)
    }

    /// Process one 20-byte RX frame, updating ACK/HB state and adaptive `cs_change` fallback.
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
            VipRxFrame::Data { msg_id, .. } => {
                self.rx_valid = self.rx_valid.saturating_add(1);
                self.tx_ctrl_kind = 1;
                if msg_id == VIP_MSG_HB_REQ {
                    self.enqueue_heartbeat();
                } else if msg_id == VIP_MSG_SYS_HELLO {
                    self.enqueue_frame(encode_vip_frame(VIP_MSG_SPI_COMM_READY, &[]));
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

/// Snapshot of VIP SPI keepalive counters returned when [`VipHeartbeatGuard`] stops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VipHeartbeatStats {
    pub transfers: u64,
    pub rx_acks: u64,
    pub rx_valid: u64,
    pub rx_nacks: u64,
    pub hb_queued: u64,
    pub wdi_kicks: u64,
    pub cs_change: u8,
}

/// Returns `true` if another live process under `proc_root` (excluding `self_pid`) currently has
/// `dev_path` open, preventing concurrent stop-and-wait SPI bus contention when an OS VIP daemon
/// is already actively feeding `/dev/spidev1.0`.
pub fn another_process_owns_device(proc_root: &Path, self_pid: u32, dev_path: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return false;
    };
    let target = Path::new(dev_path);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty() || !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(link) = std::fs::read_link(fd.path()) {
                if link == target {
                    return true;
                }
            }
        }
    }
    false
}

/// RAII background Renesas VIP SPI `0x0030` + `DO_WDI` keepalive guard.
///
/// Always stops, joins its background thread, and closes `/dev/spidev1.0` cleanly on
/// [`Self::stop_and_join`] or [`Drop`].
pub struct VipHeartbeatGuard {
    #[cfg(target_os = "linux")]
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "linux")]
    handle: Option<std::thread::JoinHandle<VipHeartbeatStats>>,
}

impl VipHeartbeatGuard {
    /// Start best-effort VIP SPI `0x0030` keepalive if `/dev/spidev1.0` is available on Linux.
    /// Returns `None` cleanly on non-Linux hosts or when `/dev/spidev1.0` is absent or busy.
    pub fn start_best_effort() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            linux_vip::start_guard()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Stop the keepalive thread, join it cleanly (closing `/dev/spidev1.0`), and return counters.
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    pub fn stop_and_join(mut self) -> VipHeartbeatStats {
        #[cfg(target_os = "linux")]
        {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(h) = self.handle.take() {
                return h.join().unwrap_or_default();
            }
        }
        VipHeartbeatStats::default()
    }
}

impl Drop for VipHeartbeatGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_vip {
    use super::{
        another_process_owns_device, kick_hw_wdi_at, validate_vip_spi_dev, VipHeartbeatGuard,
        VipHeartbeatStats, VipSpiLink, VIP_BLIND_POLL_INTER_FRAME_DELAY_MS, VIP_FRAME_LEN,
        VIP_HEARTBEAT_INTERVAL_MS, VIP_SPI_DEV, VIP_SPI_MODE, VIP_SPI_SPEED_HZ,
    };
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    const SPI_IOC_WR_MODE: usize = 0x4001_6b01;
    const SPI_IOC_WR_BITS_PER_WORD: usize = 0x4001_6b03;
    const SPI_IOC_WR_MAX_SPEED_HZ: usize = 0x4004_6b04;
    const SPI_IOC_MESSAGE_1: usize = 0x4020_6b00;

    #[repr(C)]
    struct SpiIocTransfer {
        tx_buf: u64,
        rx_buf: u64,
        len: u32,
        speed_hz: u32,
        delay_usecs: u16,
        bits_per_word: u8,
        cs_change: u8,
        pad: [u8; 4],
    }

    const _: () = assert!(std::mem::size_of::<SpiIocTransfer>() == 32);

    /// Open, configured Linux `/dev/spidev1.0` transport (`SPI_MODE_3`, 8-bit, 4 MHz).
    pub struct VipSpiDevice {
        file: File,
    }

    impl VipSpiDevice {
        /// Open and configure `/dev/spidev1.0`, failing closed on non-char or symlink paths.
        pub fn open() -> Result<Self, String> {
            validate_vip_spi_dev(VIP_SPI_DEV)?;
            let sym = std::fs::symlink_metadata(VIP_SPI_DEV)
                .map_err(|e| format!("lstat {VIP_SPI_DEV}: {e}"))?;
            if sym.file_type().is_symlink() || !sym.file_type().is_char_device() {
                return Err(format!("{VIP_SPI_DEV} is not a non-symlink char device"));
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(VIP_SPI_DEV)
                .map_err(|e| format!("open {VIP_SPI_DEV}: {e}"))?;
            let fd_meta = file
                .metadata()
                .map_err(|e| format!("fstat {VIP_SPI_DEV}: {e}"))?;
            if !fd_meta.file_type().is_char_device() {
                return Err(format!("{VIP_SPI_DEV} fd is not a char device"));
            }
            let fd = file.as_raw_fd();
            let mode: u8 = VIP_SPI_MODE;
            let bpw: u8 = 8;
            let speed: u32 = VIP_SPI_SPEED_HZ;
            // SAFETY: Valid spidev fd and typed scalar pointers matching Linux spidev UAPI.
            unsafe {
                if libc::ioctl(fd, SPI_IOC_WR_MODE as _, &mode) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MODE({mode}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if libc::ioctl(fd, SPI_IOC_WR_BITS_PER_WORD as _, &bpw) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_BITS_PER_WORD({bpw}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                if libc::ioctl(fd, SPI_IOC_WR_MAX_SPEED_HZ as _, &speed) < 0 {
                    return Err(format!(
                        "SPI_IOC_WR_MAX_SPEED_HZ({speed}) on {VIP_SPI_DEV} failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            Ok(Self { file })
        }

        /// Execute one full-duplex 20-byte `SPI_IOC_MESSAGE(1)` transfer.
        pub fn xfer(
            &self,
            tx: &[u8; VIP_FRAME_LEN],
            rx: &mut [u8; VIP_FRAME_LEN],
            cs_change: u8,
        ) -> Result<(), String> {
            let mut xfer = SpiIocTransfer {
                tx_buf: tx.as_ptr() as usize as u64,
                rx_buf: rx.as_mut_ptr() as usize as u64,
                len: VIP_FRAME_LEN as u32,
                speed_hz: VIP_SPI_SPEED_HZ,
                delay_usecs: 0,
                bits_per_word: 8,
                cs_change,
                pad: [0u8; 4],
            };
            // SAFETY: Valid spidev fd and 32-byte SpiIocTransfer pointing to valid 20-byte buffers.
            let rc =
                unsafe { libc::ioctl(self.file.as_raw_fd(), SPI_IOC_MESSAGE_1 as _, &mut xfer) };
            if rc < 0 {
                return Err(format!(
                    "SPI_IOC_MESSAGE(1) on {VIP_SPI_DEV} failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }

        /// Execute one full-duplex 20-byte `SPI_IOC_MESSAGE(1)` transfer, returning `true` on success.
        pub fn xfer_ok(
            &self,
            tx: &[u8; VIP_FRAME_LEN],
            rx: &mut [u8; VIP_FRAME_LEN],
            cs_change: u8,
        ) -> bool {
            self.xfer(tx, rx, cs_change).is_ok()
        }
    }

    fn pump_vip_frames(
        spi: &VipSpiDevice,
        link: &mut VipSpiLink,
        rx: &mut [u8; VIP_FRAME_LEN],
        max_frames: usize,
        stop_bg: Option<&AtomicBool>,
    ) {
        for _ in 0..max_frames {
            if stop_bg.is_some_and(|s| s.load(Ordering::Acquire)) {
                break;
            }
            let (tx, sd) = link.next_tx_frame();
            match spi.xfer(&tx, rx, link.cs_change) {
                Ok(()) => link.on_rx_frame(rx, sd),
                Err(e) => {
                    eprintln!("MZD_VIP_HB_XFER_WARN: {e}");
                    break;
                }
            };
            if !link.has_pending_tx() {
                break;
            }
            thread::sleep(Duration::from_millis(VIP_BLIND_POLL_INTER_FRAME_DELAY_MS));
        }
    }

    pub(super) fn start_guard() -> Option<VipHeartbeatGuard> {
        if another_process_owns_device(Path::new("/proc"), std::process::id(), VIP_SPI_DEV) {
            return None;
        }
        let spi = match VipSpiDevice::open() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("MZD_VIP_HB_OPEN_WARN: {e}");
                return None;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        // Immediately send the first `0x0030` + handshake burst synchronously on the calling
        // thread before spawning the background loop so warm-Stock active-mode WDT is fed at t=0.
        let mut link = VipSpiLink::new();
        link.enqueue_startup_handshake();
        let mut rx = [0u8; VIP_FRAME_LEN];
        pump_vip_frames(&spi, &mut link, &mut rx, 16, None);

        let handle = match thread::Builder::new()
            .name("mzd-vip-hb".to_string())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut rx = [0u8; VIP_FRAME_LEN];
                let sys_gpio = Path::new("/sys/class/gpio");
                let mut wdi_kicks: u64 = 0;
                if kick_hw_wdi_at(sys_gpio).is_ok() {
                    wdi_kicks = wdi_kicks.saturating_add(1);
                }
                let hb_period = Duration::from_millis(VIP_HEARTBEAT_INTERVAL_MS);
                let mut last_hb = Instant::now();
                let mut last_wdi = Instant::now();

                while !stop_bg.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if now.saturating_duration_since(last_hb) >= hb_period {
                        link.enqueue_heartbeat();
                        last_hb = now;
                    }
                    if now.saturating_duration_since(last_wdi) >= hb_period {
                        if kick_hw_wdi_at(sys_gpio).is_ok() {
                            wdi_kicks = wdi_kicks.saturating_add(1);
                        }
                        last_wdi = now;
                    }

                    let burst = if link.has_pending_tx() { 8 } else { 1 };
                    pump_vip_frames(&spi, &mut link, &mut rx, burst, Some(&stop_bg));
                    thread::sleep(Duration::from_millis(25));
                }

                // Flush one final `0x0030` heartbeat + DO_WDI pulse right before closing
                // `/dev/spidev1.0` so the VIP active-mode ~7 s timer starts fresh across kexec.
                link.enqueue_heartbeat();
                if kick_hw_wdi_at(sys_gpio).is_ok() {
                    wdi_kicks = wdi_kicks.saturating_add(1);
                }
                pump_vip_frames(&spi, &mut link, &mut rx, 8, None);

                VipHeartbeatStats {
                    transfers: link.transfers,
                    rx_acks: link.rx_acks,
                    rx_valid: link.rx_valid,
                    rx_nacks: link.rx_nacks,
                    hb_queued: link.hb_queued,
                    wdi_kicks,
                    cs_change: link.cs_change,
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("MZD_VIP_HB_SPAWN_WARN: {e}");
                return None;
            }
        };

        Some(VipHeartbeatGuard {
            stop,
            handle: Some(handle),
        })
    }
}

#[cfg(target_os = "linux")]
pub use linux_vip::VipSpiDevice;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_vip_spidev_only_and_rejects_spi_nor() {
        assert!(validate_vip_spi_dev("/dev/spidev1.0").is_ok());
        let forbidden_spi_nor = format!("/dev/spidev{}.0", 0);
        assert!(validate_vip_spi_dev(&forbidden_spi_nor).is_err());
        assert!(validate_vip_spi_dev("/dev/spidev2.0").is_err());
    }

    #[test]
    fn encodes_decodes_and_drives_stop_and_wait_heartbeat() {
        let hb = encode_vip_frame(VIP_MSG_HB_RESP, &[]);
        assert_eq!(hb[0], 0x30);
        assert_eq!(hb[1], 0x00);
        assert_eq!(hb[2], 0x00);
        assert_eq!(hb[19], 0x30);
        assert_eq!(
            decode_vip_rx(&hb),
            VipRxFrame::Data {
                msg_id: VIP_MSG_HB_RESP,
                len: 0
            }
        );

        let mut link = VipSpiLink::new();
        link.enqueue_startup_handshake();
        // First TX frame MUST be immediate 0x0030 HB_RESP!
        let (tx0, sd0) = link.next_tx_frame();
        assert!(sd0);
        assert_eq!(u16::from_le_bytes([tx0[0], tx0[1]]), VIP_MSG_HB_RESP);
        link.on_rx_frame(&VIP_FRAME_IDLE, sd0);
        let (tx1, sd1) = link.next_tx_frame();
        assert!(!sd1);
        assert_eq!(tx1, VIP_FRAME_IDLE);
        link.on_rx_frame(&VIP_FRAME_ACK, sd1);
        assert_eq!(link.rx_acks, 1);

        // Incoming 0x0031 HB_REQ queues ACK + fresh 0x0030 HB_RESP
        let prev_hb = link.hb_queued;
        let req = encode_vip_frame(VIP_MSG_HB_REQ, &[]);
        link.on_rx_frame(&req, false);
        assert_eq!(link.hb_queued, prev_hb + 1);
        let (ack_tx, ack_sd) = link.next_tx_frame();
        assert!(!ack_sd);
        assert_eq!(ack_tx, VIP_FRAME_ACK);

        // 12 idle transfers with 0 ACKs/valid frames trigger cs_change=1 fallback + re-handshake
        let mut fb = VipSpiLink::new();
        for _ in 0..12 {
            fb.on_rx_frame(&VIP_FRAME_IDLE, false);
        }
        assert_eq!(fb.cs_change, 1);
        assert!(fb.has_pending_tx());
    }

    #[test]
    fn another_process_owns_device_detects_other_pid_and_ignores_self() {
        let base = std::env::temp_dir().join(format!(
            "mzd-boot-kexec-vip-proc-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let self_fd = base.join("100/fd");
        let other_fd = base.join("200/fd");
        std::fs::create_dir_all(&self_fd).unwrap();
        std::fs::create_dir_all(&other_fd).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(VIP_SPI_DEV, self_fd.join("3")).unwrap();
            assert!(!another_process_owns_device(&base, 100, VIP_SPI_DEV));
            std::os::unix::fs::symlink("/dev/null", other_fd.join("3")).unwrap();
            assert!(!another_process_owns_device(&base, 100, VIP_SPI_DEV));
            std::os::unix::fs::symlink(VIP_SPI_DEV, other_fd.join("4")).unwrap();
            assert!(another_process_owns_device(&base, 100, VIP_SPI_DEV));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn vip_irq_pin_falling_edge_falls_back_on_missing_or_unwritable_edge_and_matches_active_low() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "mzd-boot-kexec-vip-edge-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);

        // 1. Missing `edge` attribute -> must fail over to blind-poll (`!is_open()`).
        let missing_edge = base.join("missing/gpio42");
        std::fs::create_dir_all(&missing_edge).unwrap();
        std::fs::write(missing_edge.join("direction"), "in\n").unwrap();
        std::fs::write(missing_edge.join("value"), "1\n").unwrap();
        let pin =
            VipIrqPin::open_falling_edge_at(&base.join("missing"), VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(!pin.is_open());
        assert!(!pin.is_asserted());

        // 2. Unwritable (symlink and read-only) `edge` attribute -> must fail over (`!is_open()`).
        let sym_edge_root = base.join("sym-edge");
        let sym_edge = sym_edge_root.join("gpio42");
        std::fs::create_dir_all(&sym_edge).unwrap();
        std::fs::write(sym_edge_root.join("real_edge"), "none\n").unwrap();
        std::os::unix::fs::symlink(sym_edge_root.join("real_edge"), sym_edge.join("edge")).unwrap();
        std::fs::write(sym_edge.join("value"), "1\n").unwrap();
        let pin = VipIrqPin::open_falling_edge_at(&sym_edge_root, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(!pin.is_open());

        let ro_edge_root = base.join("ro-edge");
        let ro_edge = ro_edge_root.join("gpio42");
        std::fs::create_dir_all(&ro_edge).unwrap();
        std::fs::write(ro_edge.join("edge"), "none\n").unwrap();
        std::fs::set_permissions(ro_edge.join("edge"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        std::fs::write(ro_edge.join("value"), "1\n").unwrap();
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let pin =
                VipIrqPin::open_falling_edge_at(&ro_edge_root, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
            assert!(!pin.is_open());
        }
        let _ =
            std::fs::set_permissions(ro_edge.join("edge"), std::fs::Permissions::from_mode(0o644));

        // 3. Normal `active_low = 0` -> writes `"falling\n"`, asserted on `'0'`.
        let normal_root = base.join("normal");
        let normal = normal_root.join("gpio42");
        std::fs::create_dir_all(&normal).unwrap();
        std::fs::write(normal.join("direction"), "out\n").unwrap();
        std::fs::write(normal.join("active_low"), "0\n").unwrap();
        std::fs::write(normal.join("edge"), "none\n").unwrap();
        std::fs::write(normal.join("value"), "0\n").unwrap();
        let pin = VipIrqPin::open_falling_edge_at(&normal_root, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(pin.is_open());
        assert_eq!(
            std::fs::read_to_string(normal.join("edge")).unwrap(),
            "falling\n"
        );
        assert!(pin.is_asserted());
        std::fs::write(normal.join("value"), "1\n").unwrap();
        assert!(!pin.is_asserted());

        // 4. Inverted boardfile alias `active_low = 1` -> writes `"rising\n"`, asserted on `'1'`.
        let inv_root = base.join("inverted");
        let inv = inv_root.join("VIP Interrupt");
        std::fs::create_dir_all(&inv).unwrap();
        std::fs::write(inv.join("active_low"), "1\n").unwrap();
        std::fs::write(inv.join("edge"), "none\n").unwrap();
        std::fs::write(inv.join("value"), "1\n").unwrap();
        let pin = VipIrqPin::open_falling_edge_at(&inv_root, VIP_IRQ_GPIO, &VIP_IRQ_ALIASES);
        assert!(pin.is_open());
        assert_eq!(
            std::fs::read_to_string(inv.join("edge")).unwrap(),
            "rising\n"
        );
        assert!(pin.is_asserted());
        std::fs::write(inv.join("value"), "0\n").unwrap();
        assert!(!pin.is_asserted());

        let _ = std::fs::remove_dir_all(&base);
    }
}
