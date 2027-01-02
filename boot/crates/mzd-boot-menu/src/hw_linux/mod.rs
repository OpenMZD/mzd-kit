// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux DRM dumb-buffer scanout, write-only 37-byte LVDS cold-wake, Renesas VIP SPI
//! Commander-only listener + `DO_WDI` kicker, live `/dev/sd*` USB bundle scanner, and
//! hosted `--stdin-keys --no-hw-io` runner for `mzd-boot` (Phase 2).
//!
//! Safety invariants:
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
mod exit_handoff;
mod gpio_lvds;
mod jobs;
#[cfg(target_os = "linux")]
mod linux_ffi;
mod rcu_umount;
#[cfg(target_os = "linux")]
mod runner;
mod sysfs;
#[cfg(target_os = "linux")]
mod usb_scanner;
#[cfg(target_os = "linux")]
mod vip_keepalive;
mod vip_protocol;

#[cfg(test)]
mod tests;

pub use bundle_staging::build_usb_bundle_info_from_report;
pub use gpio_lvds::{
    compute_lvds_brightness_level, encode_lvds_brightness_cmd, find_exported_sysfs_gpio_dir,
    initial_last_sent_brightness, is_lvds_pwrdwn_held_low, kick_hw_wdi_at,
    mark_lvds_pwrdwn_held_low, percent_to_stock_boot_pwm, set_lvds_pwrdwn_gpio,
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
#[cfg(target_os = "linux")]
pub use gpio_lvds::{send_lvds_brightness_write_only, wake_lvds_backlight_write_only};
pub use jobs::NonBlockingJob;
#[cfg(unix)]
pub use mzd_boot_kexec::vip::VipIrqPin;
#[cfg(target_os = "linux")]
pub use rcu_umount::umount2_rcu_safe;
pub use rcu_umount::{run_with_rcu_kicker, MNT_DETACH, UMOUNT_RCU_KICK_INTERVAL_MS};
#[cfg(target_os = "linux")]
pub(crate) use sysfs::list_removable_usb_parts;
pub use sysfs::{
    block_disk_name_from_dev_path, encode_linux_dev, ensure_dev_node_from_sysfs,
    ensure_dev_node_major_minor, is_removable_disk_absent_or_empty,
    is_removable_disk_absent_or_empty_at, is_removable_disk_sysfs_absent_or_empty,
    parse_sysfs_dev_major_minor, probe_empty_removable_scsi_disk, wait_dev_node_from_sysfs,
    SysfsDevKind,
};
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
pub const DEFAULT_USB_SETTLE_MS: u64 = 4_000;

/// Best-effort authorization of all USB devices under `/sys/bus/usb/devices` on Stock `3.0.35`.
pub fn authorize_usb_devices_best_effort() {
    #[cfg(target_os = "linux")]
    gpio_lvds::authorize_usb_devices_best_effort();
}

/// Best-effort write-only LVDS backlight blank (`PWM = 0` + Sleep Mode 6) before DRM teardown,
/// `WDOG1` reset, or kexec handover.
pub fn blank_lvds_backlight_write_only() {
    #[cfg(target_os = "linux")]
    gpio_lvds::blank_lvds_backlight_write_only_linux();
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

fn run_stdin_prompt_loop<R, P>(
    state: &mut MenuState,
    reader: &mut R,
    mut on_present: P,
) -> Result<(u8, Canvas), String>
where
    R: Read,
    P: FnMut(&Canvas) -> Result<(), String>,
{
    let mut canvas = Canvas::new();
    render_menu(state, &mut canvas);
    on_present(&canvas)?;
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
                    on_present(&canvas)?;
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

/// Deterministic headless `--stdin-keys` runner (used on non-Linux hosts, CI tests, and
/// `--headless` invocations) exercising the exact same state machine & renderer.
pub fn run_stdin_prompt_headless<R: Read>(
    state: &mut MenuState,
    reader: &mut R,
) -> Result<(u8, Canvas), String> {
    run_stdin_prompt_loop(state, reader, |_| Ok(()))
}

/// Run hosted `mzd-boot usb-prompt` (`--stdin-keys --no-hw-io`):
/// - On Linux (when `!cfg.headless`): opens ONLY `imx-drm` dumb-buffer scanout (zero SPI, zero
///   WDI, zero UART1, zero GPIO!) and reads 1-byte Commander tokens from `stdin`.
/// - On non-Linux (or `cfg.headless`): runs the identical state machine & renderer against `stdin`.
pub fn run_hosted_usb_prompt(
    state: &mut MenuState,
    cfg: &HostedPromptConfig,
) -> Result<u8, String> {
    let mut stdin = std::io::stdin();
    #[cfg(target_os = "linux")]
    if !cfg.headless {
        let mut disp = drm_display::DrmDumbDisplay::open(cfg.drm_device.as_deref())?;
        let (code, _) = run_stdin_prompt_loop(state, &mut stdin, |c| disp.present(c))?;
        return Ok(code);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cfg;
    let (code, _) = run_stdin_prompt_headless(state, &mut stdin)?;
    Ok(code)
}

/// Standalone early-boot menu configuration (Stage 2 Stock `3.0.35` `/dev/fb0` menu).
#[derive(Debug, Clone)]
pub struct StandaloneMenuConfig {
    pub initial_screen: InitialScreen,
    /// Bounded USB enumeration settle wait (ms) for `--initial-screen confirm-install`.
    pub usb_settle_ms: u64,
    /// Strictly opt-in HIL/bench serial stdin input (`--bench-stdin`, ONLY passed by init when
    /// `/proc/cmdline` explicitly contains `mzd.bench=1`). Always `false` on production boots!
    pub bench_stdin: bool,
    /// Optional removable block device (e.g. `/dev/sda1`) to monitor for physical unplug while
    /// showing `Screen::ActionComplete`.
    pub watch_removed_dev: Option<PathBuf>,
    /// When `true`, preserve the caller-supplied `state.screen` instead of `apply_initial_screen()`.
    pub skip_initial_screen_override: bool,
    /// When `true`, skip initial LVDS cold-wake & Pass 2 retry.
    pub lvds_already_awake: bool,
    /// Optional VIP illumination state already decoded before menu entry.
    pub initial_illumination: VipIlluminationState,
    /// Actual LVDS PWM currently displayed on the panel when `lvds_already_awake == true`.
    pub initial_lvds_brightness: Option<u16>,
}

impl Default for StandaloneMenuConfig {
    fn default() -> Self {
        Self {
            initial_screen: InitialScreen::Menu,
            usb_settle_ms: DEFAULT_USB_SETTLE_MS,
            bench_stdin: false,
            watch_removed_dev: None,
            skip_initial_screen_override: false,
            lvds_already_awake: false,
            initial_illumination: VipIlluminationState::default(),
            initial_lvds_brightness: None,
        }
    }
}

/// Standalone menu outcome keeping any active USB mountpoint and/or `/dev/fb0` handle alive
/// until the caller finishes executing `action`.
pub struct StandaloneMenuOutcome {
    pub action: MenuAction,
    pub usb_dev: Option<PathBuf>,
    pub last_battery_mv: Option<u16>,
    pub lvds_blanked: bool,
    pub illumination: VipIlluminationState,
    pub last_lvds_brightness: u16,
    #[cfg(target_os = "linux")]
    _guard: drm_display::StandaloneMenuGuard,
}

impl StandaloneMenuOutcome {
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
/// [`crate::fbdev::Fb0Display`].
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
