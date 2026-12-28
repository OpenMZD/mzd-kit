// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware/OS platform abstraction (`ChainloadPlatform`) for safety interlocks,
//! storage quiesce/restore, and `SYS_init_module(oc_kexec.ko)` handoff.
//!
//! - On Linux (`#[cfg(target_os = "linux")]`), [`LinuxPlatform`] talks directly to
//!   sysfs Reverse GPIO (`/sys/class/gpio/Reverse/value` or `/sys/class/gpio/gpio43/value`,
//!   unexporting GPIO 43 immediately if `mzd-carrier` itself exported it so stock
//!   `cmu_io`/`vim_app` never sees `-EBUSY`), Linux `evdev` (`O_NONBLOCK` + `EVIOCGKEY`),
//!   `sync()` + `mount(MS_REMOUNT | MS_RDONLY)` on `/tmp/mnt/data_persist` (with RW
//!   restore on failed kexec or late Reverse abort), and `SYS_init_module` (ARM EABI #128,
//!   100% compatible with stock Mazda Connect Linux 3.0.35!).
//! - On macOS/non-Linux hosts, [`HostStubPlatform`] supports `dry-run` inspection while
//!   failing closed on missing explicit `--reverse-gpio` paths and live kexec.
//! - [`MockPlatform`] provides a deterministic, inspectable mock (including multi-step
//!   Reverse sequences for TOCTOU testing).

mod devmem;
mod gpio;
#[cfg(target_os = "linux")]
mod linux;
mod mock;
mod quiesce;
mod system_quiesce;
mod wdog;

pub use devmem::{read_vault_handoff_mem, write_vault_handoff_mem};
pub use gpio::{parse_gpio_value, resolve_gpio_active_low};
#[cfg(target_os = "linux")]
pub use linux::LinuxPlatform;
pub use mock::{MockPlatform, PlatformEvent};
pub use quiesce::{
    MountState, QuiesceOps, QuiesceRollbackState, QuiesceTarget, find_containing_mount,
    normalize_mount_path, parse_proc_mounts_state, plan_quiesce_targets, quiesce_mounts_with_ops,
    restore_mounts_with_ops,
};
#[cfg(target_os = "linux")]
pub(crate) use system_quiesce::LinuxProcessQuiesceOps;
pub use system_quiesce::{
    ProcessQuiesceOps, PuClientQuiesceGuard, SecondaryCpuOfflineGuard, discover_pu_client_pids,
    discover_secondary_cpu_online_paths, is_pid_fully_stopped_or_gone, is_pu_device_path,
    parse_proc_stat_state, parse_secondary_cpu_id,
};
pub use wdog::{
    IMX6Q_WDOG1_MAP_BYTES, IMX6Q_WDOG1_PHYS_BASE, IMX6Q_WDOG1_WCR_WARM_RESET,
    trigger_imx6q_wdog1_warm_reset,
};

use crate::manifest::EscapeHatch;
use crate::stager::{
    IbcEmuMode, PHYS_TRAMP, PreparedCachedPayload, StagedPayloadPlan, StagedSummary,
};
use crate::vault::PHYS_VAULT;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Bounded UTF-8 read for sysfs/procfs files (never allocates unbounded memory).
pub(super) fn read_bounded_to_string(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let mut raw = String::new();
    file.take(max_bytes + 1).read_to_string(&mut raw)?;
    if raw.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds {max_bytes}-byte limit", path.display()),
        ));
    }
    Ok(raw)
}

/// Verified handoff payload passed to [`ChainloadPlatform::kexec_load_module`].
///
/// `mzd-carrier` pins the verified `zImage || dtb` payload in userspace RAM, publishes
/// the 32-byte `"GLK2"` handoff descriptor at `0x37ff1000` via
/// [`ChainloadPlatform::stage_kernel_cached_v2`], and passes the tiny ~6 KiB `oc_kexec_jump.ko`
/// in `module_bytes` to `SYS_init_module`. The target kernel consumes bootargs from DTB
/// `chosen/bootargs`.
#[derive(Debug)]
pub struct KexecRequest<'a> {
    /// Exact verified bytes of `oc_kexec_jump.ko` (zero-TOCTOU).
    pub module_bytes: &'a [u8],
    pub module_path: &'a Path,
    pub kernel_path: &'a Path,
    pub dtb_path: &'a Path,
    pub initramfs_path: Option<&'a Path>,
    pub cmdline: Option<&'a str>,
    pub module_params: &'a str,
}

/// Errors produced by hardware interlock checks, storage quiesce, staging, or `SYS_init_module`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformError {
    ReverseProbe(String),
    EscapeProbe(String),
    StorageQuiesce(String),
    KernelStaging(String),
    KexecFailed(String),
    UnsupportedHost(String),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReverseProbe(s) => write!(f, "reverse GPIO probe failed: {s}"),
            Self::EscapeProbe(s) => write!(f, "escape hatch probe failed: {s}"),
            Self::StorageQuiesce(s) => write!(f, "storage quiesce failed: {s}"),
            Self::KernelStaging(s) => write!(f, "DDR3 kernel+dtb staging failed: {s}"),
            Self::KexecFailed(s) => write!(f, "kexec init_module failed: {s}"),
            Self::UnsupportedHost(s) => write!(f, "unsupported host platform: {s}"),
        }
    }
}

impl std::error::Error for PlatformError {}

/// Testable boundary between chainloader logic and OS/hardware primitives.
pub trait ChainloadPlatform {
    /// Check hardware Reverse gear GPIO (FMVSS 111).
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError>;

    /// Check whether the configured early-boot escape hatch (e.g. `hold-back`) is asserted.
    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError>;

    /// Flush caches (`sync()`) and remount writable carrier storage (`/tmp/mnt/data_persist`)
    /// read-only (`MS_REMOUNT | MS_RDONLY`).
    fn quiesce_storage(&mut self) -> Result<(), PlatformError>;

    /// Best-effort rollback: if `quiesce_storage()` flipped `quiesce_mount_path` from RW to RO,
    /// remount it back RW before falling through to stock Mazda Connect (e.g., if `SYS_init_module`
    /// returned an error or a late Reverse check aborted handoff).
    fn restore_storage(&mut self) -> Result<(), PlatformError>;

    /// Cached `GLK2` staging (#45): pins the assembled `zImage || dtb` payload in userspace
    /// RAM (`mlock`) and writes only the 32-byte `"GLK2"` descriptor at `0x37ff1000` so
    /// `oc_kexec_jump.ko` streams it into `MT_DEVICE_CACHED` DDR3 via `__copy_from_user`.
    fn stage_kernel_cached_v2(
        &mut self,
        _prepared: PreparedCachedPayload,
        _plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "GLK2 cached staging requires Linux ARMv7".to_string(),
        ))
    }

    /// Best-effort rollback: invalidate `hdr[0..8] = 0` at `0x37ff1000` so no stale `"GLK2"`
    /// magic remains in DDR3 on a late Reverse abort or failed `SYS_init_module`.
    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError>;

    /// Best-effort stage `<8 KiB` `GLV1` RAM vault at `0x37ff2000` (or zero-scrub the slot
    /// if no valid vault cache is present). Non-fatal by design (Linux 7 falls back to `/dev/sda4`).
    /// Returns number of validated `GLV1` bytes staged (`0` if empty/scrubbed).
    fn stage_vault_for_boot(&mut self, _boot_dir: &Path) -> Result<usize, PlatformError> {
        Ok(0)
    }

    /// Best-effort rollback: zero-scrub the 8 KiB `GLV1` RAM vault slot (`0x37ff2000..0x37ff3fff`)
    /// so secret pairing keys never remain in DDR3 when falling through to stock Mazda Connect.
    fn clear_staged_vault(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    /// Load and execute the verified kexec module via `SYS_init_module`.
    /// On real silicon, a successful jump does not return.
    fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError>;

    /// Return the active Gate 2A RAM-only IBC 1.68.21 emulation mode (default `Disabled`).
    fn ibc_emu_mode(&self) -> IbcEmuMode {
        IbcEmuMode::Disabled
    }

    /// Optional extra kernel cmdline tokens appended into the staged DTB's `/chosen/bootargs`
    /// in memory before `GLK2` handoff (e.g. `mzd_boot.stock_pid1=1` for Stock OEM -> PID-1
    /// Flash-Helper handoff, without mutating the verified DTB file on USB).
    fn extra_cmdline(&self) -> Option<&str> {
        None
    }

    /// When `true` (`--no-bootloop-track`), bypass reading, checking, and mutating
    /// `cmu-boot.state` so explicit interactive user launches (`Try` / `Install` clicks from
    /// Stock OEM prompt) never trigger or burn anti-bootloop attempts. Unattended cold-boot
    /// chainloading MUST leave this `false`.
    fn skip_bootloop_tracking(&self) -> bool {
        false
    }
}

/// Polarity policy for the Reverse gear GPIO (`DI_VIP_SHIFTR`, GPIO 43).
///
/// Hardware truth (`docs/mazda-gen1-hardware.md` §8.2 5-way double-inversion proof):
/// - Raw hardware `GPIO43` (`DI_VIP_SHIFTR`) is **active-HIGH** (`0` = Park, `1` = Reverse).
/// - Stock Mazda 3.0.35 exports `/sys/class/gpio/Reverse` with `active_low = 1`, inverting
///   `/sys/class/gpio/Reverse/value` to **active-low** (`1` = Park, `0` = Reverse).
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ReversePolarity {
    /// Inspect sibling sysfs `active_low` (`"1"` -> active-low, `"0"` -> raw active-HIGH)
    /// automatically, falling back to active-HIGH for raw `gpio<digits>` nodes or
    /// `default_active_low` otherwise.
    Auto { default_active_low: bool },
    /// Explicitly force active-low (`0` = Reverse, `1` = Park), overriding sysfs `active_low`.
    ActiveLow,
    /// Explicitly force active-HIGH (`1` = Reverse, `0` = Park), overriding sysfs `active_low`.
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

/// Configuration for the platform hardware probe paths (used by both Linux and host stub).
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    /// Candidate sysfs GPIO value paths for Reverse sense (`DI_VIP_SHIFTR`, GPIO 43).
    pub reverse_gpio_paths: Vec<PathBuf>,
    /// True if caller explicitly passed `--reverse-gpio` / `GREENLIGHT_BOOT_REVERSE_GPIO_PATH`.
    pub explicit_reverse_gpio: bool,
    /// Optional sysfs GPIO number to temporarily export if none of `reverse_gpio_paths` exist yet.
    pub reverse_gpio_export_num: Option<u32>,
    /// Polarity policy for Reverse GPIO (`Auto` inspects sibling sysfs `active_low`; explicit
    /// `ActiveLow` / `ActiveHigh` overrides sysfs).
    pub reverse_polarity: ReversePolarity,
    /// Optional flag files that trigger the `hold-back` escape hatch if present.
    pub escape_flag_paths: Vec<PathBuf>,
    /// Input device directory scanned with `EVIOCGKEY` on Linux for `hold-back`.
    pub input_dev_dir: PathBuf,
    /// Linux `EV_KEY` keycodes treated as the Commander "Back" button (`KEY_BACK=158`, `KEY_BACKSPACE=14`, `KEY_ESC=1`).
    pub escape_keycodes: Vec<u16>,
    /// Writable stock mountpoint to remount read-only before kexec.
    pub quiesce_mount_path: PathBuf,
    /// Optional `CMUBOOT` boot directory whose containing non-root mountpoint is strictly
    /// remounted read-only before kexec (populated automatically by `mzd-carrier boot`).
    pub boot_mount_path: Option<PathBuf>,
    /// Allow `EBUSY` fallback (`FIFREEZE` + double `sync()`) on `quiesce_mount_path` when a stock
    /// daemon already holds an open writable fd (e.g. Stock Mazda `sm_svclauncher` `reflash.log`
    /// on `/tmp/mnt/data_persist`). Non-`EBUSY` errors and `boot_mount_path` always fail closed.
    pub tolerate_busy_stock_quiesce: bool,
    /// Path to `/proc/mounts` for verifying whether `quiesce_mount_path` is mounted.
    pub proc_mounts_path: PathBuf,
    /// Carrier physical-memory device used by `KexecMode::Staged` (`/dev/mem` on Mazda Linux 3.0.35).
    pub dev_mem_path: PathBuf,
    /// Physical base offset mapped in `dev_mem_path` (default `PHYS_TRAMP = 0x37ff0000`).
    pub dev_mem_phys_offset: u64,
    /// Sysfs CPU topology directory scanned for secondary-CPU hotplug offline (`cpu[1..N]/online`)
    /// prior to `SYS_init_module` so secondary cores exit Cortex-A9 SCU coherency cleanly before
    /// `oc_kexec_jump.ko` asserts `SRC_SCR.CORE1_ENABLE = 0`.
    pub cpu_sysfs_dir: PathBuf,
    /// Procfs root scanned prior to `SYS_init_module` to `SIGSTOP` + drain active PU-domain
    /// (`/dev/galcore`, `/dev/graphics/galcore`, `/dev/mxc_vpu`) userspace clients so GC2000/VPU
    /// AXI bursts drain idle before `oc_kexec_jump.ko` asserts PU reset & GPC power-gate.
    pub proc_dir: PathBuf,
    /// Optional explicit pre-packed `<8 KiB` `GLV1` vault cache file (`mzd-vault.bin`).
    /// When `None`, `stage_vault_for_boot` auto-checks `<boot_dir>/mzd-vault.bin`
    /// (falling back read-only to legacy `<boot_dir>/greenlight-vault.bin`).
    pub vault_file: Option<PathBuf>,
    /// Optional `GL_DATA` directory to pack into `<8 KiB` `GLV1` RAM vault if no pre-packed
    /// `vault_file` is present.
    pub vault_dir: Option<PathBuf>,
    /// Physical offset for the 8 KiB `GLV1` vault slot (default `PHYS_VAULT = 0x37ff2000`).
    pub vault_phys_offset: u64,
    /// Opt-in Gate 2A RAM-only IBC 1.68.21 emulation mode (`Disabled` in normal boots).
    pub ibc_emu_mode: IbcEmuMode,
    /// Optional extra kernel cmdline tokens appended into staged DTB `/chosen/bootargs` in RAM.
    pub extra_cmdline: Option<String>,
    /// Bypass `cmu-boot.state` anti-bootloop checks and writes (opt-in `--no-bootloop-track` for
    /// explicit interactive user clicks; always `false` for unattended cold-boot hooks).
    pub skip_bootloop_tracking: bool,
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
                PathBuf::from("/tmp/greenlight-escape-hatch"),
                PathBuf::from("/run/greenlight-escape-hatch"),
            ],
            input_dev_dir: PathBuf::from("/dev/input"),
            escape_keycodes: vec![158, 14, 1], // KEY_BACK, KEY_BACKSPACE, KEY_ESC
            quiesce_mount_path: PathBuf::from("/tmp/mnt/data_persist"),
            boot_mount_path: None,
            tolerate_busy_stock_quiesce: true,
            proc_mounts_path: PathBuf::from("/proc/mounts"),
            dev_mem_path: PathBuf::from("/dev/mem"),
            dev_mem_phys_offset: PHYS_TRAMP,
            cpu_sysfs_dir: PathBuf::from("/sys/devices/system/cpu"),
            proc_dir: PathBuf::from("/proc"),
            vault_file: None,
            vault_dir: None,
            vault_phys_offset: PHYS_VAULT,
            ibc_emu_mode: IbcEmuMode::Disabled,
            extra_cmdline: None,
            skip_bootloop_tracking: false,
        }
    }
}

/// Construct the native platform implementation for the current OS.
pub fn native_platform(cfg: PlatformConfig) -> Box<dyn ChainloadPlatform> {
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxPlatform::new(cfg))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(HostStubPlatform::new(cfg))
    }
}

/// Non-Linux host stub (macOS/desktop): allows `dry-run` testing against local files
/// while failing closed on missing explicit `--reverse-gpio` paths and live kexec.
#[cfg(not(target_os = "linux"))]
pub struct HostStubPlatform {
    cfg: PlatformConfig,
}

#[cfg(not(target_os = "linux"))]
impl HostStubPlatform {
    pub fn new(cfg: PlatformConfig) -> Self {
        Self { cfg }
    }
}

#[cfg(not(target_os = "linux"))]
impl ChainloadPlatform for HostStubPlatform {
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        let explicit_override = self.cfg.reverse_polarity.explicit_override();
        let default_active_low = self.cfg.reverse_polarity.default_active_low();
        for path in &self.cfg.reverse_gpio_paths {
            if path.exists() {
                let raw = read_bounded_to_string(path, 64).map_err(|e| {
                    PlatformError::ReverseProbe(format!("failed reading {}: {e}", path.display()))
                })?;
                let eff_active_low =
                    resolve_gpio_active_low(path, default_active_low, explicit_override)
                        .map_err(PlatformError::ReverseProbe)?;
                return parse_gpio_value(&raw, eff_active_low)
                    .map_err(|e| PlatformError::ReverseProbe(format!("{}: {e}", path.display())));
            }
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

    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        match hatch {
            EscapeHatch::None => Ok(false),
            EscapeHatch::HoldBack => {
                if std::env::var("MZD_ESCAPE_HATCH").as_deref() == Ok("1")
                    || std::env::var("GREENLIGHT_ESCAPE_HATCH").as_deref() == Ok("1")
                {
                    return Ok(true);
                }
                Ok(self.cfg.escape_flag_paths.iter().any(|p| p.exists()))
            }
        }
    }

    fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "storage quiesce (MS_REMOUNT|MS_RDONLY) requires Linux".to_string(),
        ))
    }

    fn restore_storage(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn kexec_load_module(&mut self, _req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        Err(PlatformError::UnsupportedHost(
            "SYS_init_module kexec handoff requires Linux ARMv7".to_string(),
        ))
    }

    fn ibc_emu_mode(&self) -> IbcEmuMode {
        self.cfg.ibc_emu_mode
    }

    fn extra_cmdline(&self) -> Option<&str> {
        self.cfg.extra_cmdline.as_deref()
    }

    fn skip_bootloop_tracking(&self) -> bool {
        self.cfg.skip_bootloop_tracking
    }
}
