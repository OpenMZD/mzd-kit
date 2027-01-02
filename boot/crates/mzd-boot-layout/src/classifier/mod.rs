// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only Mazda Connect Gen-1 CMU internal storage classifier (`Guard #3`).
//!
//! Pure, `#![forbid(unsafe_code)]` classifier that inspects a read-only
//! [`CmuStorageSnapshot`] (eMMC MBR + total sectors, `mmcblk0boot1` state, and `/dev/ffx00`
//! Sector 0 + capacity) strictly upfront on Stage 2 entry.
//!
//! Any unrecognized, incompatible, or unsafe CMU storage layout (e.g., GPT disk, unknown non-zero
//! `mmcblk0boot1` bytes, corrupt/missing MBR or `/dev/ffx00` `TOOB`, missing factory `p1`/`p2`, or
//! third-party partitions) classifies as [`CmuStorageState::UnsupportedStorage`] with a stable
//! diagnostic code BEFORE any install or flash write can be attempted.

#![forbid(unsafe_code)]

#[cfg(test)]
mod tests;

use crate::mbr::{decode_mbr_sector_entries, validate_part_bounds};
use crate::toob::{parse_toob_sector0, TOOB_TYPE_CMDLINE, TOOB_TYPE_INITRD, TOOB_TYPE_KERNEL};
use crate::two_stage_mbr::STAGE2_P3_SECTORS;
use crate::{parse_factory_mbr_sector, DiskGeometry, MbrPartition, MBR_TYPE_LINUX, SECTOR_SIZE};
use std::fmt;

/// Minimum plausible eMMC user-area size (`512 MiB` = `1,048,576` 512-byte sectors).
pub const MIN_PLAUSIBLE_EMMC_SECTORS: u64 = 1_048_576;
/// Minimum plausible `/dev/ffx00` capacity (`8 MiB` = `16,384` 512-byte sectors).
pub const MIN_PLAUSIBLE_FFX00_SECTORS: u32 = 16_384;
/// Maximum plausible `/dev/ffx00` capacity (`128 MiB` = `262,144` 512-byte sectors).
pub const MAX_PLAUSIBLE_FFX00_SECTORS: u32 = 262_144;
/// Mandatory IBC `0x00912af8` bulk-read off-by-one tail headroom (`64` sectors).
const IBC_TAIL_HEADROOM_SECTORS: u32 = 64;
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
    /// Contains a valid `MZF1` factory anchor without `MZB1` (e.g. restored CMU or mid-install).
    HasFactoryAnchor,
    /// Non-blank unknown bytes (neither blank nor recognized `MZB1`/`MZF1`).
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
    /// Interrupted Install or Restore Factory (mid-transition partition/`TOOB`/`MZB1` state).
    /// Safe to retry Install or Restore Factory cleanly.
    IncompleteRecovery { detail: String },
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
            Self::UnsupportedStorage(_) => "UnsupportedStorage",
        }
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
    let table = parse_toob_sector0(sector0, total_sectors).map_err(|e| {
        UnsupportedReason::Ffx00InvalidToob {
            detail: e.to_string(),
        }
    })?;
    let entries = &table.entries;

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
            && k.end_sector_excl().is_some_and(|e| e <= max_end_excl)
        {
            return Ok(Ffx00ToobKind::Stage1TwoEntry);
        }
    }

    // 2. Factory Mazda Connect Stock TOOB: kernel starts at low Stock sector (< 512) and all
    //    entries stay strictly below the IBC tail headroom ceiling.
    if let Some(k) = k {
        if k.start_sector < FFX00_SLOT_ALIGN_SECTORS
            && entries
                .iter()
                .all(|e| e.end_sector_excl().is_some_and(|end| end <= max_end_excl))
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
    let parts =
        decode_mbr_sector_entries(mbr).map_err(|_| UnsupportedReason::MbrSignatureInvalid)?;

    if parts
        .iter()
        .flatten()
        .any(|p| p.partition_type == MBR_TYPE_GPT_PROTECTIVE)
    {
        return Err(UnsupportedReason::GptNotSupported);
    }

    let populated: Vec<MbrPartition> = parts.iter().flatten().copied().collect();
    for p in &populated {
        validate_part_bounds(p, total_sectors).map_err(|e| {
            UnsupportedReason::MbrPartitionBounds {
                detail: format!("p{}: {e}", p.index),
            }
        })?;
    }
    for i in 0..populated.len() {
        for j in (i + 1)..populated.len() {
            if populated[i].overlaps(&populated[j]).unwrap_or(true) {
                return Err(UnsupportedReason::MbrPartitionBounds {
                    detail: format!("p{} overlaps p{}", populated[i].index, populated[j].index),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidBoot1State {
    Blank,
    HasMzb1,
    HasFactoryAnchor,
}

fn validate_boot1_state(boot1: Boot1ProbeState) -> Result<ValidBoot1State, UnsupportedReason> {
    match boot1 {
        Boot1ProbeState::Unavailable => Err(UnsupportedReason::Boot1Unavailable),
        Boot1ProbeState::UnknownNonZero { first4 } => {
            Err(UnsupportedReason::Boot1UnknownData { first4 })
        }
        Boot1ProbeState::TooSmall { bytes } => Err(UnsupportedReason::Boot1TooSmall { bytes }),
        Boot1ProbeState::Blank => Ok(ValidBoot1State::Blank),
        Boot1ProbeState::HasMzb1 => Ok(ValidBoot1State::HasMzb1),
        Boot1ProbeState::HasFactoryAnchor => Ok(ValidBoot1State::HasFactoryAnchor),
    }
}

fn classify_two_stage_four_part(
    p1: MbrPartition,
    p2: MbrPartition,
    p3: MbrPartition,
    p4: MbrPartition,
    toob_kind: Ffx00ToobKind,
    boot1: ValidBoot1State,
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
        (Ffx00ToobKind::Stage1TwoEntry, ValidBoot1State::HasMzb1) => {
            CmuStorageState::TwoStageInstalled
        }
        (Ffx00ToobKind::FactoryStock, _)
        | (Ffx00ToobKind::Stage1TwoEntry, ValidBoot1State::Blank)
        | (Ffx00ToobKind::Stage1TwoEntry, ValidBoot1State::HasFactoryAnchor) => {
            CmuStorageState::IncompleteRecovery {
                detail: "4-partition eMMC without finalized Stage 1 + MZB1 commit".to_string(),
            }
        }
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
    let valid_boot1 = match validate_boot1_state(snap.boot1) {
        Ok(b) => b,
        Err(reason) => return CmuStorageState::UnsupportedStorage(reason),
    };

    let (Some(ffx_total), Some(ref ffx_s0)) = (snap.ffx00_total_sectors, snap.ffx00_sector0) else {
        return CmuStorageState::UnsupportedStorage(UnsupportedReason::Ffx00Unreadable);
    };
    let toob_kind = match classify_ffx00_toob(ffx_s0, ffx_total) {
        Ok(k) => k,
        Err(reason) => return CmuStorageState::UnsupportedStorage(reason),
    };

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
            match (toob_kind, valid_boot1) {
                (Ffx00ToobKind::FactoryStock, ValidBoot1State::HasMzb1) => {
                    CmuStorageState::IncompleteRecovery {
                        detail: "2-partition MBR with Stock TOOB but residual MZB1 on boot1"
                            .to_string(),
                    }
                }
                (Ffx00ToobKind::FactoryStock, _) => CmuStorageState::BoneStockClean,
                (Ffx00ToobKind::Stage1TwoEntry, _) => CmuStorageState::IncompleteRecovery {
                    detail: "2-partition MBR with non-Stock /dev/ffx00 TOOB".to_string(),
                },
            }
        }
        (Some(p3), Some(p4)) => {
            classify_two_stage_four_part(parts.p1, parts.p2, p3, p4, toob_kind, valid_boot1)
        }
        (Some(_), None) => {
            CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
                detail: "unexpected 3-partition eMMC MBR (expected 2-partition factory or 4-partition Two-Stage)".to_string(),
            })
        }
        (None, Some(_)) => {
            CmuStorageState::UnsupportedStorage(UnsupportedReason::UnexpectedPartitions {
                detail: "eMMC MBR has p4 populated without p3".to_string(),
            })
        }
    }
}
