// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-libc Linux DRM dumb-buffer scanout, write-only 37-byte LVDS cold-wake, Renesas VIP
//! SPI Commander-only listener + `DO_WDI` kicker, live `/dev/sd*` USB bundle scanner, and
//! hosted `--stdin-keys --no-hw-io` runner for `mzd-boot` (Phase 2).
//!
//! Safety invariants:
//! - Zero external crate dependencies (zero `libc` crate, zero `serde`, zero Mesa/EGL/libdrm).
//! - Zero touchscreen RX (`LVDS_TOUCH_POLL_CMD` never sent; `/dev/ttymxc0` opened strictly
//!   `O_WRONLY` ONLY in standalone early-boot mode).
//! - Zero hardcoded `/dev/dri/card0` (dynamically discovers `imx-drm` LVDS KMS node).
//! - Uses `mmap64(..., offset as i64)` so 32-bit ARMv7 DRM GEM offsets never truncate.
//! - Strictly permits ONLY `/dev/spidev1.0` (never `spidev0.*`).
//! - Live USB scan ONLY inspects removable `/sys/block/sd*` partitions (never `mmcblk*`/`ffx*`).

#[cfg(target_os = "linux")]
mod bench_stdin;
mod bundle_staging;
#[cfg(target_os = "linux")]
mod diag_flusher;
#[cfg(target_os = "linux")]
mod drm_display;
#[cfg(target_os = "linux")]
mod early_hosted;
#[cfg(target_os = "linux")]
mod exit_handoff;
mod gpio_lvds;
mod jobs;
#[cfg(target_os = "linux")]
mod linux_ffi;
mod rcu_umount;
#[cfg(target_os = "linux")]
mod runner;
#[cfg(target_os = "linux")]
mod scratch_scanner;
mod sysfs;
#[cfg(target_os = "linux")]
mod usb_scanner;
mod vip_io;
#[cfg(target_os = "linux")]
mod vip_keepalive;
mod vip_protocol;

#[cfg(test)]
mod tests;

pub use bundle_staging::{
    build_usb_bundle_info_from_report, load_optional_install_tips, stage_usb_stock_toob_fallback,
    MAX_INSTALL_TIPS, MAX_INSTALL_TIPS_FILE_BYTES, MAX_INSTALL_TIP_BYTES,
};
pub use gpio_lvds::{
    compute_lvds_brightness_level, encode_lvds_brightness_cmd, find_exported_sysfs_gpio_dir,
    initial_last_sent_brightness, kick_hw_wdi_at, percent_to_stock_boot_pwm, set_lvds_pwrdwn_gpio,
    set_sysfs_gpio_output, set_sysfs_gpio_output_at, LvdsWakeRetry, HEC_DIMMER_DEFAULT_PCT,
    HEC_DIMMER_MAX_PCT, HEC_DIMMER_MIN_PCT, HW_WDI_ALIASES, HW_WDI_DISABLE_ALIASES,
    HW_WDI_DISABLE_GPIO, HW_WDI_GPIO, LVDS_BACKLIGHT_BLANK_CMD, LVDS_BRIGHTNESS_DAY,
    LVDS_BRIGHTNESS_DAY_MIN, LVDS_BRIGHTNESS_NIGHT_DEFAULT, LVDS_BRIGHTNESS_NIGHT_MAX,
    LVDS_BRIGHTNESS_NIGHT_MIN, LVDS_BRIGHTNESS_WAKE_SAFE, LVDS_DESER_AUTO_RESET_CMD,
    LVDS_DESER_HDCP_OFF_CMD, LVDS_GMSL_SETTLE_MS, LVDS_NORMAL_MODE_CMD, LVDS_PWRDWN_ALIASES,
    LVDS_PWRDWN_GPIO, LVDS_SER_HDCP_OFF_CMD, LVDS_SLEEP_MODE_CMD, LVDS_WAKE_RETRY_DELAY_MS,
    REVERSE_GPIO, STOCK_DAY_CURVE, STOCK_NIGHT_CURVE, USB_HOST1_PWR_ALIASES, USB_HOST1_PWR_GPIO,
    USB_OTG_PWR_ALIASES, USB_OTG_PWR_GPIO,
};
pub use jobs::{run_with_keepalive, NonBlockingJob};
#[cfg(target_os = "linux")]
pub use rcu_umount::umount2_rcu_safe;
pub use rcu_umount::{run_with_rcu_kicker, MNT_DETACH, UMOUNT_RCU_KICK_INTERVAL_MS};
pub use sysfs::{
    block_disk_name_from_dev_path, classify_removable_scratch_kind, encode_linux_dev,
    ensure_dev_node_from_sysfs, ensure_dev_node_major_minor, is_removable_disk_absent_or_empty,
    is_removable_disk_absent_or_empty_at, is_removable_disk_sysfs_absent_or_empty,
    parse_sysfs_dev_major_minor, probe_empty_removable_scsi_disk, sniff_unsupported_fs_magic,
    wait_dev_node_from_sysfs, SysfsDevKind, UnsupportedFsKind,
};
#[cfg(unix)]
pub use vip_io::VipIrqPin;
pub use vip_protocol::{
    decode_vip_atod_battery_mv, encode_vip_frame, pump_vip_burst, validate_vip_spi_dev,
    vip_blind_poll_inter_frame_delay, vip_checksum, VipIlluminationState, VipMenuLink,
    VipPumpStats, VIP_ATOD_BATTERY_CHANNEL, VIP_BLIND_POLL_INTER_FRAME_DELAY_MS, VIP_FRAME_ACK,
    VIP_FRAME_IDLE, VIP_FRAME_LEN, VIP_FRAME_NACK, VIP_IRQ_ALIASES, VIP_IRQ_GPIO,
    VIP_MENU_IDLE_SLEEP_MS, VIP_MSG_ATOD_REQUEST_1, VIP_MSG_ATOD_RESPONSE_1, VIP_MSG_CAN_DAY_MODE,
    VIP_MSG_FAVORITES_BTN, VIP_MSG_FAVORITES_BTN_LEGACY, VIP_MSG_HB_REQ, VIP_MSG_HB_RESP,
    VIP_MSG_HEC_ILLUMINATION_STATUS, VIP_MSG_MAP_NORMAL_MODE, VIP_MSG_MAP_POWERDOWN_READY,
    VIP_MSG_POWER_HOLD, VIP_MSG_SPI_COMM_READY, VIP_MSG_SYS_HELLO, VIP_PUMP_MAX_BURST, VIP_SPI_DEV,
    VIP_SPI_MODE, VIP_SPI_SPEED_HZ,
};

use crate::render::{render_menu, Canvas};
use crate::state::{
    parse_stdin_key_byte, DefaultOsChoice, InitialScreen, MenuAction, MenuInput, MenuState,
};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Frozen exit codes for `mzd-boot usb-prompt` (synced 1:1 with `mzdd` Phase 3).
pub const EXIT_DISMISS: u8 = 0;
pub const EXIT_ERROR: u8 = 1;
pub const EXIT_TRY_USB: u8 = 10;
pub const EXIT_INSTALL_USB: u8 = 11;
pub const EXIT_PREEMPTED: u8 = 12;
pub const EXIT_DEFERRED_ON_REVERSE: u8 = 13;

/// Default USB enumeration settle wait (ms) when launching `--initial-screen confirm-install`.
/// Exits immediately as soon as the USB stick enumerates (~200–500 ms on fast sticks), while
/// keeping slower USB 2.0 sticks covered with active VIP SPI + `DO_WDI` heartbeats.
pub const DEFAULT_USB_SETTLE_MS: u64 = 4_000;

/// Best-effort authorization of all USB devices under `/sys/bus/usb/devices` on Stock `3.0.35`.
pub fn authorize_usb_devices_best_effort() {
    #[cfg(target_os = "linux")]
    gpio_lvds::authorize_usb_devices_best_effort();
}

/// Best-effort write-only LVDS backlight blank (`PWM = 0`) + 25 ms UART/MCU settle before
/// tearing down DRM or kexecing into another kernel (eliminates pulsing static flicker!).
pub fn blank_lvds_backlight_write_only() {
    #[cfg(target_os = "linux")]
    gpio_lvds::blank_lvds_backlight_write_only_linux();
}

/// Mount an ext4 block device strictly read-only (`MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC |
/// MS_NOATIME | MS_NODIRATIME`), rejecting symlinked device or mountpoint paths fail-closed.
pub fn mount_ext4_ro(dev: &Path, mnt: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux_ffi::mount_ext4_ro_linux(dev, mnt)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dev, mnt);
        Err("mount_ext4_ro requires Linux".to_string())
    }
}

/// Direct Linux `mount(NULL, mnt, NULL, MS_REMOUNT | ..., NULL)` helper for `mmcblk0p3`
/// (bypasses BusyBox `/etc/fstab` lookup and preserves `exec` permissions — never sets `MS_NOEXEC`).
pub fn remount_p3_mountpoint(mnt: &Path, rw: bool, sync_io: bool) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux_ffi::remount_p3_mountpoint_linux(mnt, rw, sync_io)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (mnt, rw, sync_io);
        Err("remount_p3_mountpoint requires Linux".to_string())
    }
}

/// Flush kernel dirty buffers directly via libc `sync(2)` (no subprocess).
pub fn sync_filesystems() {
    #[cfg(target_os = "linux")]
    linux_ffi::sync_filesystems_linux();
}

/// Configuration for running `mzd-boot usb-prompt` in hosted `--stdin-keys --no-hw-io` mode.
#[derive(Debug, Clone)]
pub struct HostedPromptConfig {
    pub drm_device: Option<PathBuf>,
    pub headless: bool,
}

/// Map a terminal [`MenuAction`] from `usb-prompt` to its frozen process exit code.
pub fn prompt_action_to_exit_code(action: &MenuAction) -> Option<u8> {
    match action {
        MenuAction::None => None,
        MenuAction::Dismiss => Some(EXIT_DISMISS),
        MenuAction::TryUsb(_) => Some(EXIT_TRY_USB),
        MenuAction::InstallUsb(_) => Some(EXIT_INSTALL_USB),
        MenuAction::Preempted => Some(EXIT_PREEMPTED),
        _ => Some(EXIT_DISMISS),
    }
}

/// Deterministic headless `--stdin-keys` runner (used on non-Linux hosts, CI tests, and
/// `--headless` invocations) exercising the exact same state machine & renderer!
pub fn run_stdin_prompt_headless<R: Read>(
    state: &mut MenuState,
    reader: &mut R,
) -> Result<(u8, Canvas), String> {
    let mut canvas = Canvas::new();
    render_menu(state, &mut canvas);
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                let act = state.handle_input(MenuInput::Preempt);
                return Ok((
                    prompt_action_to_exit_code(&act).unwrap_or(EXIT_PREEMPTED),
                    canvas,
                ));
            }
            Ok(_) => {
                if let Some(ev) = parse_stdin_key_byte(byte[0]) {
                    let act = state.handle_input(ev);
                    render_menu(state, &mut canvas);
                    if let Some(code) = prompt_action_to_exit_code(&act) {
                        return Ok((code, canvas));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("stdin read failed: {e}")),
        }
    }
}

/// Run hosted `mzd-boot usb-prompt` (`--stdin-keys --no-hw-io`):
/// - On Linux (when `!cfg.headless`): opens ONLY `imx-drm` dumb-buffer scanout (zero SPI, zero
///   WDI, zero UART1, zero GPIO!) and reads 1-byte Commander tokens from `stdin`.
/// - On non-Linux (or `cfg.headless`): runs the identical state machine & renderer against `stdin`.
pub fn run_hosted_usb_prompt(
    state: &mut MenuState,
    cfg: &HostedPromptConfig,
) -> Result<u8, String> {
    #[cfg(target_os = "linux")]
    if !cfg.headless {
        return early_hosted::run_hosted_usb_prompt_drm(state, cfg.drm_device.as_deref());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cfg;
    let mut stdin = std::io::stdin();
    let (code, _canvas) = run_stdin_prompt_headless(state, &mut stdin)?;
    Ok(code)
}

/// Hardware display scanout backend for [`run_standalone_menu_with_fb0`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MenuDisplayBackend {
    /// Mainline Linux 7 `imx-drm` dumb-buffer KMS scanout (default).
    #[default]
    Drm,
    /// Stock `3.0.35` `/dev/fb0` (`mxc_ipuv3_fb`) scanout via [`crate::fbdev::Fb0Display`].
    Fb0,
}

/// Standalone early-boot menu configuration (`mzd-boot menu` & Stage 2 Stock `3.0.35` menu).
#[derive(Debug, Clone)]
pub struct StandaloneMenuConfig {
    pub drm_device: Option<PathBuf>,
    pub probe_ms: u64,
    pub skip_hw_probe: bool,
    pub initial_screen: InitialScreen,
    /// Bounded USB enumeration settle wait (ms) for `--initial-screen confirm-install`.
    pub usb_settle_ms: u64,
    /// Optional RAM destination to stage `<usb>/MZD_RECOVERY/stock-ffx00.bin` when no
    /// on-board `/lib/stock/ffx00-stock.bin` exists (Bone-Stock first-time install handoff).
    pub stock_toob_fallback_dst: Option<PathBuf>,
    /// Strictly opt-in HIL/bench serial stdin input (`--bench-stdin`, ONLY passed by init when
    /// `/proc/cmdline` explicitly contains `mzd.bench=1`). Always `false` on production boots!
    pub bench_stdin: bool,
    /// Optional removable block device (e.g. `/dev/sda1`) to monitor for physical unplug while
    /// showing `Screen::ActionComplete` (updates `"Remove the USB drive..."` -> `"Drive removed."`).
    pub watch_removed_dev: Option<PathBuf>,
    /// When `true`, preserve the caller-supplied `state.screen` (e.g. `ActionComplete` or `Error`)
    /// instead of running `apply_initial_screen()` on entry.
    pub skip_initial_screen_override: bool,
    /// Hardware scanout backend (`Drm` on Linux 7; `Fb0` on Pure-Stock-3.0.35 Stage 2).
    pub display_backend: MenuDisplayBackend,
    /// When `true`, skip initial LVDS cold-wake & Pass 2 retry (used when re-entering Stage 2
    /// menu on an already-awake continuous `/dev/fb0` session with zero flicker).
    pub lvds_already_awake: bool,
    /// Optional VIP illumination state already decoded before menu entry (e.g. during PID-1
    /// `VipKeepaliveGuard` bring-up) so first paint wakes directly at the real Day/Night PWM.
    pub initial_illumination: VipIlluminationState,
    /// Actual LVDS PWM currently displayed on the panel when `lvds_already_awake == true`
    /// (`None` forces tick-0 reconciliation as soon as a desired brightness is available).
    pub initial_lvds_brightness: Option<u16>,
}

impl Default for StandaloneMenuConfig {
    fn default() -> Self {
        Self {
            drm_device: None,
            probe_ms: 0,
            skip_hw_probe: false,
            initial_screen: InitialScreen::Menu,
            usb_settle_ms: DEFAULT_USB_SETTLE_MS,
            stock_toob_fallback_dst: None,
            bench_stdin: false,
            watch_removed_dev: None,
            skip_initial_screen_override: false,
            display_backend: MenuDisplayBackend::Drm,
            lvds_already_awake: false,
            initial_illumination: VipIlluminationState::default(),
            initial_lvds_brightness: None,
        }
    }
}

/// Standalone menu outcome keeping any active USB mountpoint and/or progress DRM scanout
/// alive until the caller finishes executing `action` (e.g. `TryUsb` / `InstallUsb` /
/// `UninstallStock`), then cleanly unmounting and releasing DRM master on `Drop`.
pub struct StandaloneMenuOutcome {
    pub action: MenuAction,
    /// Verified writable `>= 3 GiB` removable USB/SD scratch block device (if detected).
    pub scratch_dev: Option<PathBuf>,
    /// Verified OS USB bundle block device (if detected).
    pub usb_dev: Option<PathBuf>,
    /// Populated when a Bone-Stock USB handoff staged `<usb>/MZD_RECOVERY/stock-ffx00.bin`
    /// into RAM during USB settle/detection.
    pub recovered_stock_toob: Option<PathBuf>,
    /// Latest calibrated 12 V automotive battery voltage (`mV`) received from VIP ATOD (`0x0081`),
    /// used by Stage 2's pre-install `MIN_SAFE_BATTERY_MV` (`11.0 V`) interlock.
    pub last_battery_mv: Option<u16>,
    /// True iff `run_standalone_menu_linux` already blanked `/dev/fb0` / LVDS dark (`PWM = 0` +
    /// `LVDS_SLEEP_MODE_CMD` + `LVDS Powerdown LOW`) immediately upon exit (e.g. `Restart` / `BootStock`).
    pub lvds_blanked: bool,
    /// Latest VIP Day/Night + dimmer state observed while in the menu (handed back to Stage 2
    /// Progress/Complete/Error screens so live brightness tracking continues uninterrupted).
    pub illumination: VipIlluminationState,
    /// Last LVDS PWM level written to UART1 while in the menu.
    pub last_lvds_brightness: u16,
    #[cfg(target_os = "linux")]
    _guard: drm_display::StandaloneMenuGuard,
}

impl StandaloneMenuOutcome {
    /// Take ownership of the live `/dev/fb0` display handle (if running on
    /// [`MenuDisplayBackend::Fb0`]) so Stage 2 can seamlessly drive Progress / ActionComplete /
    /// Error screens on the exact same framebuffer with zero reopen or flicker.
    pub fn take_fb0_display(&mut self) -> Option<crate::fbdev::Fb0Display> {
        #[cfg(target_os = "linux")]
        {
            self._guard.fb0_display.take()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Return the active RO USB mount directory retained by this outcome (if any).
    pub fn usb_mount_dir(&self) -> Option<&Path> {
        #[cfg(target_os = "linux")]
        {
            self._guard.usb_mount_dir.as_deref()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// Run the full interactive standalone menu while optionally reusing an already-open
/// [`crate::fbdev::Fb0Display`] (used by Pure-Stock-3.0.35 Stage 2 for one continuous
/// zero-flicker `/dev/fb0` session across menu, progress, complete, and error screens).
pub fn run_standalone_menu_with_fb0<F>(
    state: &mut MenuState,
    cfg: &StandaloneMenuConfig,
    existing_fb0: Option<crate::fbdev::Fb0Display>,
    on_default_changed: F,
) -> Result<StandaloneMenuOutcome, String>
where
    F: FnMut(DefaultOsChoice) -> Result<(), String>,
{
    #[cfg(target_os = "linux")]
    {
        runner::run_standalone_menu_linux(state, cfg, existing_fb0, on_default_changed)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (state, cfg, existing_fb0, on_default_changed);
        Err("standalone hardware menu requires Linux ARMv7 (use --dump-png or --stdin-keys on host)".to_string())
    }
}

/// Return `true` iff FMVSS 111 Reverse gear is engaged (fails closed `true` on corrupt state).
pub fn is_reverse_gpio_engaged() -> bool {
    mzd_boot_kexec::kexec::probe_reverse_engaged(None, None).unwrap_or(true)
}

/// True iff `LiveScratchScanner` is permitted to run RW `>= 3 GiB` scratch probes on `screen`.
/// Gated strictly to `Screen::ConfirmUninstall` so `Main` / `MainWithUsb` / `ConfirmInstall`
/// perform strictly ZERO RW mounts, ZERO FAT32 `statvfs` scans, and ZERO `.mzd-boot-probe` fsyncs!
pub fn should_poll_scratch_scanner(allow_uninstall: bool, screen: &crate::state::Screen) -> bool {
    allow_uninstall && matches!(screen, crate::state::Screen::ConfirmUninstall { .. })
}

/// True iff leaving `Screen::ConfirmUninstall` should invalidate cached `LiveScratchScanner` state
/// (any transition out of `ConfirmUninstall` except committing `MenuAction::UninstallStock`, which
/// still consumes the verified `scratch_dev` handle).
pub fn should_reset_scratch_on_transition(
    prev: &crate::state::Screen,
    next: &crate::state::Screen,
    action: &MenuAction,
) -> bool {
    matches!(prev, crate::state::Screen::ConfirmUninstall { .. })
        && !matches!(next, crate::state::Screen::ConfirmUninstall { .. })
        && !matches!(action, MenuAction::UninstallStock)
}

/// Optional short transition screen title painted when leaving the standalone menu.
///
/// Every exit/boot/restart action (`BootStock`, `Restart`, `BootInstalled`, `TryUsb`) returns
/// `None` so Stage 2 / `mzd-boot` NEVER flashes a transient sub-second `"Restarting..."` or
/// `"Starting <OS>..."` message right before blanking LVDS dark and executing warm reset / kexec.
pub fn standalone_transition_title(act: &MenuAction, _installed_base_name: &str) -> Option<String> {
    let _ = act;
    None
}
