// SPDX-License-Identifier: GPL-3.0-or-later
//! Concrete carrier hardware/OS platform (`CarrierPlatform`) for safety interlocks,
//! storage quiesce/restore, `GLK2` DDR3 staging, and `SYS_init_module(oc_kexec_jump.ko)` handoff.

mod devmem;
#[cfg(target_os = "linux")]
mod linux;
mod quiesce;
mod system_quiesce;
mod wdog;

pub use mzd_boot_kexec::kexec::{parse_gpio_value, resolve_gpio_active_low};
pub use quiesce::{
    MountState, QuiesceRollbackState, QuiesceTarget, find_containing_mount, normalize_mount_path,
    parse_proc_mounts_state, plan_quiesce_targets,
};
pub use system_quiesce::{
    SecondaryCpuOfflineGuard, discover_pu_client_pids, discover_secondary_cpu_online_paths,
    is_pid_fully_stopped_or_gone, is_pu_device_path, parse_proc_stat_state, parse_secondary_cpu_id,
};
pub use wdog::{
    IMX6Q_WDOG1_MAP_BYTES, IMX6Q_WDOG1_PHYS_BASE, IMX6Q_WDOG1_WCR_WARM_RESET,
    trigger_imx6q_wdog1_warm_reset,
};

use crate::manifest::EscapeHatch;
#[cfg(not(target_os = "linux"))]
use crate::stager::{PreparedCachedPayload, StagedPayloadPlan, StagedSummary};
use std::io;
use std::path::{Path, PathBuf};

/// Bounded UTF-8 read for sysfs/procfs virtual files (`O_NOFOLLOW | O_CLOEXEC`).
pub(super) fn read_virtual_utf8_bounded(path: &Path, max_bytes: usize) -> io::Result<String> {
    let raw = mzd_boot_kexec::toob::read_virtual_file_bounded(path, max_bytes as u64)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.0))?;
    String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Verified handoff payload passed to [`CarrierPlatform::kexec_load_module`].
#[derive(Debug)]
pub struct KexecRequest<'a> {
    /// Exact verified bytes of `oc_kexec_jump.ko` (zero-TOCTOU).
    pub module_bytes: &'a [u8],
    pub module_path: &'a Path,
    pub module_params: &'a str,
}

/// Errors produced by hardware interlock checks, storage quiesce, staging, or `SYS_init_module`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    #[error("reverse GPIO probe failed: {0}")]
    ReverseProbe(String),
    #[error("escape hatch probe failed: {0}")]
    EscapeProbe(String),
    #[error("storage quiesce failed: {0}")]
    StorageQuiesce(String),
    #[error("DDR3 kernel+dtb staging failed: {0}")]
    KernelStaging(String),
    #[error("kexec init_module failed: {0}")]
    KexecFailed(String),
    #[error("unsupported host platform: {0}")]
    UnsupportedHost(String),
}

/// Polarity policy for the Reverse gear GPIO (`DI_VIP_SHIFTR`, GPIO 43).
///
/// Hardware truth (`docs/mazda-gen1-hardware.md`):
/// - Raw hardware `GPIO43` (`DI_VIP_SHIFTR`) is **active-HIGH** (`0` = Park, `1` = Reverse).
/// - Stock Mazda 3.0.35 exports `/sys/class/gpio/Reverse` with `active_low = 1`, inverting
///   `/sys/class/gpio/Reverse/value` to **active-low** (`1` = Park, `0` = Reverse).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ReversePolarity {
    Auto { default_active_low: bool },
    ActiveLow,
    ActiveHigh,
}

impl Default for ReversePolarity {
    fn default() -> Self {
        Self::Auto {
            default_active_low: true,
        }
    }
}

impl ReversePolarity {
    pub fn default_active_low(self) -> bool {
        match self {
            Self::Auto { default_active_low } => default_active_low,
            Self::ActiveLow => true,
            Self::ActiveHigh => false,
        }
    }

    pub fn explicit_override(self) -> Option<bool> {
        match self {
            Self::Auto { .. } => None,
            Self::ActiveLow => Some(true),
            Self::ActiveHigh => Some(false),
        }
    }
}

/// Configuration for the platform hardware probe paths.
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    /// Candidate sysfs GPIO value paths for Reverse sense (`DI_VIP_SHIFTR`, GPIO 43).
    pub reverse_gpio_paths: Vec<PathBuf>,
    /// True if caller explicitly passed `--reverse-gpio` / `MZD_CARRIER_REVERSE_GPIO_PATH`.
    pub explicit_reverse_gpio: bool,
    /// Optional sysfs GPIO number to temporarily export if none of `reverse_gpio_paths` exist yet.
    pub reverse_gpio_export_num: Option<u32>,
    /// Polarity policy for Reverse GPIO.
    pub reverse_polarity: ReversePolarity,
    /// Optional flag files that trigger the `hold-back` escape hatch if present.
    pub escape_flag_paths: Vec<PathBuf>,
    /// Input device directory scanned with `EVIOCGKEY` on Linux for `hold-back`.
    pub input_dev_dir: PathBuf,
    /// Linux `EV_KEY` keycodes treated as Commander "Back" (`KEY_BACK=158`, `KEY_BACKSPACE=14`, `KEY_ESC=1`).
    pub escape_keycodes: Vec<u16>,
    /// Writable stock mountpoint to remount read-only before kexec.
    pub quiesce_mount_path: PathBuf,
    /// Optional `CMUBOOT` boot directory whose containing non-root mountpoint is strictly
    /// remounted read-only before kexec.
    pub boot_mount_path: Option<PathBuf>,
    /// Allow `EBUSY` fallback (double `sync()`) on `quiesce_mount_path` when Stock
    /// `sm_svclauncher` holds an open writable fd on `/tmp/mnt/data_persist`.
    pub tolerate_busy_stock_quiesce: bool,
    /// Path to `/proc/mounts` for verifying whether `quiesce_mount_path` is mounted.
    pub proc_mounts_path: PathBuf,
    /// Sysfs CPU topology directory scanned for secondary-CPU hotplug offline (`cpu[1..N]/online`).
    pub cpu_sysfs_dir: PathBuf,
    /// Procfs root scanned prior to `SYS_init_module` for kallsyms ABI gate and PU/LVDS quiesce.
    pub proc_dir: PathBuf,
    /// Optional extra kernel cmdline tokens appended into staged DTB `/chosen/bootargs` in RAM.
    pub extra_cmdline: Option<String>,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            reverse_gpio_paths: vec![
                PathBuf::from("/sys/class/gpio/Reverse/value"),
                PathBuf::from("/sys/class/gpio/gpio43/value"),
            ],
            explicit_reverse_gpio: false,
            reverse_gpio_export_num: Some(43),
            reverse_polarity: ReversePolarity::default(),
            escape_flag_paths: vec![
                PathBuf::from("/tmp/mzd-escape-hatch"),
                PathBuf::from("/run/mzd-escape-hatch"),
            ],
            input_dev_dir: PathBuf::from("/dev/input"),
            escape_keycodes: vec![158, 14, 1],
            quiesce_mount_path: PathBuf::from("/tmp/mnt/data_persist"),
            boot_mount_path: None,
            tolerate_busy_stock_quiesce: true,
            proc_mounts_path: PathBuf::from("/proc/mounts"),
            cpu_sysfs_dir: PathBuf::from("/sys/devices/system/cpu"),
            proc_dir: PathBuf::from("/proc"),
            extra_cmdline: None,
        }
    }
}

/// Concrete carrier platform driving safety interlocks, storage quiesce, `GLK2` DDR3 staging,
/// and `SYS_init_module` on Linux (and read-only `dry-run` probes on non-Linux hosts).
pub struct CarrierPlatform {
    cfg: PlatformConfig,
    #[cfg(target_os = "linux")]
    quiesce_rollback: QuiesceRollbackState,
    #[cfg(target_os = "linux")]
    staged_in_ram: bool,
    #[cfg(target_os = "linux")]
    pinned_v2_payload: Option<linux::PinnedStagePayload>,
}

impl CarrierPlatform {
    pub fn new(cfg: PlatformConfig) -> Self {
        Self {
            cfg,
            #[cfg(target_os = "linux")]
            quiesce_rollback: QuiesceRollbackState::default(),
            #[cfg(target_os = "linux")]
            staged_in_ram: false,
            #[cfg(target_os = "linux")]
            pinned_v2_payload: None,
        }
    }

    pub fn extra_cmdline(&self) -> Option<&str> {
        self.cfg.extra_cmdline.as_deref()
    }

    /// Read any existing candidate Reverse GPIO path (shared by Linux and non-Linux dry-run).
    pub(super) fn read_existing_reverse_gpio(&self) -> Result<Option<bool>, PlatformError> {
        let explicit_override = self.cfg.reverse_polarity.explicit_override();
        let default_active_low = self.cfg.reverse_polarity.default_active_low();
        for path in &self.cfg.reverse_gpio_paths {
            if path.exists() {
                let raw = read_virtual_utf8_bounded(path, 64).map_err(|e| {
                    PlatformError::ReverseProbe(format!("failed reading {}: {e}", path.display()))
                })?;
                let eff_active_low =
                    resolve_gpio_active_low(path, default_active_low, explicit_override)
                        .map_err(|e| PlatformError::ReverseProbe(e.to_string()))?;
                return parse_gpio_value(&raw, eff_active_low)
                    .map(Some)
                    .map_err(|e| PlatformError::ReverseProbe(format!("{}: {e}", path.display())));
            }
        }
        Ok(None)
    }

    pub(super) fn is_escape_flag_or_env_set(&self, hatch: EscapeHatch) -> bool {
        match hatch {
            EscapeHatch::None => false,
            EscapeHatch::HoldBack => {
                std::env::var("MZD_ESCAPE_HATCH").as_deref() == Ok("1")
                    || self.cfg.escape_flag_paths.iter().any(|p| p.exists())
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        if let Some(engaged) = self.read_existing_reverse_gpio()? {
            return Ok(engaged);
        }
        if self.cfg.explicit_reverse_gpio {
            let tried: Vec<String> = self
                .cfg
                .reverse_gpio_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            return Err(PlatformError::ReverseProbe(format!(
                "explicit Reverse GPIO path not found: {}",
                tried.join(", ")
            )));
        }
        Ok(false)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        Ok(self.is_escape_flag_or_env_set(hatch))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "storage quiesce (MS_REMOUNT|MS_RDONLY) requires Linux".to_string(),
        ))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn restore_storage(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn stage_kernel_cached_v2(
        &mut self,
        _prepared: PreparedCachedPayload,
        _plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "GLK2 cached staging requires Linux ARMv7".to_string(),
        ))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub fn kexec_load_module(&mut self, _req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "SYS_init_module kexec handoff requires Linux ARMv7".to_string(),
        ))
    }
}
