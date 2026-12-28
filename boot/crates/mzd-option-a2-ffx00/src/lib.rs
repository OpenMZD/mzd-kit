// SPDX-License-Identifier: GPL-3.0-or-later
//! Isolated, opt-in, fail-closed Option A2 `/dev/ffx00` dual-slot writer, verifier, and
//! 1-command factory revert engine (Phase 2 Gate 2A, #46).
//!
//! Strictly outside default workspace builds, runtime Linux DTS/Kconfig, and SD-card scripts
//! (AGENTS.md Invariant #1). SPI NOR (`mtd*`), `ocotp`, `nvmem`, `mmcblk*`, and physical-memory
//! devices are unconditionally rejected.
//!
//! Hardware invariants empirically verified from IBC 1.68.21 (`mtd0`/`mtd2`) and `/dev/ffx00`:
//! - Total device geometry: `44,744` sectors x `512` bytes = `22,908,928` bytes (`21.848 MiB`).
//! - Stock 3.0.35 protected range: sectors `1..=7,788` (`7,788` sectors = `3,987,456` bytes) —
//!   **strictly read-only, never written, SHA-256 verified before and after every write!**
//! - Mandatory 2-entry Option A2 `TOOB` in sector 0:
//!   - `type = 0` (kernel `zImage-dtb`): `start_sector = 8,208` (16-sector / 8 KiB aligned),
//!     `end_sector_excl <= 44,680` (`<= 36,472` sectors = `18,673,664` bytes = `17.808 MiB`,
//!     leaving `>= 64` sectors tail headroom to defeat IBC `0x00912af8` `mov r5, #1` +1-page OOB bug!).
//!   - `type = 2` (cmdline): `start_sector = 8,192`, `num_sectors = 1`, NUL-terminated ASCII
//!     (defeats IBC `0x00915890 -> 0x00918928` `strlen(NULL)` bug!).
//!   - `type = 1` (initrd) & `type = 3` (FDT) are strictly omitted (`type = 1` @ `0x10800000`
//!     overlaps `> 7.97 MiB` payloads; Linux 7 uses embedded initramfs + appended DTB).

#[cfg(target_os = "linux")]
pub mod blkpg;
pub mod cpio;
pub mod fb_progress;
mod ffx_io;
mod ffx_ops;
pub mod gzip;
pub mod mzf1;
pub mod path_a;
pub mod pid1_helper;
pub mod preflight;
pub mod scratch;
pub mod sha256;
mod stage1_install;
pub mod stage2_menu;
mod sys_io;
pub mod tar_stream;
mod toob;

#[cfg(test)]
mod test_stage1;

use std::fmt;

pub use ffx_io::{extract_stock_toob_image, probe_ffx00_size_bytes, validate_target_path};
pub use ffx_ops::{
    ExtractedStockComponents, InspectReport, RevertOptions, RevertReport,
    extract_stock_components_from_ffx00, inspect_target, revert_to_factory,
    revert_to_factory_from_bytes,
};
pub use stage1_install::{
    DEFAULT_STAGE1_CMDLINE, InstalledStage1Info, Stage1InstallOptions, Stage1InstallReport,
    inspect_installed_stage1_mzd1, install_stage1_toob,
};
pub use sys_io::{
    read_bounded_regular, write_atomic_regular_backup, write_atomic_regular_backup_with_progress,
};
pub use toob::{
    Ffx00Layout, ToobEntry, ToobTable, align_up_u32, build_cmdline_sector,
    build_option_a2_toob_sector, build_option_a2_toob_sector_for_layout, is_valid_option_a2_toob,
    is_valid_option_a2_toob_for_total, parse_toob_sector, parse_toob_sector_for_total,
    simulate_ibc_ffx_read_ok, validate_factory_sector0, validate_factory_sector0_for_total,
};

pub(crate) use ffx_io::{
    open_target_ro, probe_block_device_size_bytes_ro, read_exact_at_offset_pub,
};
#[cfg(test)]
pub(crate) use sys_io::sync_parent_dir_durable;
pub(crate) use sys_io::{os_o_cloexec, os_o_nofollow, sync_file_range_writeback};

/// Sector size of Mazda Connect FlashFX `/dev/ffx00`.
pub const SECTOR_SIZE: usize = 512;
/// Minimum plausible `/dev/ffx00` capacity (`8 MiB` = `16,384` sectors).
pub const FFX00_MIN_TOTAL_SECTORS: u32 = 16_384;
/// Maximum plausible `/dev/ffx00` capacity (`128 MiB` = `262,144` sectors).
pub const FFX00_MAX_TOTAL_SECTORS: u32 = 262_144;
pub const FFX00_MIN_TOTAL_BYTES: u64 = (FFX00_MIN_TOTAL_SECTORS as u64) * (SECTOR_SIZE as u64);
pub const FFX00_MAX_TOTAL_BYTES: u64 = (FFX00_MAX_TOTAL_SECTORS as u64) * (SECTOR_SIZE as u64);
/// Trailing FlashFX guard sectors preserved read-only past factory `TOOB` entries (`5` sectors,
/// matching Mazda `74.00.324A`'s empirical `7,784 + 5 = 7,789` -> `1..=7,788` boundary).
pub const STOCK_TAIL_GUARD_SECTORS: u32 = 5;
/// Alignment boundary for `type=2` cmdline placement past Stock (`512` sectors = `256 KiB`;
/// aligns Mazda `74.00.324A`'s `7,789` cleanly to exact `8,192`).
pub const FFX00_SLOT_ALIGN_SECTORS: u32 = 512;
/// Offset in sectors from `cmdline_sector` to 16-sector (`8 KiB`) aligned `type=0` payload start
/// (`16` sectors -> `8,192 + 16 = 8,208` on `74.00.324A`).
pub const FFX00_PAYLOAD_OFFSET_FROM_CMDLINE: u32 = 16;

/// Reference Mazda `74.00.324A` total sector count (`22,908,928 / 512`). Runtime code MUST derive
/// capacity dynamically via [`probe_ffx00_size_bytes`] / [`Ffx00Layout`]; kept for `74.00.324A`
/// reference assertions and offline fixtures.
pub const FFX00_TOTAL_SECTORS: u32 = 44_744;
/// Reference Mazda `74.00.324A` total byte length (`22,908,928` B).
pub const FFX00_TOTAL_BYTES: u64 = (FFX00_TOTAL_SECTORS as u64) * (SECTOR_SIZE as u64);

/// First Stock 3.0.35 protected sector (inclusive).
pub const STOCK_PROTECTED_FIRST_SECTOR: u32 = 1;
/// Reference Mazda `74.00.324A` last Stock protected sector (inclusive; `7,783` + 5-sector tail).
pub const STOCK_PROTECTED_LAST_SECTOR_INCL: u32 = 7_788;
/// Reference Mazda `74.00.324A` protected sector count (`7,788` sectors = `3,987,456` bytes).
pub const STOCK_PROTECTED_SECTOR_COUNT: u32 =
    STOCK_PROTECTED_LAST_SECTOR_INCL - STOCK_PROTECTED_FIRST_SECTOR + 1;

/// Reference Mazda `74.00.324A` `type=2` cmdline sector (`8,192`); derived dynamically in [`Ffx00Layout`].
pub const LINUX7_CMDLINE_SECTOR: u32 = 8_192;
/// Reference Mazda `74.00.324A` `type=0` payload start sector (`8,208`); derived dynamically in [`Ffx00Layout`].
pub const LINUX7_KERNEL_START_SECTOR: u32 = 8_208;
/// Mandatory unused tail headroom before live `total_sectors` defeating the IBC
/// `0x00912af8` (`mov r5, #1`) FlashFX bulk-read off-by-one OOB bug across `spp in {1,2,4,8,16}`.
pub const IBC_TAIL_HEADROOM_SECTORS: u32 = 64;
/// Reference Mazda `74.00.324A` maximum exclusive end sector (`44,680`).
pub const LINUX7_MAX_END_SECTOR_EXCL: u32 = FFX00_TOTAL_SECTORS - IBC_TAIL_HEADROOM_SECTORS;
/// Reference Mazda `74.00.324A` maximum payload sectors (`36,472`).
pub const LINUX7_MAX_KERNEL_SECTORS: u32 = LINUX7_MAX_END_SECTOR_EXCL - LINUX7_KERNEL_START_SECTOR;
/// Reference Mazda `74.00.324A` maximum payload bytes (`18,673,664`).
pub const LINUX7_MAX_KERNEL_BYTES: usize = (LINUX7_MAX_KERNEL_SECTORS as usize) * SECTOR_SIZE;
/// Minimum plausible ARM `zImage-dtb` payload size (`4 KiB`).
pub const LINUX7_MIN_KERNEL_BYTES: usize = 4096;

/// Maximum `type=0` kernel size in Phase 2B **Split-TOOB** layout (`0x10800000 - 0x10008000`
/// = `7.96875 MiB`), guaranteeing `type=0` NEVER collides with IBC's hardcoded `type=1` initrd
/// load address at `0x10800000`.
pub const SPLIT_KERNEL_MAX_BYTES: usize = 0x007f_8000;
/// 16-sector (`8 KiB`) alignment for Split-TOOB `type=1` initrd start sector.
pub const SPLIT_INITRD_ALIGN_SECTORS: u32 = 16;
/// Exact number of factory Stock 3.0.35 sectors embedded in `/lib/stock/ffx00-stock.bin`
/// (`0..=7,783` = `7,784` sectors = `3,985,408` bytes: factory sector 0 + Stock kernel/cmdline/initrd).
pub const STOCK_EMBED_SECTOR_COUNT: u32 = 7_784;
/// Exact byte size of embedded Stock 3.0.35 image (`3,985,408` bytes).
pub const STOCK_EMBED_BYTES: usize = (STOCK_EMBED_SECTOR_COUNT as usize) * SECTOR_SIZE;

/// Factory FlashFX unallocated sector fill byte (verified from IBC `0x0091bbe6` `memset(0xfe)`).
pub const FFX_ERASED_FILL_BYTE: u8 = 0xfe;

/// Default 1-sector Linux 7 `type=2` cmdline string (NUL-terminated inside sector `8,192`).
pub const DEFAULT_LINUX7_CMDLINE: &str = "greenlight.direct_ibc=1";

/// IBC `TOOB` sector-0 magic (`"TOOB"` little-endian `u32`).
pub const TOOB_MAGIC: u32 = 0x424f_4f54;
/// Byte offset of entry array inside sector 0.
pub const TOOB_ENTRIES_OFFSET: usize = 0x40;
/// Exact size of each `TOOB` entry in bytes (`0x14 = 20`).
pub const TOOB_ENTRY_SIZE: u32 = 20;
/// Maximum entries that fit inside a 512-byte sector 0 (`(512 - 64) / 20 = 22`).
pub const TOOB_MAX_ENTRIES: usize =
    (SECTOR_SIZE - TOOB_ENTRIES_OFFSET) / (TOOB_ENTRY_SIZE as usize);

pub const TOOB_TYPE_KERNEL: u32 = 0;
pub const TOOB_TYPE_INITRD: u32 = 1;
pub const TOOB_TYPE_CMDLINE: u32 = 2;
pub const TOOB_TYPE_FDT: u32 = 3;

/// ARM32 Linux `zImage` header magic (`0x016f2818` little-endian at offset `0x24`).
pub const ARM_ZIMAGE_MAGIC_OFFSET: usize = 0x24;
pub const ARM_ZIMAGE_MAGIC_LE: [u8; 4] = 0x016f_2818u32.to_le_bytes();
/// Flattened Device Tree (FDT) big-endian magic (`0xd00dfeed`).
pub const FDT_MAGIC_BE: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];

/// Supported NAND `sectors_per_page` values checked by the IBC `0x00912af8` simulator.
pub const IBC_SIM_SPP_VALUES: [u32; 5] = [1, 2, 4, 8, 16];

/// Structured errors (always fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionA2Error {
    ForbiddenTarget(String),
    SafetyInterlock(String),
    InvalidInput(String),
    IbcReadBugRisk(String),
    IntegrityMismatch(String),
    Io(String),
}

impl fmt::Display for OptionA2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenTarget(s) => write!(f, "FORBIDDEN TARGET (Zero-Brick Lock): {s}"),
            Self::SafetyInterlock(s) => write!(f, "SAFETY INTERLOCK REFUSED: {s}"),
            Self::InvalidInput(s) => write!(f, "invalid input: {s}"),
            Self::IbcReadBugRisk(s) => write!(f, "IBC 0x00912af8 read-bug hazard: {s}"),
            Self::IntegrityMismatch(s) => write!(f, "integrity verification failed: {s}"),
            Self::Io(s) => write!(f, "I/O error: {s}"),
        }
    }
}

impl std::error::Error for OptionA2Error {}

/// Explicit operator safety confirmation required for any mutating operation.
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteSafetyAuth {
    /// Permit writing to a regular file (offline mock image tests).
    pub allow_regular_file: bool,
    /// Required for writing to a non-regular target (live block device `/dev/ffx00`).
    pub human_signoff_and_backup: bool,
    /// Must equal `FFX00_TOTAL_BYTES` (`22,908,928`) for any live block-device write.
    pub confirmed_device_size: Option<u64>,
}
