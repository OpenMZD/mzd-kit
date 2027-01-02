// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust (`#![forbid(unsafe_code)]`) `/dev/ffx00` Sector-0 `"TOOB"` table parser.
//!
//! Single source of truth shared across `mzd-boot-layout::classifier`, `mzd-boot-kexec::toob`,
//! and `mzd-option-a2-ffx00::toob`.

#![forbid(unsafe_code)]

use crate::SECTOR_SIZE;

/// Little-endian `"TOOB"` magic at offset 0 of `/dev/ffx00` Sector 0.
pub const TOOB_MAGIC: u32 = 0x424f_4f54;
/// Byte offset of the 20-byte entry array inside Sector 0.
pub const TOOB_ENTRIES_OFFSET: usize = 0x40;
/// Fixed byte size of each `"TOOB"` table entry (`20 B`).
pub const TOOB_ENTRY_SIZE: u32 = 20;
/// Maximum number of 20-byte entries that fit inside Sector 0 (`(512 - 0x40) / 20 = 22`).
pub const TOOB_MAX_ENTRIES: usize = (512 - TOOB_ENTRIES_OFFSET) / (TOOB_ENTRY_SIZE as usize);
/// `TOOB` entry type for the ARM32 kernel / Stage 1 `zImage`.
pub const TOOB_TYPE_KERNEL: u32 = 0;
/// `TOOB` entry type for the Stock `3.0.35` initrd.
pub const TOOB_TYPE_INITRD: u32 = 1;
/// `TOOB` entry type for the NUL-terminated kernel command line.
pub const TOOB_TYPE_CMDLINE: u32 = 2;

/// One parsed 20-byte `TOOB` table entry from Sector 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToobEntry {
    pub kind: u32,
    pub entry_size: u32,
    pub payload_bytes: u32,
    pub start_sector: u32,
    pub num_sectors: u32,
}

impl ToobEntry {
    /// Exclusive end sector (`start_sector + num_sectors`), checked for overflow.
    pub fn end_sector_excl(&self) -> Option<u32> {
        self.start_sector.checked_add(self.num_sectors)
    }
}

/// Parsed Sector-0 `"TOOB"` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToobTable {
    pub entries: Vec<ToobEntry>,
}

/// Structural parse error for a 512-byte `/dev/ffx00` Sector 0 `"TOOB"` block.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ToobParseError(pub String);

/// Parse and structurally validate a 512-byte `/dev/ffx00` Sector 0 `"TOOB"` block against
/// `total_sectors`.
pub fn parse_toob_sector0(sector0: &[u8], total_sectors: u32) -> Result<ToobTable, ToobParseError> {
    if sector0.len() != SECTOR_SIZE as usize {
        return Err(ToobParseError(format!(
            "sector 0 must be exactly {SECTOR_SIZE} bytes, got {}",
            sector0.len()
        )));
    }
    let magic = u32::from_le_bytes(sector0[0..4].try_into().unwrap());
    if magic != TOOB_MAGIC {
        return Err(ToobParseError(format!(
            "sector 0 missing TOOB magic (got 0x{magic:08x}, expected 0x{TOOB_MAGIC:08x})"
        )));
    }
    let count = u32::from_le_bytes(sector0[4..8].try_into().unwrap()) as usize;
    if count == 0 || count > TOOB_MAX_ENTRIES {
        return Err(ToobParseError(format!(
            "invalid TOOB count {count} (must be 1..={TOOB_MAX_ENTRIES})"
        )));
    }

    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let off = TOOB_ENTRIES_OFFSET + i * (TOOB_ENTRY_SIZE as usize);
        let entry = ToobEntry {
            kind: u32::from_le_bytes(sector0[off..off + 4].try_into().unwrap()),
            entry_size: u32::from_le_bytes(sector0[off + 4..off + 8].try_into().unwrap()),
            payload_bytes: u32::from_le_bytes(sector0[off + 8..off + 12].try_into().unwrap()),
            start_sector: u32::from_le_bytes(sector0[off + 12..off + 16].try_into().unwrap()),
            num_sectors: u32::from_le_bytes(sector0[off + 16..off + 20].try_into().unwrap()),
        };
        if entry.entry_size != TOOB_ENTRY_SIZE {
            return Err(ToobParseError(format!(
                "TOOB entry[{i}] has invalid entry_size {} (expected {TOOB_ENTRY_SIZE})",
                entry.entry_size
            )));
        }
        let end = entry
            .end_sector_excl()
            .ok_or_else(|| ToobParseError(format!("TOOB entry[{i}] sector overflow")))?;
        if entry.start_sector == 0 || entry.num_sectors == 0 || end > total_sectors {
            return Err(ToobParseError(format!(
                "TOOB entry[{i}] range [{}..{end}) outside 1..{total_sectors}",
                entry.start_sector
            )));
        }
        let capacity = u64::from(entry.num_sectors) * SECTOR_SIZE;
        if entry.payload_bytes == 0 || u64::from(entry.payload_bytes) > capacity {
            return Err(ToobParseError(format!(
                "TOOB entry[{i}] payload_bytes {} outside [1, {capacity}]",
                entry.payload_bytes
            )));
        }
        entries.push(entry);
    }

    Ok(ToobTable { entries })
}
