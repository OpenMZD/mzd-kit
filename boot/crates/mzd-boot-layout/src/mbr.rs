// SPDX-License-Identifier: GPL-3.0-or-later
//! MBR geometry, partition bounds validation, and 16-byte entry encoding/decoding shared across
//! `mzd-boot-layout`.

#![forbid(unsafe_code)]

use crate::{
    LayoutError, DEFAULT_ALIGN_SECTORS, HARDWARE_EMMC_TOTAL_SECTORS, HARDWARE_FACTORY_P1_SECTORS,
    HARDWARE_FACTORY_P1_START_SECTOR, HARDWARE_FACTORY_P2_SECTORS,
    HARDWARE_FACTORY_P2_START_SECTOR, MBR_ENTRY_SIZE, MBR_SIGNATURE, MBR_SIG_OFFSET,
    MBR_TABLE_OFFSET, MBR_TYPE_LINUX, MIB, SECTOR_SIZE,
};

/// Physical eMMC user-area disk geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskGeometry {
    pub sector_size: u64,
    pub total_sectors: u64,
}

impl DiskGeometry {
    /// Verified live-hardware `MMC04G` geometry (`7,684,096` sectors = `3,934,257,152 B` at 512 B/sector).
    pub const fn hardware_mmc04g() -> Self {
        Self {
            sector_size: SECTOR_SIZE,
            total_sectors: HARDWARE_EMMC_TOTAL_SECTORS,
        }
    }

    /// Total capacity in bytes, checked for overflow.
    pub fn total_bytes(&self) -> Result<u64, LayoutError> {
        self.total_sectors
            .checked_mul(self.sector_size)
            .ok_or(LayoutError::ArithmeticOverflow("disk total_bytes"))
    }
}

/// Single primary MBR partition entry (1..=4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MbrPartition {
    pub index: u8,
    pub start_sector: u64,
    pub sector_count: u64,
    pub partition_type: u8,
    pub bootable: bool,
}

impl MbrPartition {
    /// Exclusive end sector (`start_sector + sector_count`).
    pub fn end_sector(&self) -> Result<u64, LayoutError> {
        self.start_sector
            .checked_add(self.sector_count)
            .ok_or(LayoutError::ArithmeticOverflow("partition end_sector"))
    }

    /// Size in bytes (assuming 512-byte sectors).
    pub fn size_bytes(&self, sector_size: u64) -> Result<u64, LayoutError> {
        self.sector_count
            .checked_mul(sector_size)
            .ok_or(LayoutError::ArithmeticOverflow("partition size_bytes"))
    }

    /// Size in whole MiB (floor).
    pub fn size_mib(&self, sector_size: u64) -> Result<u64, LayoutError> {
        Ok(self.size_bytes(sector_size)? / MIB)
    }

    /// Whether two partitions overlap on disk.
    pub fn overlaps(&self, other: &Self) -> Result<bool, LayoutError> {
        let a_end = self.end_sector()?;
        let b_end = other.end_sector()?;
        Ok(self.start_sector < b_end && other.start_sector < a_end)
    }
}

/// Pre-install factory MBR layout of `mmcblk0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FactoryMbrLayout {
    pub disk: DiskGeometry,
    pub p1: MbrPartition,
    pub p2: MbrPartition,
    pub p3: Option<MbrPartition>,
    pub p4: Option<MbrPartition>,
}

impl FactoryMbrLayout {
    /// Verified live-hardware `MMC04G` factory MBR layout:
    /// - `p2` (`/tmp/mnt/data_persist`): sectors `16..=1,171,967` (`1,171,952` sectors = `572.24 MiB`, FIRST on disk)
    /// - `p1` (`/tmp/mnt/resources`):    sectors `1,171,968..=7,684,095` (`6,512,128` sectors = `3,179.75 MiB`, AT TAIL)
    pub const fn hardware_factory() -> Self {
        Self {
            disk: DiskGeometry::hardware_mmc04g(),
            p1: MbrPartition {
                index: 1,
                start_sector: HARDWARE_FACTORY_P1_START_SECTOR,
                sector_count: HARDWARE_FACTORY_P1_SECTORS,
                partition_type: MBR_TYPE_LINUX,
                bootable: false,
            },
            p2: MbrPartition {
                index: 2,
                start_sector: HARDWARE_FACTORY_P2_START_SECTOR,
                sector_count: HARDWARE_FACTORY_P2_SECTORS,
                partition_type: MBR_TYPE_LINUX,
                bootable: false,
            },
            p3: None,
            p4: None,
        }
    }

    /// Fail-closed validation of the factory MBR before planning any mutation.
    pub fn validate(&self) -> Result<(), LayoutError> {
        if self.disk.sector_size != SECTOR_SIZE {
            return Err(LayoutError::UnsupportedSectorSize(self.disk.sector_size));
        }
        if self.disk.total_sectors <= DEFAULT_ALIGN_SECTORS {
            return Err(LayoutError::InvalidFactoryLayout(
                "disk total_sectors too small",
            ));
        }
        if self.p3.is_some() || self.p4.is_some() {
            return Err(LayoutError::NonFactoryPartitionsPresent);
        }
        if self.p1.index != 1 || self.p2.index != 2 {
            return Err(LayoutError::InvalidFactoryLayout(
                "expected partition indices p1=1 and p2=2",
            ));
        }
        if self.p1.partition_type != MBR_TYPE_LINUX || self.p2.partition_type != MBR_TYPE_LINUX {
            return Err(LayoutError::InvalidFactoryLayout(
                "factory p1 and p2 must have Linux MBR partition type 0x83",
            ));
        }
        validate_part_bounds(&self.p1, self.disk.total_sectors)?;
        validate_part_bounds(&self.p2, self.disk.total_sectors)?;
        if self.p1.overlaps(&self.p2)? {
            return Err(LayoutError::OverlappingPartitions("factory p1 and p2"));
        }
        Ok(())
    }
}

pub(crate) fn ceil_div_u128(n: u128, d: u128) -> u128 {
    if n == 0 {
        0
    } else {
        (n - 1) / d + 1
    }
}

pub(crate) fn validate_part_bounds(
    p: &MbrPartition,
    total_sectors: u64,
) -> Result<(), LayoutError> {
    if p.start_sector == 0 {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition overlaps MBR sector 0",
        ));
    }
    if p.sector_count == 0 {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition has zero sector_count",
        ));
    }
    let end = p.end_sector()?;
    if end > total_sectors {
        return Err(LayoutError::InvalidFactoryLayout(
            "partition exceeds disk total_sectors",
        ));
    }
    Ok(())
}

pub(crate) fn decode_mbr_entry(raw: &[u8], index: u8) -> Option<MbrPartition> {
    let partition_type = raw[4];
    let start_sector = u64::from(u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]));
    let sector_count = u64::from(u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]));
    if partition_type == 0 && start_sector == 0 && sector_count == 0 {
        return None;
    }
    Some(MbrPartition {
        index,
        start_sector,
        sector_count,
        partition_type,
        bootable: raw[0] == 0x80,
    })
}

pub(crate) fn encode_mbr_entry(part: &MbrPartition) -> Result<[u8; MBR_ENTRY_SIZE], LayoutError> {
    let start_lba = u32::try_from(part.start_sector)
        .map_err(|_| LayoutError::ArithmeticOverflow("two_stage mbr start_lba u32"))?;
    let count_lba = u32::try_from(part.sector_count)
        .map_err(|_| LayoutError::ArithmeticOverflow("two_stage mbr sector_count u32"))?;
    let mut out = [0u8; MBR_ENTRY_SIZE];
    out[0] = if part.bootable { 0x80 } else { 0x00 };
    out[1] = 0xFE;
    out[2] = 0xFF;
    out[3] = 0xFF;
    out[4] = part.partition_type;
    out[5] = 0xFE;
    out[6] = 0xFF;
    out[7] = 0xFF;
    out[8..12].copy_from_slice(&start_lba.to_le_bytes());
    out[12..16].copy_from_slice(&count_lba.to_le_bytes());
    Ok(out)
}

pub(crate) fn decode_mbr_sector_entries(
    sector0: &[u8; 512],
) -> Result<[Option<MbrPartition>; 4], LayoutError> {
    if sector0[MBR_SIG_OFFSET..512] != MBR_SIGNATURE {
        return Err(LayoutError::InvalidFactoryLayout(
            "missing 0x55AA MBR boot signature",
        ));
    }
    let mut parts = [None; 4];
    for (idx, slot) in parts.iter_mut().enumerate() {
        let off = MBR_TABLE_OFFSET + idx * MBR_ENTRY_SIZE;
        *slot = decode_mbr_entry(&sector0[off..off + MBR_ENTRY_SIZE], (idx + 1) as u8);
    }
    Ok(parts)
}

pub(crate) fn validate_parts_non_overlapping(
    parts: &[MbrPartition],
    label: &'static str,
) -> Result<(), LayoutError> {
    for i in 0..parts.len() {
        for j in (i + 1)..parts.len() {
            if parts[i].overlaps(&parts[j])? {
                return Err(LayoutError::OverlappingPartitions(label));
            }
        }
    }
    Ok(())
}

/// Parse a raw 512-byte MBR sector into a validated `FactoryMbrLayout`.
pub fn parse_factory_mbr_sector(
    sector0: &[u8; 512],
    disk: DiskGeometry,
) -> Result<FactoryMbrLayout, LayoutError> {
    let [e1, e2, e3, e4] = decode_mbr_sector_entries(sector0)?;
    let p1 = e1.ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p1"))?;
    let p2 = e2.ok_or(LayoutError::InvalidFactoryLayout("missing MBR entry p2"))?;
    let layout = FactoryMbrLayout {
        disk,
        p1,
        p2,
        p3: e3,
        p4: e4,
    };
    layout.validate()?;
    Ok(layout)
}
