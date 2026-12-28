// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only Mazda Connect Gen-1 CMU internal storage classifier (`Guard #3`).
//!
//! Pure, `#![forbid(unsafe_code)]`, zero-dependency classifier that inspects a read-only
//! [`CmuStorageSnapshot`] (eMMC MBR + total sectors, `mmcblk0boot1` state, `/dev/ffx00` Sector 0 +
//! capacity, and optional incomplete recovery journal flag) strictly upfront on Stage 2 entry.
//!
//! Any unrecognized, incompatible, or unsafe CMU storage layout (e.g., GPT disk, unknown non-zero
//! `mmcblk0boot1` bytes, corrupt/missing MBR or `/dev/ffx00` `TOOB`, missing factory `p1`/`p2`, or
//! third-party partitions) classifies as [`CmuStorageState::UnsupportedStorage`] with a stable
//! diagnostic code BEFORE any install or flash write can be attempted.

#![forbid(unsafe_code)]

#[cfg(test)]
mod tests;

use crate::mbr::decode_mbr_entry;
use crate::two_stage_mbr::STAGE2_P3_SECTORS;
use crate::{
    parse_factory_mbr_sector, DiskGeometry, MbrPartition, MBR_ENTRY_SIZE, MBR_SIGNATURE,
    MBR_SIG_OFFSET, MBR_TABLE_OFFSET, MBR_TYPE_LINUX, SECTOR_SIZE,
};
use std::fmt;

/// Minimum plausible eMMC user-area size (`512 MiB` = `1,048,576` 512-byte sectors).
pub const MIN_PLAUSIBLE_EMMC_SECTORS: u64 = 1_048_576;
/// Minimum plausible `/dev/ffx00` capacity (`8 MiB` = `16,384` 512-byte sectors).
pub const MIN_PLAUSIBLE_FFX00_SECTORS: u32 = 16_384;
/// Maximum plausible `/dev/ffx00` capacity (`128 MiB` = `262,144` 512-byte sectors).
pub const MAX_PLAUSIBLE_FFX00_SECTORS: u32 = 262_144;
/// Mandatory IBC `0x00912af8` bulk-read off-by-one tail headroom (`64` sectors).
const IBC_TAIL_HEADROOM_SECTORS: u32 = 64;
/// Sector-0 `TOOB` magic (`"TOOB"` LE).
const TOOB_MAGIC: u32 = 0x424f_4f54;
const TOOB_ENTRIES_OFFSET: usize = 0x40;
const TOOB_ENTRY_SIZE: u32 = 20;
const TOOB_MAX_ENTRIES: usize = (512 - TOOB_ENTRIES_OFFSET) / (TOOB_ENTRY_SIZE as usize);
const TOOB_TYPE_KERNEL: u32 = 0;
const TOOB_TYPE_INITRD: u32 = 1;
const TOOB_TYPE_CMDLINE: u32 = 2;
/// 256 KiB slot alignment (`512` sectors) for Stage 1 / Option A2 `type=2` cmdline placement.
const FFX00_SLOT_ALIGN_SECTORS: u32 = 512;
/// Protective GPT partition type byte inside MBR partition entries.
const MBR_TYPE_GPT_PROTECTIVE: u8 = 0xEE;

/// Strictly read-only classification of `/dev/mmcblk0boot1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot1ProbeState {
    /// `/dev/mmcblk0boot1` is not present or not exposed in this environment.
    Unavailable,
    /// Clean blank canvas (`100% 0x00` or `100% 0xFF`, size `>= 512 KiB`).
    Blank,
    /// Contains a valid CRC-32 `MZB1 v2` Two-Stage control block.
    HasMzb1,
    /// Contains a valid CRC-32 retired legacy `MZB1 v1` A/B control block (routes safely to Stage 2
    /// upgrade/recovery, never misclassified as unknown third-party data).
    HasLegacyMzb1V1,
    /// Contains a recognized legacy Greenlight/mzd-boot signature (`MZF1` or `GLC1`, without `MZB1`).
    HasLegacyGreenlight,
    /// Non-blank unknown bytes (neither blank nor recognized `MZB1`/`MZF1`/`GLC1`).
    UnknownNonZero { first4: [u8; 4] },
    /// Partition is smaller than the minimum `512 KiB` safety floor.
    TooSmall { bytes: u64 },
}

/// Structural classification of `/dev/ffx00` Sector 0 `TOOB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ffx00ToobKind {
    /// Factory Mazda Connect Stock `3.0.35` `TOOB` (`type=0` starting inside low Stock sectors +
    /// `type=1` initrd, strictly inside `< total_sectors - 64`).
    FactoryStock,
    /// Two-Stage `#38` Stage 1 / Option A2 2-entry `TOOB` (`type=0` @ `cmdline + 16`, `type=2`
    /// 1-sector cmdline aligned to 512 sectors past Stock).
    Stage1TwoEntry,
    /// Legacy 3-entry Split-TOOB (`type=0` + `type=2` + `type=1`, `cmdline` aligned to 512 sectors).
    LegacySplitThreeEntry,
}

/// Read-only storage snapshot collected upfront on Stage 2 entry (or synthesized in unit tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmuStorageSnapshot {
    /// Total 512-byte user-area sectors of `/dev/mmcblk0` (e.g. `7,684,096` for `MMC04G`).
    pub emmc_total_sectors: u64,
    /// Raw 512-byte Sector 0 MBR of `/dev/mmcblk0` (`None` if missing/unreadable).
    pub emmc_mbr: Option<[u8; 512]>,
    /// Read-only probe classification of `/dev/mmcblk0boot1`.
    pub boot1: Boot1ProbeState,
    /// Total 512-byte sectors of `/dev/ffx00` (`None` if missing/unreadable).
    pub ffx00_total_sectors: Option<u32>,
    /// Raw 512-byte Sector 0 of `/dev/ffx00` (`None` if missing/unreadable).
    pub ffx00_sector0: Option<[u8; 512]>,
    /// True when an active incomplete `MZD_RECOVERY/journal.toml` is known to be present.
    pub has_incomplete_recovery_journal: bool,
}

/// Structured fail-closed reason why a Mazda CMU storage layout is unsupported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsupportedReason {
    EmmcUnreadable,
    EmmcGeometry { total_sectors: u64 },
    MbrSignatureInvalid,
    GptNotSupported,
    MbrPartitionBounds { detail: String },
    MissingFactoryPartitions,
    UnsupportedFactoryMbr { detail: String },
    UnexpectedPartitions { detail: String },
    Boot1UnknownData { first4: [u8; 4] },
    Boot1TooSmall { bytes: u64 },
    Boot1Unavailable,
    Ffx00Unreadable,
    Ffx00Geometry { total_sectors: u32 },
    Ffx00InvalidToob { detail: String },
    Ffx00UnknownLayout,
    LayoutMismatch { detail: String },
}

impl UnsupportedReason {
    /// Concise, stable diagnostic code rendered on the calm Stage 2 refusal screen (`Code: ...`).
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EmmcUnreadable => "CMU-MBR-01",
            Self::EmmcGeometry { .. } => "CMU-MBR-02",
            Self::MbrSignatureInvalid => "CMU-MBR-03",
            Self::GptNotSupported => "CMU-GPT-01",
            Self::MbrPartitionBounds { .. } => "CMU-MBR-04",
            Self::MissingFactoryPartitions => "CMU-MBR-05",
            Self::UnsupportedFactoryMbr { .. } => "CMU-MBR-06",
            Self::UnexpectedPartitions { .. } => "CMU-MBR-07",
            Self::Boot1UnknownData { .. } => "CMU-B1-01",
            Self::Boot1TooSmall { .. } => "CMU-B1-02",
            Self::Boot1Unavailable => "CMU-B1-03",
            Self::Ffx00Unreadable => "CMU-FFX-01",
            Self::Ffx00Geometry { .. } => "CMU-FFX-02",
            Self::Ffx00InvalidToob { .. } => "CMU-FFX-03",
            Self::Ffx00UnknownLayout => "CMU-FFX-04",
            Self::LayoutMismatch { .. } => "CMU-LAY-01",
        }
    }
}

impl fmt::Display for UnsupportedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmmcUnreadable => write!(f, "failed to read /dev/mmcblk0 MBR"),
            Self::EmmcGeometry { total_sectors } => {
                write!(f, "unsupported eMMC capacity ({total_sectors} sectors)")
            }
            Self::MbrSignatureInvalid => write!(f, "eMMC sector 0 missing 0x55AA MBR signature"),
            Self::GptNotSupported => write!(f, "GPT partition table is not supported"),
            Self::MbrPartitionBounds { detail } => write!(f, "invalid MBR bounds: {detail}"),
            Self::MissingFactoryPartitions => {
                write!(
                    f,
                    "eMMC MBR missing factory p1 (resources) or p2 (data_persist)"
                )
            }
            Self::UnsupportedFactoryMbr { detail } => {
                write!(f, "unsupported factory MBR layout: {detail}")
            }
            Self::UnexpectedPartitions { detail } => {
                write!(f, "unexpected eMMC partition layout: {detail}")
            }
            Self::Boot1UnknownData { first4 } => write!(
                f,
                "mmcblk0boot1 contains unrecognized non-zero data ({:02x} {:02x} {:02x} {:02x})",
                first4[0], first4[1], first4[2], first4[3]
            ),
            Self::Boot1TooSmall { bytes } => {
                write!(f, "mmcblk0boot1 too small ({bytes} bytes < 512 KiB)")
            }
            Self::Boot1Unavailable => write!(f, "mmcblk0boot1 missing or unreadable"),
            Self::Ffx00Unreadable => write!(f, "failed to read /dev/ffx00 sector 0 or size"),
            Self::Ffx00Geometry { total_sectors } => {
                write!(
                    f,
                    "unsupported /dev/ffx00 capacity ({total_sectors} sectors)"
                )
            }
            Self::Ffx00InvalidToob { detail } => write!(f, "invalid /dev/ffx00 TOOB: {detail}"),
            Self::Ffx00UnknownLayout => write!(f, "unrecognized /dev/ffx00 TOOB entry layout"),
            Self::LayoutMismatch { detail } => write!(f, "CMU storage layout mismatch: {detail}"),
        }
    }
}

/// Top-level classification of Mazda Gen-1 CMU internal storage returned by [`classify_cmu_storage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmuStorageState {
    /// Unmodified Bone-Stock factory Mazda Connect CMU (`p1`+`p2`, factory Stock `/dev/ffx00`
    /// `TOOB`, clean/known `boot1`, no `p3`/`p4`). Safe for first-time Install.
    BoneStockClean,
    /// Valid `#37/#38` Two-Stage 4-partition installation (`p1`+`p2`+`p3`+`p4`, valid `MZB1` on
    /// `boot1`, Stage 1 2-entry `TOOB` on `/dev/ffx00`).
    TwoStageInstalled,
    /// Interrupted Install or Restore Factory (active recovery journal or mid-transition
    /// partition/`TOOB`/`MZB1` state). Safe for Resume / Recovery.
    IncompleteRecovery { detail: String },
    /// Valid legacy 3-partition Split-TOOB installation (`p1`+`p2`+`p3`, no `p4`, Option A2 or
    /// Split-TOOB on `/dev/ffx00`).
    LegacyThreePartInstalled,
    /// Unrecognized, incompatible, or unsafe storage layout. Stage 2 MUST refuse cleanly without
    /// making any modifications!
    UnsupportedStorage(UnsupportedReason),
}

impl CmuStorageState {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::BoneStockClean => "BoneStockClean",
            Self::TwoStageInstalled => "TwoStageInstalled",
            Self::IncompleteRecovery { .. } => "IncompleteRecovery",
            Self::LegacyThreePartInstalled => "LegacyThreePartInstalled",
            Self::UnsupportedStorage(_) => "UnsupportedStorage",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ParsedToobEntry {
    kind: u32,
    start_sector: u32,
    num_sectors: u32,
}

impl ParsedToobEntry {
    fn end_excl(self) -> Option<u32> {
        self.start_sector.checked_add(self.num_sectors)
    }
}

/// Pure, read-only structural classifier for a 512-byte `/dev/ffx00` Sector 0 `TOOB`.
pub fn classify_ffx00_toob(
    sector0: &[u8; 512],
    total_sectors: u32,
) -> Result<Ffx00ToobKind, UnsupportedReason> {
    if !(MIN_PLAUSIBLE_FFX00_SECTORS..=MAX_PLAUSIBLE_FFX00_SECTORS).contains(&total_sectors) {
        return Err(UnsupportedReason::Ffx00Geometry { total_sectors });
    }
    let magic = u32::from_le_bytes([sector0[0], sector0[1], sector0[2], sector0[3]]);
    if magic != TOOB_MAGIC {
        return Err(UnsupportedReason::Ffx00InvalidToob {
            detail: format!("missing TOOB magic (got 0x{magic:08x})"),
        });
    }
    let count = u32::from_le_bytes([sector0[4], sector0[5], sector0[6], sector0[7]]) as usize;
    if count == 0 || count > TOOB_MAX_ENTRIES {
        return Err(UnsupportedReason::Ffx00InvalidToob {
            detail: format!("invalid TOOB entry count {count}"),
        });
    }

    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = TOOB_ENTRIES_OFFSET + i * (TOOB_ENTRY_SIZE as usize);
        let kind = u32::from_le_bytes(sector0[off..off + 4].try_into().unwrap());
        let entry_size = u32::from_le_bytes(sector0[off + 4..off + 8].try_into().unwrap());
        let payload_bytes = u32::from_le_bytes(sector0[off + 8..off + 12].try_into().unwrap());
        let start_sector = u32::from_le_bytes(sector0[off + 12..off + 16].try_into().unwrap());
        let num_sectors = u32::from_le_bytes(sector0[off + 16..off + 20].try_into().unwrap());

        if entry_size != TOOB_ENTRY_SIZE {
            return Err(UnsupportedReason::Ffx00InvalidToob {
                detail: format!("entry[{i}] entry_size={entry_size} != {TOOB_ENTRY_SIZE}"),
            });
        }
        let end_excl = start_sector.checked_add(num_sectors).ok_or_else(|| {
            UnsupportedReason::Ffx00InvalidToob {
                detail: format!("entry[{i}] sector overflow"),
            }
        })?;
        if start_sector == 0 || num_sectors == 0 || end_excl > total_sectors {
            return Err(UnsupportedReason::Ffx00InvalidToob {
                detail: format!(
                    "entry[{i}] range [{start_sector}..{end_excl}) outside 1..{total_sectors}"
                ),
            });
        }
        let capacity = u64::from(num_sectors) * SECTOR_SIZE;
        if payload_bytes == 0 || u64::from(payload_bytes) > capacity {
            return Err(UnsupportedReason::Ffx00InvalidToob {
                detail: format!("entry[{i}] payload_bytes={payload_bytes} outside 1..={capacity}"),
            });
        }
        entries.push(ParsedToobEntry {
            kind,
            start_sector,
            num_sectors,
        });
    }

    let max_end_excl = total_sectors.saturating_sub(IBC_TAIL_HEADROOM_SECTORS);
    let k = entries.iter().find(|e| e.kind == TOOB_TYPE_KERNEL);
    let c = entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE);
    let i = entries.iter().find(|e| e.kind == TOOB_TYPE_INITRD);

    // 1. Two-Stage Stage 1 / Option A2 2-entry TOOB: type=0 @ (cmdline + 16), type=2 aligned to 512
    if let (2, Some(k), Some(c), None) = (entries.len(), k, c, i) {
        if c.num_sectors == 1
            && c.start_sector >= FFX00_SLOT_ALIGN_SECTORS
            && (c.start_sector % FFX00_SLOT_ALIGN_SECTORS) == 0
            && k.start_sector == c.start_sector.saturating_add(16)
            && k.end_excl().is_some_and(|e| e <= max_end_excl)
        {
            return Ok(Ffx00ToobKind::Stage1TwoEntry);
        }
    }

    // 2. Legacy 3-entry Split-TOOB: type=0 @ (cmdline + 16), type=2 aligned to 512, type=1 after kernel
    if let (3, Some(k), Some(c), Some(i)) = (entries.len(), k, c, i) {
        if c.num_sectors == 1
            && c.start_sector >= FFX00_SLOT_ALIGN_SECTORS
            && (c.start_sector % FFX00_SLOT_ALIGN_SECTORS) == 0
            && k.start_sector == c.start_sector.saturating_add(16)
            && k.end_excl().is_some_and(|ke| i.start_sector >= ke)
            && (i.start_sector % 16) == 0
            && i.end_excl().is_some_and(|ie| ie <= max_end_excl)
        {
            return Ok(Ffx00ToobKind::LegacySplitThreeEntry);
        }
    }

    // 3. Factory Mazda Connect Stock TOOB: kernel starts at low Stock sector (< 512) and all
    //    entries stay strictly below the IBC tail headroom ceiling.
    if let Some(k) = k {
        if k.start_sector < FFX00_SLOT_ALIGN_SECTORS
            && entries
                .iter()
                .all(|e| e.end_excl().is_some_and(|end| end <= max_end_excl))
        {
            return Ok(Ffx00ToobKind::FactoryStock);
        }
    }

    Err(UnsupportedReason::Ffx00UnknownLayout)
}

struct ValidatedMbrParts {
    p1: MbrPartition,
    p2: MbrPartition,
    p3: Option<MbrPartition>,
    p4: Option<MbrPartition>,
}

fn validate_emmc_mbr(
    mbr: &[u8; 512],
    total_sectors: u64,
) -> Result<ValidatedMbrParts, UnsupportedReason> {
    if mbr[MBR_SIG_OFFSET..512] != MBR_SIGNATURE {
        return Err(UnsupportedReason::MbrSignatureInvalid);
    }

    let mut parts: [Option<MbrPartition>; 4] = [None; 4];
    for (idx, slot) in parts.iter_mut().enumerate() {
        let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
        *slot = decode_mbr_entry(&mbr[off..off + MBR_ENTRY_SIZE], (idx + 1) as u8);
    }

    if parts
        .iter()
        .flatten()
        .any(|p| p.partition_type == MBR_TYPE_GPT_PROTECTIVE)
    {
        return Err(UnsupportedReason::GptNotSupported);
    }

    let populated: Vec<MbrPartition> = parts.iter().flatten().copied().collect();
    for p in &populated {
        if p.start_sector == 0 || p.sector_count == 0 {
            return Err(UnsupportedReason::MbrPartitionBounds {
                detail: format!("p{} has zero start or sector_count", p.index),
            });
        }
        let Ok(end) = p.end_sector() else {
            return Err(UnsupportedReason::MbrPartitionBounds {
                detail: format!("p{} sector overflow", p.index),
            });
        };
        if end > total_sectors {
            return Err(UnsupportedReason::MbrPartitionBounds {
                detail: format!("p{} end {end} > disk {total_sectors}", p.index),
            });
        }
    }
    for i in 0..populated.len() {
        for j in (i + 1)..populated.len() {
            let a = populated[i];
            let b = populated[j];
            let a_end = a.end_sector().unwrap_or(u64::MAX);
            let b_end = b.end_sector().unwrap_or(u64::MAX);
            if a.start_sector < b_end && b.start_sector < a_end {
                return Err(UnsupportedReason::MbrPartitionBounds {
                    detail: format!("p{} overlaps p{}", a.index, b.index),
                });
            }
        }
    }

    let (Some(p1), Some(p2)) = (parts[0], parts[1]) else {
        return Err(UnsupportedReason::MissingFactoryPartitions);
    };
    Ok(ValidatedMbrParts {
        p1,
        p2,
        p3: parts[2],
        p4: parts[3],
    })
}

fn validate_boot1_state(boot1: Boot1ProbeState) -> Result<(), UnsupportedReason> {
    match boot1 {
        Boot1ProbeState::Unavailable => Err(UnsupportedReason::Boot1Unavailable),
        Boot1ProbeState::UnknownNonZero { first4 } => {
            Err(UnsupportedReason::Boot1UnknownData { first4 })
        }
        Boot1ProbeState::TooSmall { bytes } => Err(UnsupportedReason::Boot1TooSmall { bytes }),
        Boot1ProbeState::Blank
        | Boot1ProbeState::HasMzb1
        | Boot1ProbeState::HasLegacyMzb1V1
        | Boot1ProbeState::HasLegacyGreenlight => Ok(()),
    }
}

fn classify_two_stage_four_part(
    p1: MbrPartition,
    p2: MbrPartition,
    p3: MbrPartition,
    p4: MbrPartition,
    toob_kind: Ffx00ToobKind,
    boot1: Boot1ProbeState,
) -> CmuStorageState {
    let p2_end = p2.end_sector().unwrap_or(0);
    let p1_end = p1.end_sector().unwrap_or(0);
    let p3_end = p3.end_sector().unwrap_or(0);
    if p1.partition_type != MBR_TYPE_LINUX
        || p2.partition_type != MBR_TYPE_LINUX
        || p3.partition_type != MBR_TYPE_LINUX
        || p4.partition_type != MBR_TYPE_LINUX
    {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
            detail: format!(
                "partition types p1=0x{:02x} p2=0x{:02x} p3=0x{:02x} p4=0x{:02x} (expected Linux 0x83)",
                p1.partition_type, p2.partition_type, p3.partition_type, p4.partition_type
            ),
        });
    }
    if p2_end > p1.start_sector || p1_end > p3.start_sector || p3_end > p4.start_sector {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
            detail: "4-partition eMMC order does not match Mazda p2 -> p1 -> p3 -> p4".to_string(),
        });
    }
    if p3.sector_count != STAGE2_P3_SECTORS {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
            detail: format!(
                "p3 size {} sectors != Two-Stage {} sectors",
                p3.sector_count, STAGE2_P3_SECTORS
            ),
        });
    }
    match (toob_kind, boot1) {
        (Ffx00ToobKind::Stage1TwoEntry, Boot1ProbeState::HasMzb1) => {
            CmuStorageState::TwoStageInstalled
        }
        (Ffx00ToobKind::Stage1TwoEntry, Boot1ProbeState::HasLegacyMzb1V1) => {
            CmuStorageState::IncompleteRecovery {
                detail: "4-partition eMMC uses legacy MZB1 v1; upgrade or reinstall to migrate to MZB1 v2"
                    .to_string(),
            }
        }
        (Ffx00ToobKind::FactoryStock, _)
        | (Ffx00ToobKind::Stage1TwoEntry, Boot1ProbeState::Blank)
        | (Ffx00ToobKind::Stage1TwoEntry, Boot1ProbeState::HasLegacyGreenlight) => {
            CmuStorageState::IncompleteRecovery {
                detail: "4-partition eMMC without finalized Stage 1 + MZB1 commit".to_string(),
            }
        }
        _ => CmuStorageState::UnsupportedStorage(UnsupportedReason::LayoutMismatch {
            detail: "4-partition eMMC paired with unexpected /dev/ffx00 or boot1 state".to_string(),
        }),
    }
}

fn classify_legacy_three_part(
    p1: MbrPartition,
    p2: MbrPartition,
    p3: MbrPartition,
    toob_kind: Ffx00ToobKind,
) -> CmuStorageState {
    let p2_end = p2.end_sector().unwrap_or(0);
    let p1_end = p1.end_sector().unwrap_or(0);
    if p1.partition_type != MBR_TYPE_LINUX
        || p2.partition_type != MBR_TYPE_LINUX
        || p3.partition_type != MBR_TYPE_LINUX
    {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
            detail: format!(
                "partition types p1=0x{:02x} p2=0x{:02x} p3=0x{:02x} (expected Linux 0x83)",
                p1.partition_type, p2.partition_type, p3.partition_type
            ),
        });
    }
    if p2_end > p1.start_sector || p1_end > p3.start_sector {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
            detail: "3-partition eMMC order does not match Mazda p2 -> p1 -> p3".to_string(),
        });
    }
    match toob_kind {
        Ffx00ToobKind::LegacySplitThreeEntry | Ffx00ToobKind::Stage1TwoEntry => {
            CmuStorageState::LegacyThreePartInstalled
        }
        Ffx00ToobKind::FactoryStock => CmuStorageState::IncompleteRecovery {
            detail: "3-partition eMMC with Stock /dev/ffx00 TOOB".to_string(),
        },
    }
}

/// Strictly read-only upfront classifier for Mazda Gen-1 CMU internal storage.
pub fn classify_cmu_storage(snap: &CmuStorageSnapshot) -> CmuStorageState {
    if snap.emmc_total_sectors < MIN_PLAUSIBLE_EMMC_SECTORS {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::EmmcGeometry {
            total_sectors: snap.emmc_total_sectors,
        });
    }
    let Some(ref mbr) = snap.emmc_mbr else {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::EmmcUnreadable);
    };
    let parts = match validate_emmc_mbr(mbr, snap.emmc_total_sectors) {
        Ok(p) => p,
        Err(reason) => return CmuStorageState::UnsupportedStorage(reason),
    };
    if let Err(reason) = validate_boot1_state(snap.boot1) {
        return CmuStorageState::UnsupportedStorage(reason);
    }

    let (Some(ffx_total), Some(ref ffx_s0)) = (snap.ffx00_total_sectors, snap.ffx00_sector0) else {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::Ffx00Unreadable);
    };
    let toob_kind = match classify_ffx00_toob(ffx_s0, ffx_total) {
        Ok(k) => k,
        Err(reason) => return CmuStorageState::UnsupportedStorage(reason),
    };

    // Active recovery journal overrides transitional partition states once basic safety checks pass.
    if snap.has_incomplete_recovery_journal {
        return CmuStorageState::IncompleteRecovery {
            detail: "active MZD_RECOVERY/journal.toml detected".to_string(),
        };
    }

    let geom = DiskGeometry {
        sector_size: SECTOR_SIZE,
        total_sectors: snap.emmc_total_sectors,
    };
    match (parts.p3, parts.p4) {
        (None, None) => {
            if let Err(e) = parse_factory_mbr_sector(mbr, geom) {
                return CmuStorageState::UnsupportedStorage(
                    UnsupportedReason::UnsupportedFactoryMbr {
                        detail: e.to_string(),
                    },
                );
            }
            match (toob_kind, snap.boot1) {
                (
                    Ffx00ToobKind::FactoryStock,
                    Boot1ProbeState::HasMzb1 | Boot1ProbeState::HasLegacyMzb1V1,
                ) => CmuStorageState::IncompleteRecovery {
                    detail: "2-partition MBR with Stock TOOB but residual MZB1 on boot1"
                        .to_string(),
                },
                (Ffx00ToobKind::FactoryStock, _) => CmuStorageState::BoneStockClean,
                (Ffx00ToobKind::Stage1TwoEntry | Ffx00ToobKind::LegacySplitThreeEntry, _) => {
                    CmuStorageState::IncompleteRecovery {
                        detail: "2-partition MBR with non-Stock /dev/ffx00 TOOB".to_string(),
                    }
                }
            }
        }
        (Some(p3), Some(p4)) => {
            classify_two_stage_four_part(parts.p1, parts.p2, p3, p4, toob_kind, snap.boot1)
        }
        (Some(p3), None) => classify_legacy_three_part(parts.p1, parts.p2, p3, toob_kind),
        (None, Some(_)) => {
            CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
                detail: "eMMC MBR has p4 populated without p3".to_string(),
            })
        }
    }
}
