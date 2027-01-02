// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure safe Rust dynamic eMMC layout planner and invariant verifier for `mzd-boot`.
//!
//! Responsibilities:
//! - Validate factory Mazda Connect Gen-1 `mmcblk0` MBR geometry (`p1` RelFS `resources`,
//!   `p2` `data_persist`, empty `p3`/`p4`).
//! - Dynamically calculate a conservative, sector-aligned shrink of read-only `mmcblk0p1`
//!   from live regional `/tmp/mnt/resources` usage (NA / 4A ADR / EU) while keeping
//!   `mmcblk0p2` bit-for-bit untouched in place.
//! - Carve native `ext4` `mmcblk0p3` strictly inside sectors reclaimed from `mmcblk0p1`
//!   and compute symmetric A/B OS slot + persistent state quotas.
//! - Verify 100% bit-exact factory MBR revert invariants.
//! - Expose the verified read-only multi-region SPI-NOR bootloader SHA-256 allowlist
//!   (never performs any block-device or MTD I/O).

#![forbid(unsafe_code)]

pub mod classifier;
mod mbr;
pub mod mzb1;
pub mod mzb1_io;
pub mod mzd1;
pub mod os_meta;
pub mod recovery;
mod relfs;
pub mod sha256;
pub mod two_stage_mbr;

pub use mbr::{parse_factory_mbr_sector, DiskGeometry, FactoryMbrLayout, MbrPartition};
pub use relfs::{
    build_fsck_relfs_args, build_mkfs_relfs_args, validate_relfs_mount_opts,
    validate_relfs_target_device, FSCK_RELFS_BIN, MKFS_RELFS_BIN, RELFS_BULK_RESTORE_MOUNT_OPTS,
    RELFS_LOGICAL_BLOCK_SIZE,
};

use mbr::ceil_div_u128;

/// Standard MBR logical sector size in bytes.
pub const SECTOR_SIZE: u64 = 512;

/// One MiB in bytes.
pub const MIB: u64 = 1024 * 1024;

/// Sectors per MiB (`2048` 512-byte sectors).
pub const SECTORS_PER_MIB: u64 = MIB / SECTOR_SIZE;

/// Default partition alignment boundary (`2048` sectors = `1 MiB`).
pub const DEFAULT_ALIGN_SECTORS: u64 = SECTORS_PER_MIB;

/// Standard MBR partition type for Linux `ext4` (`mmcblk0p3`).
pub const MBR_TYPE_LINUX: u8 = 0x83;

/// Minimum safe 12 V automotive battery rail (`11.0 V` = `11_000 mV`) required before any
/// flash-writing install, update, or factory-restore operation (mirrors
/// `mzd-protocol::MIN_SAFE_BATTERY_MV`, `sdk/include/mzd.h::MZD_MIN_SAFE_BATTERY_MV`, and
/// `mzd-oem-prompt.sh` `11000000 uV` while keeping Layer-0 `boot/` decoupled from `mzd-protocol`).
pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;

/// Supported Stage 1 `slot_initramfs` archive formats (single-source across `mzd-pack`,
/// `mzd-boot-kexec`, and `mzd-option-a2-ffx00` so magic bytes and canonical filenames
/// never drift across pack, verify, and install).
///
/// Note: Linux `CONFIG_RD_LZ4` strictly requires legacy LZ4 framing (`lz4 -l`, magic
/// `02 21 4c 18`), never standard LZ4 frames (`04 22 4d 18`), and Stage 1 does not
/// support `.cpio.xz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotInitramfsFormat {
    /// Linux legacy LZ4 framing (`lz4 -l`, magic `02 21 4c 18`).
    Lz4Legacy,
    /// Zstandard frame (magic `28 b5 2f fd`).
    Zstd,
    /// Gzip stream (magic `1f 8b`).
    Gzip,
    /// Uncompressed SVR4 newc / crc CPIO (`070701` / `070702`).
    NewcCpio,
}

impl SlotInitramfsFormat {
    /// All canonical `p4:/mzd-boot/os/boot/` initrd filenames (including legacy `initrd.cpio.gz`)
    /// so Stage 2 removes any stale older-format file before writing the active format.
    pub const ALL_OS_BOOT_FILENAMES: &'static [&'static str] = &[
        "initramfs.cpio.lz4",
        "initramfs.cpio.zst",
        "initramfs.cpio.gz",
        "initrd.cpio.gz",
        "initrd.cpio",
    ];

    /// Classify a `slot_initramfs` (or `stage2-overlay`) payload strictly by magic bytes.
    pub fn classify_magic(bytes: &[u8]) -> Option<Self> {
        if bytes.len() >= 4 && bytes[..4] == [0x02, 0x21, 0x4c, 0x18] {
            Some(Self::Lz4Legacy)
        } else if bytes.len() >= 4 && bytes[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
            Some(Self::Zstd)
        } else if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
            Some(Self::Gzip)
        } else if bytes.len() >= 6 && (&bytes[..6] == b"070701" || &bytes[..6] == b"070702") {
            Some(Self::NewcCpio)
        } else {
            None
        }
    }

    /// Whether Stock Linux `3.0.35` (`stage2-overlay`) can unpack this format natively
    /// (gzip or uncompressed SVR4 newc CPIO only; Stock `3.0.35` lacks `CONFIG_RD_ZSTD`/`LZ4`).
    pub const fn is_stock_3_0_35_compatible(self) -> bool {
        matches!(self, Self::Gzip | Self::NewcCpio)
    }

    /// Canonical filename emitted on a consumer USB installer stick by `mzd-pack`.
    pub const fn usb_stick_filename(self) -> &'static str {
        match self {
            Self::Lz4Legacy => "slot-initramfs.cpio.lz4",
            Self::Zstd => "slot-initramfs.cpio.zst",
            Self::Gzip => "slot-initramfs.cpio.gz",
            Self::NewcCpio => "slot-initramfs.cpio",
        }
    }

    /// Canonical filename inside `p4:/mzd-boot/os/boot/` probed by Stage 1 (`cmu_gen1.c`).
    pub const fn os_boot_filename(self) -> &'static str {
        match self {
            Self::Lz4Legacy => "initramfs.cpio.lz4",
            Self::Zstd => "initramfs.cpio.zst",
            Self::Gzip => "initramfs.cpio.gz",
            Self::NewcCpio => "initrd.cpio",
        }
    }
}

/// Verified live-hardware `MMC04G` eMMC total capacity (`7,684,096` sectors = `3,934,257,152 B` = `3,752 MiB`).
pub const HARDWARE_EMMC_TOTAL_SECTORS: u64 = 7_684_096;

/// Verified live-hardware factory `mmcblk0p2` (`/tmp/mnt/data_persist`) — FIRST on disk (`16..=1,171,967`).
pub const HARDWARE_FACTORY_P2_START_SECTOR: u64 = 16;
pub const HARDWARE_FACTORY_P2_SECTORS: u64 = 1_171_952;

/// Verified live-hardware factory `mmcblk0p1` (`/tmp/mnt/resources`, RelFS) — AT TAIL of disk (`1,171,968..=7,684,095`).
pub const HARDWARE_FACTORY_P1_START_SECTOR: u64 = 1_171_968;
pub const HARDWARE_FACTORY_P1_SECTORS: u64 = 6_512_128;

/// MBR partition table byte offsets inside the 512-byte sector 0.
pub const MBR_TABLE_OFFSET: usize = 446;
pub const MBR_ENTRY_SIZE: usize = 16;
pub const MBR_SIG_OFFSET: usize = 510;
pub const MBR_SIGNATURE: [u8; 2] = [0x55, 0xAA];

/// Verified read-only SHA-256 of 64 KiB `0xFF`-padded `mtd0` (`bootstrap`, IBS `1.68.10`).
/// Verified bit-identical across NA `74.00.324A`, 4A ADR `74.00.333A`, EU `74.00.324A`, and EU `70.00.367A`.
pub const ALLOWLIST_MTD0_IBS_1_68_10_SHA256: &str =
    "0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e";

/// Verified read-only SHA-256 of 128 KiB `0xFF`-padded `mtd2`/`mtd3` (`ibc1`/`ibc2`, IBC `1.68.21`).
/// Verified bit-identical across NA `74.00.324A`, 4A ADR `74.00.333A`, and EU `74.00.324A`.
pub const ALLOWLIST_MTD2_IBC_1_68_21_SHA256: &str =
    "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc";

/// Verified read-only SHA-256 of 128 KiB `0xFF`-padded `mtd2`/`mtd3` (`ibc1`/`ibc2`, IBC `1.68.17`).
/// Verified from Stock EU `70.00.367A` (instruction-identical FlashFX reader, TOOB parser, ATAGS
/// builder, and `0x10008000` Linux jump to IBC `1.68.21`).
pub const ALLOWLIST_MTD2_IBC_1_68_17_SHA256: &str =
    "9e0e81da300587ea151f7e445d6bc7f3b582bd8179fbe545c1fcfa44f9b61c22";

/// SPI-NOR partition identifier used solely for read-only preflight allowlist checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootloaderPartition {
    Mtd0Bootstrap,
    Mtd2Ibc1,
    Mtd3Ibc2,
}

/// Check whether a read-only SPI-NOR SHA-256 digest matches the verified multi-region allowlist.
pub fn is_allowlisted_bootloader_sha256(part: BootloaderPartition, sha256_hex: &str) -> bool {
    match part {
        BootloaderPartition::Mtd0Bootstrap => {
            sha256_hex.eq_ignore_ascii_case(ALLOWLIST_MTD0_IBS_1_68_10_SHA256)
        }
        BootloaderPartition::Mtd2Ibc1 | BootloaderPartition::Mtd3Ibc2 => {
            sha256_hex.eq_ignore_ascii_case(ALLOWLIST_MTD2_IBC_1_68_21_SHA256)
                || sha256_hex.eq_ignore_ascii_case(ALLOWLIST_MTD2_IBC_1_68_17_SHA256)
        }
    }
}

/// Regional firmware reference profiles measured from factory units and `.up` packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionProfile {
    /// North America (`74.00.324A`, exact `919,593,532 B` = `876.99 MiB` `/tmp/mnt/resources`).
    Na,
    /// 4A / ADR (`74.00.333A`, exact `2,074,701,158 B` = `1,978.59 MiB` `/tmp/mnt/resources`).
    Adr4a,
    /// Europe (`74.00.324A`, exact `2,529,973,599 B` = `2,412.77 MiB` `/tmp/mnt/resources`).
    Eu,
}

/// Regional `74.x` `/tmp/mnt/resources` (`mmcblk0p1`) minimum shrink floors in MiB.
/// Never shrink `mmcblk0p1` below the car's regional `74.x` `resources` floor (defaulting
/// conservatively to `REGION_MIN_P1_EU_MIB` whenever `JCI_SW_FLAVOR` is absent or unknown).
pub const REGION_MIN_P1_NA_MIB: u64 = 920;
pub const REGION_MIN_P1_4A_MIB: u64 = 1_980;
pub const REGION_MIN_P1_EU_MIB: u64 = 2_415;

/// Estimate realistic first-time Two-Stage install duration in whole minutes from `p1`
/// (`resources`) payload size, calibrated against measured NA `74.00.324A` silicon
/// (`877 MiB` -> `~6 min`, `4A ADR 1,979 MiB` -> `~13 min`, `EU 2,413 MiB` -> `~16 min`).
pub const fn estimate_first_install_minutes(used_p1_bytes: u64) -> u8 {
    let mib = used_p1_bytes / MIB;
    let est_secs = 40u64.saturating_add(mib.saturating_mul(375) / 1000);
    let mins = est_secs.saturating_add(30) / 60;
    if mins < 2 {
        2
    } else if mins > 90 {
        90
    } else {
        mins as u8
    }
}

impl RegionProfile {
    /// Parse a CLI region identifier (`na`, `4a`, `adr`, `eu`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "na" => Some(Self::Na),
            "4a" | "adr" | "4a-adr" => Some(Self::Adr4a),
            "eu" => Some(Self::Eu),
            _ => None,
        }
    }

    /// Try to parse Stock Mazda Connect `/jci/version.ini` `JCI_SW_FLAVOR` value (e.g.
    /// `cmu150_NA`, `cmu150_ADR`, `cmu150_EU`). Returns `None` for unrecognized/empty values
    /// (such as `cmu150_JP`) so callers can log a fallback warning before defaulting to `Eu`.
    pub fn try_from_jci_sw_flavor(flavor: &str) -> Option<Self> {
        let cleaned = flavor.trim().trim_matches('"').trim();
        let upper = cleaned.to_ascii_uppercase();
        if upper == "NA" || upper.ends_with("_NA") {
            Some(Self::Na)
        } else if upper == "4A"
            || upper == "ADR"
            || upper.ends_with("_4A")
            || upper.ends_with("_ADR")
        {
            Some(Self::Adr4a)
        } else if upper == "EU" || upper.ends_with("_EU") {
            Some(Self::Eu)
        } else {
            None
        }
    }

    /// Parse Stock Mazda Connect `/jci/version.ini` `JCI_SW_FLAVOR` value (e.g. `cmu150_NA`,
    /// `cmu150_ADR`, `cmu150_EU`), conservatively defaulting to [`Self::Eu`] (`2,415 MiB` floor)
    /// when `JP`, empty, or unrecognized.
    pub fn from_jci_sw_flavor(flavor: &str) -> Self {
        Self::try_from_jci_sw_flavor(flavor).unwrap_or(Self::Eu)
    }

    /// Try to extract and parse `JCI_SW_FLAVOR` from Stock `/jci/version.ini` text.
    /// Returns `Err(Some(raw_value))` when `JCI_SW_FLAVOR` is present but unrecognized, or
    /// `Err(None)` when `JCI_SW_FLAVOR` is absent.
    pub fn try_from_version_ini(contents: &str) -> Result<Self, Option<&str>> {
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == "JCI_SW_FLAVOR" {
                    let raw = v.trim();
                    return Self::try_from_jci_sw_flavor(raw).ok_or(Some(raw));
                }
            }
        }
        Err(None)
    }

    /// Extract `JCI_SW_FLAVOR` from Stock `/jci/version.ini` text, safely defaulting to
    /// [`Self::Eu`] (`2,415 MiB` floor) whenever absent or unrecognized.
    pub fn from_version_ini(contents: &str) -> Self {
        Self::try_from_version_ini(contents).unwrap_or(Self::Eu)
    }

    /// Canonical short name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Na => "na",
            Self::Adr4a => "4a",
            Self::Eu => "eu",
        }
    }

    /// Minimum safe `74.x` `mmcblk0p1` floor in MiB for this region.
    pub const fn min_p1_mib(self) -> u64 {
        match self {
            Self::Na => REGION_MIN_P1_NA_MIB,
            Self::Adr4a => REGION_MIN_P1_4A_MIB,
            Self::Eu => REGION_MIN_P1_EU_MIB,
        }
    }

    /// Minimum safe `74.x` `mmcblk0p1` floor in bytes for this region.
    pub const fn min_p1_bytes(self) -> u64 {
        self.min_p1_mib() * MIB
    }

    /// Typical uncompressed `/tmp/mnt/resources` usage in bytes for this region.
    pub fn typical_resources_used_bytes(self) -> u64 {
        match self {
            Self::Na => 919_593_532, // Exact NA 74.00.324A uncompressed sum (~876.99 MiB)
            Self::Adr4a => 2_074_701_158, // Exact 4A ADR 74.00.333A uncompressed sum (~1,978.59 MiB)
            Self::Eu => 2_529_973_599,    // Exact EU 74.00.324A uncompressed sum (~2,412.77 MiB)
        }
    }

    /// Realistic first-time install duration estimate in whole minutes for this region.
    pub fn estimated_first_install_minutes(self) -> u8 {
        estimate_first_install_minutes(self.typical_resources_used_bytes())
    }
}

/// Conservative policy governing RelFS shrink headroom and `mmcblk0p3` A/B slot budgets.
///
/// Calibrated against live-hardware Reliance Nitro v2.7.1 Build 2175BA measurements
/// (`4096 B` logical block size matching Stock `/` & `/tmp/mnt/data`: `53 KiB` format overhead +
/// `~2.3 MiB` / `0.26%` tail slack across 1,184 `/tmp/mnt/resources` files totaling `878 MiB`).
/// Default `+5%` multiplier + `16 MiB` fixed metadata + `32 MiB` hard safety floor retains >10x
/// headroom over measured RelFS overhead for transaction-point peaks, while the `256 MiB` target
/// update cushion gives Stock `mmcblk0p1` generous room for OEM updates when space allows
/// (gracefully clamping down toward the `32 MiB` floor only when needed so `mmcblk0p3` stays
/// `>= min_p3_mib`, with zero artificial upper cap on `mmcblk0p3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShrinkPolicy {
    /// RelFS overhead multiplier numerator (e.g. `105` for `+5%`).
    pub relfs_overhead_num: u64,
    /// RelFS overhead multiplier denominator (e.g. `100`).
    pub relfs_overhead_den: u64,
    /// Fixed RelFS superblock/transaction metadata reserve in MiB.
    pub relfs_fixed_metadata_mib: u64,
    /// Minimum hard safety margin above RelFS overhead in MiB (floor).
    pub relfs_safety_margin_mib: u64,
    /// Target Stock update cushion above `used * overhead + fixed_metadata` in MiB when space
    /// allows, gracefully clamped down toward `relfs_safety_margin_mib` only if needed so
    /// `mmcblk0p3` remains `>= min_p3_mib`.
    pub relfs_target_cushion_mib: u64,
    /// Regional `74.x` `mmcblk0p1` floor in MiB (`0` disables floor; use
    /// [`ShrinkPolicy::for_region`] on live installs so `p1` never shrinks below the region's
    /// `74.x` `resources` floor: `NA >= 920 MiB`, `4A >= 1,980 MiB`, `EU/unknown >= 2,415 MiB`).
    pub min_p1_mib: u64,
    /// Alignment granularity in sectors (`2048` = `1 MiB`).
    pub align_sectors: u64,
    /// Minimum acceptable `mmcblk0p3` total size in MiB (fail closed below this).
    pub min_p3_mib: u64,
    /// Estimated `ext4` filesystem metadata overhead percentage (e.g. `6` for `6%`).
    pub ext4_overhead_pct: u64,
    /// Fixed `ext4` journal / factory-backup reserve in MiB.
    pub ext4_fixed_reserve_mib: u64,
    /// Target percentage of usable `mmcblk0p3` space allocated to shared persistent state.
    pub persist_target_pct: u64,
    /// Minimum shared persistent state quota in MiB.
    pub min_persist_mib: u64,
    /// Maximum shared persistent state quota in MiB.
    pub max_persist_mib: u64,
    /// Minimum per-slot OS quota (for each of Slot A and Slot B) in MiB.
    pub min_slot_mib: u64,
}

impl Default for ShrinkPolicy {
    fn default() -> Self {
        Self {
            relfs_overhead_num: 105,
            relfs_overhead_den: 100,
            relfs_fixed_metadata_mib: 16,
            relfs_safety_margin_mib: 32,
            relfs_target_cushion_mib: 256,
            min_p1_mib: 0,
            align_sectors: DEFAULT_ALIGN_SECTORS,
            min_p3_mib: 512,
            ext4_overhead_pct: 6,
            ext4_fixed_reserve_mib: 8,
            persist_target_pct: 20,
            min_persist_mib: 64,
            max_persist_mib: 256,
            min_slot_mib: 192,
        }
    }
}

impl ShrinkPolicy {
    /// Construct the default shrink policy pinned to `region`'s `74.x` `mmcblk0p1` floor
    /// (`NA >= 920 MiB`, `4A >= 1,980 MiB`, `EU/unknown >= 2,415 MiB`).
    pub fn for_region(region: RegionProfile) -> Self {
        Self {
            min_p1_mib: region.min_p1_mib(),
            ..Self::default()
        }
    }

    /// Validate policy invariants fail-closed.
    pub fn validate(&self) -> Result<(), LayoutError> {
        if self.relfs_overhead_den == 0 || self.relfs_overhead_num < self.relfs_overhead_den {
            return Err(LayoutError::InvalidPolicy(
                "relfs overhead ratio must be >= 1.0 with non-zero denominator",
            ));
        }
        if self.relfs_safety_margin_mib < 16 {
            return Err(LayoutError::InvalidPolicy(
                "relfs_safety_margin_mib must be at least 16 MiB",
            ));
        }
        if self.relfs_target_cushion_mib < self.relfs_safety_margin_mib {
            return Err(LayoutError::InvalidPolicy(
                "relfs_target_cushion_mib must be >= relfs_safety_margin_mib",
            ));
        }
        if self.align_sectors == 0 {
            return Err(LayoutError::InvalidPolicy("align_sectors must be non-zero"));
        }
        if self.ext4_overhead_pct >= 50 {
            return Err(LayoutError::InvalidPolicy(
                "ext4_overhead_pct must be < 50%",
            ));
        }
        if self.persist_target_pct == 0 || self.persist_target_pct >= 80 {
            return Err(LayoutError::InvalidPolicy(
                "persist_target_pct must be in 1..80",
            ));
        }
        if self.min_persist_mib == 0 || self.min_persist_mib > self.max_persist_mib {
            return Err(LayoutError::InvalidPolicy(
                "min_persist_mib must be in 1..=max_persist_mib",
            ));
        }
        if self.min_slot_mib == 0 {
            return Err(LayoutError::InvalidPolicy("min_slot_mib must be non-zero"));
        }
        Ok(())
    }
}

/// Deterministic A/B slot + shared persistent state budget inside `mmcblk0p3` (`ext4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotBudget {
    pub p3_total_mib: u64,
    pub ext4_overhead_mib: u64,
    pub usable_mib: u64,
    pub slot_a_mib: u64,
    pub slot_b_mib: u64,
    pub persist_mib: u64,
    pub unallocated_slack_mib: u64,
}

/// Fail-closed layout planning or invariant verification error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    #[error("unsupported logical sector size {0} (expected 512)")]
    UnsupportedSectorSize(u64),
    #[error("invalid factory MBR layout: {0}")]
    InvalidFactoryLayout(&'static str),
    #[error("refusing install: p3 or p4 is already populated on mmcblk0")]
    NonFactoryPartitionsPresent,
    #[error("overlapping partitions: {0}")]
    OverlappingPartitions(&'static str),
    #[error("invalid shrink policy: {0}")]
    InvalidPolicy(&'static str),
    #[error("invalid mmcblk0p1 used_bytes: {0}")]
    InvalidUsedBytes(&'static str),
    #[error("checked arithmetic overflow in {0}")]
    ArithmeticOverflow(&'static str),
    #[error(
        "insufficient eMMC slack: required p1={required_p1_mib} MiB of {available_p1_mib} MiB leaves p3={reclaimed_p3_mib} MiB (< minimum {min_p3_mib} MiB)"
    )]
    InsufficientSpace {
        required_p1_mib: u64,
        available_p1_mib: u64,
        reclaimed_p3_mib: u64,
        min_p3_mib: u64,
    },
    #[error(
        "insufficient p3 A/B slot budget: p3={p3_mib} MiB yields usable={usable_mib} MiB (< minimum {min_required_mib} MiB for 2 symmetric slots + persist)"
    )]
    InsufficientSlotBudget {
        p3_mib: u64,
        usable_mib: u64,
        min_required_mib: u64,
    },
    #[error("safety invariant violated: {0}")]
    InvariantViolation(&'static str),
}

/// Compute minimum safe `mmcblk0p1` size in bytes from live `used_p1_bytes` (hard floor).
pub fn required_relfs_p1_bytes(
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
) -> Result<u64, LayoutError> {
    relfs_p1_bytes_with_margin(used_p1_bytes, policy, policy.relfs_safety_margin_mib)
}

/// Compute target `mmcblk0p1` size in bytes including the generous Stock update cushion
/// (`relfs_target_cushion_mib`, default `+256 MiB` above `used * 1.05 + 16 MiB`).
pub fn target_relfs_p1_bytes(
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
) -> Result<u64, LayoutError> {
    relfs_p1_bytes_with_margin(used_p1_bytes, policy, policy.relfs_target_cushion_mib)
}

fn relfs_p1_bytes_with_margin(
    used_p1_bytes: u64,
    policy: &ShrinkPolicy,
    margin_mib: u64,
) -> Result<u64, LayoutError> {
    policy.validate()?;
    if used_p1_bytes == 0 {
        return Err(LayoutError::InvalidUsedBytes(
            "used_p1_bytes must be > 0 (refusing unmeasured /tmp/mnt/resources)",
        ));
    }
    let scaled = ceil_div_u128(
        u128::from(used_p1_bytes) * u128::from(policy.relfs_overhead_num),
        u128::from(policy.relfs_overhead_den),
    );
    let fixed_bytes = u128::from(policy.relfs_fixed_metadata_mib)
        .checked_add(u128::from(margin_mib))
        .and_then(|m| m.checked_mul(u128::from(MIB)))
        .ok_or(LayoutError::ArithmeticOverflow("fixed relfs reserve"))?;
    let total = scaled
        .checked_add(fixed_bytes)
        .ok_or(LayoutError::ArithmeticOverflow("required_p1_bytes"))?;
    let floor_bytes = u128::from(policy.min_p1_mib)
        .checked_mul(u128::from(MIB))
        .ok_or(LayoutError::ArithmeticOverflow("min_p1_mib"))?;
    let total = total.max(floor_bytes);
    u64::try_from(total).map_err(|_| LayoutError::ArithmeticOverflow("required_p1_bytes u64"))
}

/// Compute symmetric A/B OS slot and shared persistent state quotas inside `mmcblk0p3`.
pub fn compute_slot_budget(
    p3_total_mib: u64,
    policy: &ShrinkPolicy,
) -> Result<SlotBudget, LayoutError> {
    policy.validate()?;
    let pct_overhead = ceil_div_u128(
        u128::from(p3_total_mib) * u128::from(policy.ext4_overhead_pct),
        100,
    ) as u64;
    let ext4_overhead_mib = pct_overhead
        .checked_add(policy.ext4_fixed_reserve_mib)
        .ok_or(LayoutError::ArithmeticOverflow("ext4_overhead_mib"))?;
    let usable_mib = p3_total_mib.saturating_sub(ext4_overhead_mib);

    let min_required_mib = policy
        .min_slot_mib
        .checked_mul(2)
        .and_then(|s| s.checked_add(policy.min_persist_mib))
        .ok_or(LayoutError::ArithmeticOverflow("min_required_mib"))?;

    if usable_mib < min_required_mib {
        return Err(LayoutError::InsufficientSlotBudget {
            p3_mib: p3_total_mib,
            usable_mib,
            min_required_mib,
        });
    }

    let desired_persist =
        ((u128::from(usable_mib) * u128::from(policy.persist_target_pct)) / 100) as u64;
    let max_persist_allowing_min_slots = usable_mib - (policy.min_slot_mib * 2);
    let persist_mib = desired_persist
        .clamp(policy.min_persist_mib, policy.max_persist_mib)
        .min(max_persist_allowing_min_slots);

    let remaining_for_slots = usable_mib - persist_mib;
    let slot_mib = remaining_for_slots / 2;
    let unallocated_slack_mib = remaining_for_slots - (slot_mib * 2);

    if slot_mib < policy.min_slot_mib || persist_mib < policy.min_persist_mib {
        return Err(LayoutError::InsufficientSlotBudget {
            p3_mib: p3_total_mib,
            usable_mib,
            min_required_mib,
        });
    }

    Ok(SlotBudget {
        p3_total_mib,
        ext4_overhead_mib,
        usable_mib,
        slot_a_mib: slot_mib,
        slot_b_mib: slot_mib,
        persist_mib,
        unallocated_slack_mib,
    })
}

#[cfg(test)]
mod tests;
