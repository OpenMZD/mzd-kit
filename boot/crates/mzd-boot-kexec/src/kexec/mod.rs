// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux ARMv7 `SYS_kexec_load` planner, hardware-quiesce shim, Stock escape,
//! and Fast USB Live-CD Dev Boot override engine.
//!
//! Zero internal flash writes occur in this module. The only `unsafe` blocks are
//! strictly confined to `#[cfg(target_os = "linux")]` syscall boundaries in
//! `linux_ffi` and `usb_scan` for:
//! - `SYS_kexec_load` and `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)`
//! - `sync()`
//! - read-only `ioctl(BLKFLSBUF)` (eMMC `PARTITION_ACCESS=0` cache-drop read),
//!   `ioctl(TCGETS/TCSETS)` + `write()` (LVDS PWM=0 blanking), and
//!   `ioctl(EVIOCGKEY)` (Commander Back button escape hatch)
//! - strictly read-only removable USB `mount(MS_RDONLY|MS_NOSUID|MS_NODEV|MS_NOEXEC)`
//!   and `umount2()`.

mod bundle;
mod linux_ffi;
mod live_usb;
mod mzd_bundle;
mod planner;
mod shim;
#[cfg(test)]
mod tests;
mod usb_scan;

pub use bundle::{
    ensure_internal_fastboot_cmdline, validate_install_initramfs_magic, RetainedBundlePayloads,
    VerifiedBundleReport,
};
#[cfg(not(target_os = "linux"))]
pub use linux_ffi::HostStubKexecTransport;
#[cfg(target_os = "linux")]
pub use linux_ffi::LinuxKexecTransport;
pub use linux_ffi::{
    blank_lvds_backlight_best_effort, native_kexec_transport, switch_emmc_to_user_area,
    LVDS_BACKLIGHT_BLANK_CMD,
};
pub use live_usb::{
    cmdline_has_token, is_escape_hatch_triggered, is_removable_usb_block_name, parse_gpio_value,
    probe_reverse_engaged, run_live_usb_override, unescape_proc_mounts_field, usb_parent_disk_name,
};
pub use mzd_bundle::{
    discover_mzd_bundles_in_dir, is_mzd_bundle_path, read_mzd_bundle_manifest, verify_mzd_bundle,
    verify_mzd_bundle_cancellable, MzdBundleReader, BUNDLE_README_TEXT, MAX_DISCOVERED_MZD_BUNDLES,
};
pub use planner::{
    align_up_page, plan_linux_kexec, plan_stock_kexec, plan_stock_kexec_from_toob_file,
    validate_kexec_segments,
};
pub use shim::{build_arm_kexec_shim, build_ibc_atags_page, ARM_SHIM_BYTES};

use crate::manifest::LiveUsbManifest;
use crate::sha256::Digest;
use std::path::PathBuf;

/// ARMv7 page alignment required by Linux `kernel/kexec_core.c`.
pub const KEXEC_PAGE_SIZE: usize = 4096;
/// i.MX6Q DDR3 physical base address (`1 GiB`: `0x1000_0000..0x5000_0000`).
pub const PHYS_DRAM_BASE: u32 = 0x1000_0000;
/// Exclusive physical end of i.MX6Q 1 GiB DDR3 bank (`0x5000_0000`).
pub const PHYS_DRAM_END: u32 = 0x5000_0000;
/// Page-aligned physical base for Stock IBC ATAGS (`0x1000_0000`, ATAGS at `+0x100`).
pub const PHYS_ATAGS_PAGE: u32 = 0x1000_0000;
/// Byte offset of IBC ATAGS inside Segment 0 (`0x1000_0100`).
pub const ATAGS_PAGE_OFFSET: usize = 0x100;
/// Exact physical address of IBC ATAGS (`0x1000_0100`).
pub const PHYS_ATAGS_ADDR: u32 = PHYS_ATAGS_PAGE + ATAGS_PAGE_OFFSET as u32;
/// Page-aligned physical entry address for the 1128-byte ARMv7 hardware-quiesce shim.
pub const PHYS_SHIM_PAGE: u32 = 0x1000_3000;

/// Stock 3.0.35 `zImage` physical load address (`bank[0].start + 0x8000`).
pub const PHYS_STOCK_ZIMAGE: u32 = 0x1000_8000;
/// Stock 3.0.35 `initrd` physical load address (`bank[0].start + 0x800000`).
pub const PHYS_STOCK_INITRD: u32 = 0x1080_0000;

/// Fast USB Live-CD Linux `zImage || patched_dtb` physical load address (`0x1200_0000`).
/// Satisfies `(0x1200_0000 & 0xF800_0000) == 0x1000_0000` (`CONFIG_AUTO_ZRELADDR`) and leaves
/// `96 MiB` strictly below `lvds_fb0` (`0x1800_0000..0x1830_0000`).
pub const PHYS_LINUX_ZIMAGE: u32 = 0x1200_0000;
/// Reserved `lvds_fb0` framebuffer window (`0x1800_0000..0x1830_0000`) — never overlapped.
pub const PHYS_LVDS_FB0_START: u32 = 0x1800_0000;
pub const PHYS_LVDS_FB0_END: u32 = 0x1830_0000;
/// Patched DTB physical load address passed in `r2` (`0x1B00_0000`, strictly above `lvds_fb0`).
pub const PHYS_LINUX_DTB: u32 = 0x1B00_0000;
/// Optional separate Live-USB `initramfs` physical load address (`0x1C00_0000`, up to `64 MiB`).
pub const PHYS_LINUX_INITRD: u32 = 0x1C00_0000;
/// Reserved `kexec_vault` window (`0x37FF_2000..0x37FF_4000`) — never overlapped.
pub const PHYS_KEXEC_VAULT_START: u32 = 0x37FF_2000;
pub const PHYS_KEXEC_VAULT_END: u32 = 0x37FF_4000;

/// Device-Tree machine type (`~0`) passed in `r1` for modern Linux ARM DT boot.
pub const DT_BOOT_MACH_TYPE: u32 = 0xFFFF_FFFF;
/// Default Mazda Gen-1 `MACH_TYPE_MX6Q_ARM2` passed in `r1` by IBC 1.68.21 (`3837`).
pub const DEFAULT_STOCK_MACH_TYPE: u32 = 0x0000_0efd;
/// Default `ATAG_REVISION` emitted by IBC 1.68.21 (`0x00063000`, i.MX6Q).
pub const DEFAULT_STOCK_ATAG_REVISION: u32 = 0x0006_3000;
/// Default DDR3 bank size (`1 GiB`).
pub const DEFAULT_STOCK_MEM_SIZE_BYTES: u32 = 0x4000_0000;

/// Maximum Stock `zImage` size when `initrd` is loaded at `0x1080_0000` (`8 MiB - 32 KiB`).
pub const MAX_STOCK_ZIMAGE_WITH_INITRD: usize = (PHYS_STOCK_INITRD - PHYS_STOCK_ZIMAGE) as usize;
/// Maximum Stock `zImage` size when no separate `initrd` is loaded (`24 MiB`).
pub const MAX_STOCK_ZIMAGE_SOLO: usize = 24 * 1024 * 1024;
/// Maximum Stock `initrd` size (`32 MiB`).
pub const MAX_STOCK_INITRD_BYTES: usize = 32 * 1024 * 1024;
/// Maximum Live-USB separate `initramfs` size (`64 MiB`, ending at `0x2000_0000`).
pub const MAX_LINUX_INITRD_BYTES: usize = 64 * 1024 * 1024;
/// Maximum Live-USB DTB size (`2 MiB`, strictly below `0x1C00_0000`).
pub const MAX_LINUX_DTB_BYTES: usize = 2 * 1024 * 1024;
/// Maximum Stock ATAG cmdline length (`1024` bytes).
pub const MAX_STOCK_CMDLINE_BYTES: usize = 1024;

/// Kernel command-line loop guard appended to every Live-USB kexec'd kernel.
pub const LIVE_USB_CMDLINE_GUARD: &str = "mzd_boot.live_usb=1";

/// Default path to preserved Stock `ffx00` backup inside the internal OS image.
pub const DEFAULT_STOCK_TOOB_PATH: &str = "/lib/stock/ffx00-stock.bin";
/// Default internal eMMC user-area device node for `PARTITION_ACCESS=0` restore.
pub const DEFAULT_EMMC_USER_DEV: &str = "/dev/mmcblk0";

/// `uapi/linux/kexec.h`: `KEXEC_ARCH_ARM = (40 << 16)`.
pub const KEXEC_ARCH_ARM: usize = 40 << 16;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC1`.
pub const LINUX_REBOOT_MAGIC1: u32 = 0xfee1_dead;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC2`.
pub const LINUX_REBOOT_MAGIC2: u32 = 672_274_793;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_CMD_KEXEC`.
pub const LINUX_REBOOT_CMD_KEXEC: u32 = 0x4558_4543;

/// Standard ARM ATAG constants (`arch/arm/include/uapi/asm/setup.h`).
pub const ATAG_NONE: u32 = 0x0000_0000;
pub const ATAG_CORE: u32 = 0x5441_0001;
pub const ATAG_MEM: u32 = 0x5441_0002;
pub const ATAG_RAMDISK: u32 = 0x5441_0004;
pub const ATAG_REVISION: u32 = 0x5441_0007;
pub const ATAG_CMDLINE: u32 = 0x5441_0009;
pub const ATAG_INITRD2: u32 = 0x5442_0005;

/// Errors produced while planning or executing kexec / Live-USB override.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KexecError {
    #[error("invalid kexec input: {0}")]
    InvalidInput(String),
    #[error("kexec integrity check failed: {0}")]
    IntegrityMismatch(String),
    #[error("kexec I/O error: {0}")]
    Io(String),
    #[error("kexec syscall failed: {0}")]
    Syscall(String),
    #[error("unsupported host: {0}")]
    UnsupportedHost(String),
    #[error("kexec verification cancelled")]
    Cancelled,
}

/// One validated, page-aligned `SYS_kexec_load` segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KexecSegmentSpec {
    pub name: &'static str,
    pub phys_addr: u32,
    pub mem_size: usize,
    pub data: Vec<u8>,
}

/// Target boot mode of a [`KexecPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KexecTarget {
    LinuxDeviceTree,
    StockAtags,
}

/// Fully validated, page-aligned, non-overlapping ARMv7 kexec load plan.
#[derive(Debug, Clone)]
pub struct KexecPlan {
    pub target: KexecTarget,
    pub entry_phys: u32,
    pub arch_flags: usize,
    pub mach_type: u32,
    pub arg_phys: u32,
    pub kernel_phys: u32,
    pub kernel_sha256: Digest,
    pub dtb_sha256: Option<Digest>,
    pub initrd_sha256: Option<Digest>,
    pub segments: Vec<KexecSegmentSpec>,
}

/// Options controlling [`run_live_usb_override`].
#[derive(Debug, Clone)]
pub struct LiveUsbOptions {
    /// Explicit single `.mzd` OS bundle file (takes precedence over `usb_dir` and `scan_dev`).
    pub bundle: Option<PathBuf>,
    /// Explicit mounted USB directory (skips block-device scanning when set).
    pub usb_dir: Option<PathBuf>,
    /// Scan removable `/dev/sd[a-z][0-9]*` block devices when `usb_dir` is `None`.
    pub scan_dev: bool,
    /// Maximum polling time in milliseconds while waiting for a USB stick to enumerate.
    pub poll_ms: u64,
    /// Path to `/proc/cmdline` (injectable for deterministic tests).
    pub cmdline_path: PathBuf,
    /// Path to preserved Stock `ffx00` backup image for `boot-stock` / `hold-back` escape.
    pub stock_toob_path: PathBuf,
    /// Optional explicit Reverse GPIO path (injectable for tests).
    pub reverse_gpio_path: Option<PathBuf>,
    /// Optional explicit Reverse GPIO polarity override.
    pub reverse_active_low: Option<bool>,
    /// Optional extra escape-hatch flag paths (for testing `hold-back`).
    pub extra_escape_flags: Vec<PathBuf>,
    /// Probe `/dev/input/event*` via `EVIOCGKEY` on Linux for Commander Back button.
    pub probe_evdev: bool,
    /// Stage & validate everything without calling `SYS_kexec_load` or `reboot`.
    pub dry_run: bool,
    /// Call `SYS_kexec_load` without calling `reboot(KEXEC)` (for diagnostics).
    pub load_only: bool,
}

impl Default for LiveUsbOptions {
    fn default() -> Self {
        Self {
            bundle: None,
            usb_dir: None,
            scan_dev: false,
            poll_ms: 0,
            cmdline_path: PathBuf::from("/proc/cmdline"),
            stock_toob_path: PathBuf::from(DEFAULT_STOCK_TOOB_PATH),
            reverse_gpio_path: None,
            reverse_active_low: None,
            extra_escape_flags: Vec::new(),
            probe_evdev: true,
            dry_run: false,
            load_only: false,
        }
    }
}

/// Outcome of [`run_live_usb_override`].
#[derive(Debug)]
pub enum LiveUsbOutcome {
    /// Already booted from a Live-USB kernel (`mzd_boot.live_usb=1` present) — no-op.
    AlreadyLiveUsb,
    /// No valid Live-USB stick found within the poll window — continue normal internal boot.
    NoUsbFound,
    /// USB stick contains `skip-once` marker — skipped Live-USB boot cleanly.
    SkippedOnce { source: String },
    /// Reverse gear is engaged (`defer_on_reverse = true`) — refused kexec to protect camera.
    DeferredOnReverse { source: String },
    /// Escape hatch (`hold-back` or USB `boot-stock`) planned/executed Stock 3.0.35 kexec.
    StockEscape {
        reason: String,
        plan: Box<KexecPlan>,
    },
    /// Escape hatch asserted, but no Stock `ffx00` backup image was present — refused Live-USB.
    EscapeWithoutStock { reason: String },
    /// Validated Live-USB kexec plan ready (returned on `dry_run`, `load_only`, or mock transport).
    LiveUsbReady {
        source: String,
        manifest: Box<LiveUsbManifest>,
        plan: Box<KexecPlan>,
    },
}

/// Testable boundary for `SYS_kexec_load` + `sync()` + eMMC `PARTITION_ACCESS=0` + `reboot(KEXEC)`.
pub trait KexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError>;
    fn sync_fs(&mut self);
    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError>;
    fn reboot_kexec(&mut self) -> Result<(), KexecError>;
}

/// Execute a validated [`KexecPlan`] through `transport`.
pub fn execute_kexec_plan(
    plan: &KexecPlan,
    transport: &mut dyn KexecTransport,
    load_only: bool,
) -> Result<(), KexecError> {
    validate_kexec_segments(&plan.segments)?;
    transport.sync_fs();
    transport.kexec_load(plan)?;
    if !load_only {
        transport.sync_fs();
        transport.prepare_emmc_user_area()?;
        transport.reboot_kexec()?;
    }
    Ok(())
}

/// Deterministic mock [`KexecTransport`] for offline unit and integration tests.
#[derive(Debug, Default)]
pub struct MockKexecTransport {
    pub calls: Vec<String>,
    pub last_entry: Option<u32>,
    pub last_segments: Vec<(String, u32, usize, usize)>,
}

impl KexecTransport for MockKexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError> {
        self.calls.push("kexec_load".to_string());
        self.last_entry = Some(plan.entry_phys);
        self.last_segments = plan
            .segments
            .iter()
            .map(|s| (s.name.to_string(), s.phys_addr, s.data.len(), s.mem_size))
            .collect();
        Ok(())
    }

    fn sync_fs(&mut self) {
        self.calls.push("sync".to_string());
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        self.calls.push("prepare_emmc_user_area".to_string());
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        self.calls.push("reboot_kexec".to_string());
        Ok(())
    }
}
