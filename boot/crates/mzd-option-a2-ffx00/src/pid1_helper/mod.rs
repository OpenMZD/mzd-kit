// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room `~4 s` Stock-3.0.35 PID-1 Stage 2 & Path A Engine (`#37/#38`).
//!
//! When Stage 1 or `mzd-carrier kexec-stock --stage2-overlay` boots the user's own
//! Stock `3.0.35` `zImage` with `rdinit=/mzd-boot` (or `rdinit=/gl-flash-helper`), this static
//! ARMv7 musl binary runs directly as **PID 1** with **zero `/bin/sh`, zero BusyBox, zero
//! external CLI binaries, and zero proprietary Mazda files in git**:
//!
//! 1. Mounts `proc` (`/proc`), `sysfs` (`/sys`), and `devtmpfs` (`/dev`, `size=8M`) and redirects
//!    stdin/stdout/stderr to `/dev/console` (`ttymxc1`).
//! 2. Triggers `/proc/deferred_init` (`"1"`, matching Stock `/init` `0x8c1c`) and loads the
//!    user's own FlashFX block driver stack from Stock's initrd in exact verified dependency order
//!    via `SYS_init_module`:
//!    - `/lib/modules/<release>/kernel/datalight/ffxos/ffxos.ko`
//!    - `/lib/modules/<release>/kernel/datalight/flashfx/flashfx.ko`
//!    - `/lib/modules/<release>/kernel/datalight/ffxblk/ffxblk.ko`
//! 3. Waits up to 5 s for `/dev/ffx00` (with `SYS_mknodat` fallback from `/sys/block/ffx00/dev`).
//! 4. Parses strictly validated `/gl-fh/action.env` (`KEY=VALUE`, `<= 8 KiB`, `O_NOFOLLOW`, zero
//!    shell evaluation!) and executes `path-a-uninstall` or the interactive Stage 2 `/dev/fb0`
//!    menu with full safety and SHA-256 readback verification.
//! 5. Emits `GL_FLASH_HELPER_OK` / `GL_FLASH_HELPER_FAIL`, flushes diagnostic logs, calls `sync()`,
//!    and invokes `WDOG1` warm reset / `reboot(LINUX_REBOOT_CMD_RESTART)`.

mod action_env;
mod hardware;
#[cfg(target_os = "linux")]
pub(crate) mod linux_sys;
mod modules;
mod reexec_resume;
#[cfg(test)]
mod tests;
mod usb_reexec;

pub use action_env::{
    DEFAULT_ACTION_ENV_PATH, DEFAULT_FACTORY_SECTOR0_PATH, MAX_ACTION_ENV_BYTES, load_action_env,
    parse_action_env,
};
pub use hardware::{
    HW_WDI_ALIAS, HW_WDI_ALIASES, HW_WDI_DISABLE_ALIAS, HW_WDI_DISABLE_ALIASES,
    HW_WDI_DISABLE_GPIO, HW_WDI_GPIO, LVDS_BRIGHTNESS_DAY, LVDS_BRIGHTNESS_DAY_MIN,
    LVDS_BRIGHTNESS_NIGHT_DEFAULT, LVDS_BRIGHTNESS_NIGHT_MAX, LVDS_BRIGHTNESS_NIGHT_MIN,
    LVDS_BRIGHTNESS_WAKE_SAFE, LVDS_DESER_AUTO_RESET_CMD, LVDS_DESER_HDCP_OFF_CMD,
    LVDS_FRAME_GAP_MS, LVDS_GMSL_SETTLE_MS, LVDS_NORMAL_MODE_CMD, LVDS_PWRDWN_ALIAS,
    LVDS_PWRDWN_ALIASES, LVDS_PWRDWN_GPIO, LVDS_PWRDWN_RESET_PULSE_MS, LVDS_SER_HDCP_OFF_CMD,
    LVDS_WAKE_PASSES, LVDS_WAKE_RETRY_DELAY_MS, STOCK_DAY_CURVE, STOCK_NIGHT_CURVE,
    USB_HOST1_PWR_ALIAS, USB_HOST1_PWR_ALIASES, USB_HOST1_PWR_GPIO, USB_OTG_PWR_ALIAS,
    USB_OTG_PWR_ALIASES, USB_OTG_PWR_GPIO, VIP_FRAME_ACK, VIP_FRAME_IDLE, VIP_FRAME_LEN,
    VIP_FRAME_NACK, VIP_IRQ_GPIO, VIP_MSG_ALL_BUTTONS_RELEASED, VIP_MSG_CAN_DAY_MODE,
    VIP_MSG_CMD_PUSH, VIP_MSG_CMD_PUSH_ALT, VIP_MSG_HB_REQ, VIP_MSG_HB_RESP,
    VIP_MSG_HEC_ILLUMINATION_STATUS, VIP_MSG_MAP_NORMAL_MODE, VIP_MSG_MAP_POWERDOWN_READY,
    VIP_MSG_POWER_HOLD, VIP_MSG_SPI_COMM_READY, VIP_MSG_SYS_HELLO, VIP_SPI_DEV, VIP_SPI_MODE,
    VIP_SPI_SPEED_HZ, VipIlluminationState, VipKeepaliveStats, VipLinkMini, VipRxFrame,
    compute_lvds_brightness_level, configure_cpufreq_at, cpufreq_governor_supported, decode_vip_rx,
    encode_lvds_brightness_cmd, encode_vip_frame, find_exported_sysfs_gpio_dir,
    percent_to_stock_boot_pwm, run_lvds_wake_passes, set_lvds_pwrdwn_gpio, set_sysfs_gpio_output,
    set_sysfs_gpio_output_at, validate_vip_spi_dev, vip_checksum,
};
#[cfg(target_os = "linux")]
pub use linux_sys::run_as_pid1;
pub use modules::{
    EXT4_MODULE_REL_PATHS, FLASHFX_MODULE_REL_PATHS, MMC_MODULE_REL_PATHS, RELFS_MODULE_REL_PATHS,
    SPIDEV_MODULE_REL_PATH, USB_STORAGE_OPTIONAL_MODULE_REL_PATHS, VFAT_OPTIONAL_MODULE_REL_PATHS,
    build_mkfs_ext4_args, parse_elf_pt_interp, resolve_ext4_module_paths,
    resolve_flashfx_module_paths, resolve_mmc_module_paths, resolve_modules_dep_chain,
    resolve_relfs_module_paths, resolve_spidev_module_path, resolve_under_root,
};
pub use reexec_resume::{
    MAX_REEXEC_RESUME_BYTES, REEXEC_RESUME_PATH, ReexecResumeAction, ReexecResumePlan,
    ReexecResumeSource, compute_relative_bundle_subpath, consume_reexec_resume,
    parse_reexec_resume, save_reexec_resume_atomic, serialize_reexec_resume,
};
pub use usb_reexec::{
    USB_REEXEC_FLAG, USB_REEXEC_MAX_BIN_BYTES, USB_REEXEC_MAX_OVERLAY_UNCOMPRESSED_BYTES,
    USB_REEXEC_SENTINEL_PATH, USB_REEXEC_STAGED_BIN_PATH, UsbReexecDecision, build_usb_reexec_argv,
    is_usb_reexec_active, stage_verified_overlay_mzd_boot_for_reexec,
    stage_verified_usb_mzd_boot_for_reexec, validate_stage2_arm32_static_elf,
};

use crate::sha256::Digest;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Default OS display label when `GL_FH_OS_NAME` is omitted.
pub const DEFAULT_OS_DISPLAY_NAME: &str = "<unnamed>";

/// Sanitize a display OS name for calm progress headers (printable ASCII, <= 40 chars).
pub fn sanitize_os_display_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii() && (0x20..=0x7e).contains(&(*c as u32)))
        .take(40)
        .collect();
    if cleaned.is_empty() {
        DEFAULT_OS_DISPLAY_NAME.to_string()
    } else {
        cleaned
    }
}

/// Parsed, strictly validated action specification from `/gl-fh/action.env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlashHelperConfig {
    /// Option 2A full Uninstall (or `MZD_RECOVERY/` resume) back to 0-byte-diff factory Stock
    /// (Sector 0 first -> tail `0xFE` -> exact 512 B MBR -> full `p1` restore -> `boot1` scrub),
    /// strictly inside Stock 3.0.35 PID 1.
    PathAUninstall {
        factory_sector0_path: PathBuf,
        os_name: String,
        scratch_dev: Option<String>,
        boot1_path: Option<PathBuf>,
        expected_stock_sha256: Option<Digest>,
    },
    /// Pure-Stock-3.0.35 Stage 2 interactive `mzd-boot` menu session on `/dev/fb0` (`#37`).
    Stage2Menu {
        initial_screen: crate::stage2_menu::Stage2InitialScreen,
        factory_sector0_path: Option<PathBuf>,
        boot1_path: Option<PathBuf>,
        expected_stock_sha256: Option<Digest>,
        carrier_bin_path: Option<PathBuf>,
        kexec_module_path: Option<PathBuf>,
        bench_stdin: bool,
        cancel_exits_to_stock: bool,
    },
}

/// Outcome summary returned by PID-1 `path-a-uninstall`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashHelperExecReport {
    pub action: &'static str,
    pub detail: String,
}

/// Return `true` iff this process was invoked directly as Stock 3.0.35 PID 1 via
/// `rdinit=/gl-flash-helper`, `rdinit=/mzd-boot`, or a verified USB PID-1 self-upgrade
/// (`mzd-boot-usb-exec`) with Linux `getpid() == 1`.
pub fn should_auto_run_pid1(argv0: Option<&str>) -> bool {
    let Some(a0) = argv0 else {
        return false;
    };
    let base = Path::new(a0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if base != "gl-flash-helper" && base != "mzd-boot" && base != "mzd-boot-usb-exec" {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: POSIX `getpid()` has no preconditions and always succeeds.
        unsafe { linux_sys::getpid() == 1 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Return `true` when `cfg` needs `/dev/mmcblk0*` eMMC block devices in PID-1 (`PathAUninstall`
/// or `Stage2Menu`).
pub fn needs_mmc_modules(cfg: &FlashHelperConfig) -> bool {
    matches!(
        cfg,
        FlashHelperConfig::PathAUninstall { .. } | FlashHelperConfig::Stage2Menu { .. }
    )
}

/// Return `true` when `cfg` requires active Renesas VIP SPI keepalive in PID-1 (`PathAUninstall`
/// and `Stage2Menu` both require active VIP keepalive).
pub fn requires_vip_keepalive(cfg: &FlashHelperConfig) -> bool {
    matches!(
        cfg,
        FlashHelperConfig::PathAUninstall { .. } | FlashHelperConfig::Stage2Menu { .. }
    )
}

/// Synchronously flush kernel VFS/FAT32 metadata caches (`sync(2)` on Linux) and, when a scratch
/// block device path is known, open it `O_RDONLY | O_NOFOLLOW | O_CLOEXEC` and execute `fsync(fd)`
/// (`blkdev_fsync` -> `blkdev_issue_flush` / USB SCSI `SYNCHRONIZE CACHE`).
///
/// Mandatory on Stock Linux `3.0.35` `vfat`: `fsync(dir_fd)` does NOT flush renamed FAT32
/// directory entries, FAT allocation tables, or USB SCSI write caches within `vm.dirty_expire_centisecs`
/// (30 s). Failing to flush before mutating eMMC MBR or `/dev/ffx00` allows a hard power cut to
/// commit eMMC while rolling `MZD_RECOVERY/journal.toml` backward on USB.
pub fn sync_scratch_media_device(scratch_dev: Option<&Path>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    linux_sys::sync_all_filesystems();

    let Some(dev) = scratch_dev else {
        return Ok(());
    };
    let meta = std::fs::symlink_metadata(dev).map_err(|e| {
        let msg = format!("lstat scratch device {}: {e}", dev.display());
        eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
        msg
    })?;
    if meta.file_type().is_symlink() {
        let msg = format!("refusing symlinked scratch device {}", dev.display());
        eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
        return Err(msg);
    }
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(dev)
        .map_err(|e| {
            let msg = format!("open scratch device {} O_RDONLY: {e}", dev.display());
            eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
            msg
        })?;
    if let Err(e) = f.sync_all() {
        // EINVAL (22) or EOPNOTSUPP (95 on Linux, 45 on macOS) means the underlying device does
        // not support explicit flush ioctls; log loudly while preserving `sync()`'s flush. Real
        // I/O or disconnect errors (EIO, ENODEV, ENXIO, EROFS, etc.) MUST fail closed!
        let raw = e.raw_os_error();
        let unsupported = if cfg!(target_os = "linux") {
            matches!(raw, Some(22) | Some(95))
        } else {
            matches!(raw, Some(22) | Some(45))
        };
        if unsupported {
            eprintln!(
                "GL_SCRATCH_SYNC_WARN: fsync({}) unsupported (errno={:?}): {e} (kernel sync() completed)",
                dev.display(),
                raw
            );
            return Ok(());
        }
        let msg = format!("fsync scratch device {}: {e}", dev.display());
        eprintln!("GL_SCRATCH_SYNC_ERR: {msg}");
        return Err(msg);
    }
    Ok(())
}
