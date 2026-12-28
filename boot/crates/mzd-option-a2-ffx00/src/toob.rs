// SPDX-License-Identifier: GPL-3.0-or-later
//! Sector-0 `TOOB` table parsing, dynamic `/dev/ffx00` geometry calculation, and instruction-exact
//! IBC 1.68.21 `0x00912af8` FlashFX bulk-read bounds simulation.

use crate::{
    FFX00_MAX_TOTAL_SECTORS, FFX00_MIN_TOTAL_SECTORS, FFX00_PAYLOAD_OFFSET_FROM_CMDLINE,
    FFX00_SLOT_ALIGN_SECTORS, FFX00_TOTAL_SECTORS, IBC_SIM_SPP_VALUES, IBC_TAIL_HEADROOM_SECTORS,
    LINUX7_CMDLINE_SECTOR, LINUX7_KERNEL_START_SECTOR, LINUX7_MAX_END_SECTOR_EXCL, OptionA2Error,
    SECTOR_SIZE, SPLIT_INITRD_ALIGN_SECTORS, SPLIT_KERNEL_MAX_BYTES, STOCK_EMBED_SECTOR_COUNT,
    STOCK_PROTECTED_FIRST_SECTOR, STOCK_PROTECTED_LAST_SECTOR_INCL, STOCK_TAIL_GUARD_SECTORS,
    TOOB_ENTRIES_OFFSET, TOOB_ENTRY_SIZE, TOOB_MAGIC, TOOB_MAX_ENTRIES, TOOB_TYPE_CMDLINE,
    TOOB_TYPE_INITRD, TOOB_TYPE_KERNEL,
};

/// One parsed 20-byte `TOOB` table entry from sector 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToobEntry {
    pub kind: u32,
    pub entry_size: u32,
    pub payload_bytes: u32,
    pub start_sector: u32,
    pub num_sectors: u32,
}

impl ToobEntry {
    pub fn end_sector_excl(&self) -> Option<u32> {
        self.start_sector.checked_add(self.num_sectors)
    }
}

/// Parsed sector-0 `TOOB` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToobTable {
    pub entries: Vec<ToobEntry>,
}

/// Dynamic, per-vehicle `/dev/ffx00` FlashFX geometry derived strictly from the vehicle's own
/// parsed factory Sector 0 `TOOB` and live `/dev/ffx00` block-device capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ffx00Layout {
    pub total_sectors: u32,
    pub stock_first_sector: u32,
    /// Exclusive end sector of factory Stock `TOOB` payload entries (`max(start + num)`).
    pub stock_entries_end_excl: u32,
    /// Exclusive end sector of the read-only protected Stock region hashed before & after writes
    /// (`stock_first_sector..stock_protected_end_excl`).
    pub stock_protected_end_excl: u32,
    /// 1-sector NUL-terminated `type=2` cmdline start sector (`512`-sector aligned past Stock).
    pub cmdline_sector: u32,
    /// 16-sector (`8 KiB`) aligned `type=0` Stage 1 / kernel start sector (`cmdline_sector + 16`).
    pub payload_start_sector: u32,
    /// Maximum exclusive end sector leaving `>= 64` tail sectors for IBC `0x00912af8` safety.
    pub max_end_sector_excl: u32,
}

impl Ffx00Layout {
    /// Exact reference layout for Mazda `74.00.324A` (`44,744` sectors, Stock `1..=7,788`,
    /// cmdline `8,192`, payload `8,208..44,680`).
    pub const fn reference_74() -> Self {
        Self {
            total_sectors: FFX00_TOTAL_SECTORS,
            stock_first_sector: STOCK_PROTECTED_FIRST_SECTOR,
            stock_entries_end_excl: STOCK_EMBED_SECTOR_COUNT,
            stock_protected_end_excl: STOCK_PROTECTED_LAST_SECTOR_INCL + 1,
            cmdline_sector: LINUX7_CMDLINE_SECTOR,
            payload_start_sector: LINUX7_KERNEL_START_SECTOR,
            max_end_sector_excl: LINUX7_MAX_END_SECTOR_EXCL,
        }
    }

    /// Derive a dynamic, IBC-safe [`Ffx00Layout`] strictly from a factory Sector 0 `TOOB` and
    /// live `/dev/ffx00` `total_sectors`.
    pub fn from_factory_toob(
        factory_sector0: &[u8],
        total_sectors: u32,
    ) -> Result<(ToobTable, Self), OptionA2Error> {
        if !(FFX00_MIN_TOTAL_SECTORS..=FFX00_MAX_TOTAL_SECTORS).contains(&total_sectors) {
            return Err(OptionA2Error::InvalidInput(format!(
                "/dev/ffx00 total_sectors {total_sectors} outside plausible range [{FFX00_MIN_TOTAL_SECTORS}, {FFX00_MAX_TOTAL_SECTORS}]"
            )));
        }
        let table = parse_toob_sector_for_total(factory_sector0, total_sectors)?;
        if is_valid_option_a2_toob_for_total(factory_sector0, total_sectors) {
            return Err(OptionA2Error::InvalidInput(
                "factory sector 0 appears to be an Option A2 / Stage 1 TOOB rather than factory Stock"
                    .to_string(),
            ));
        }

        let max_end_sector_excl = total_sectors
            .checked_sub(IBC_TAIL_HEADROOM_SECTORS)
            .ok_or_else(|| {
                OptionA2Error::IbcReadBugRisk("device too small for IBC tail headroom".to_string())
            })?;

        let mut has_kernel = false;
        let mut stock_entries_end_excl = 0u32;
        for (idx, e) in table.entries.iter().enumerate() {
            let end = e.end_sector_excl().ok_or_else(|| {
                OptionA2Error::InvalidInput(format!("factory sector0 entry[{idx}] sector overflow"))
            })?;
            if e.start_sector < STOCK_PROTECTED_FIRST_SECTOR || end > max_end_sector_excl {
                return Err(OptionA2Error::InvalidInput(format!(
                    "factory sector0 entry[{idx}] range [{}..{end}) escapes safe Stock range 1..{max_end_sector_excl}",
                    e.start_sector
                )));
            }
            if e.kind == TOOB_TYPE_KERNEL {
                if e.start_sector >= FFX00_SLOT_ALIGN_SECTORS {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "factory sector0 type=0 kernel starts at {} >= {FFX00_SLOT_ALIGN_SECTORS} (not a factory Stock TOOB)",
                        e.start_sector
                    )));
                }
                has_kernel = true;
            }
            stock_entries_end_excl = stock_entries_end_excl.max(end);
        }
        if !has_kernel {
            return Err(OptionA2Error::InvalidInput(
                "factory sector0 missing type=0 kernel entry".to_string(),
            ));
        }

        let stock_protected_end_excl = stock_entries_end_excl
            .checked_add(STOCK_TAIL_GUARD_SECTORS)
            .ok_or_else(|| {
                OptionA2Error::InvalidInput("stock protected end overflow".to_string())
            })?;
        let cmdline_sector = align_up_u32(stock_protected_end_excl, FFX00_SLOT_ALIGN_SECTORS)
            .ok_or_else(|| {
                OptionA2Error::InvalidInput("cmdline sector alignment overflow".to_string())
            })?;
        let payload_start_sector = cmdline_sector
            .checked_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
            .ok_or_else(|| {
                OptionA2Error::InvalidInput("payload start sector overflow".to_string())
            })?;

        if stock_protected_end_excl >= max_end_sector_excl
            || payload_start_sector.saturating_add(16) > max_end_sector_excl
        {
            return Err(OptionA2Error::IbcReadBugRisk(format!(
                "factory Stock ceiling {stock_entries_end_excl} leaves insufficient tail room before IBC cap {max_end_sector_excl} (payload_start={payload_start_sector})"
            )));
        }
        simulate_ibc_ffx_read_ok(cmdline_sector, 1, total_sectors)?;

        Ok((
            table,
            Self {
                total_sectors,
                stock_first_sector: STOCK_PROTECTED_FIRST_SECTOR,
                stock_entries_end_excl,
                stock_protected_end_excl,
                cmdline_sector,
                payload_start_sector,
                max_end_sector_excl,
            },
        ))
    }

    pub const fn total_bytes(&self) -> u64 {
        (self.total_sectors as u64) * (SECTOR_SIZE as u64)
    }

    pub const fn stock_protected_last_sector_incl(&self) -> u32 {
        self.stock_protected_end_excl - 1
    }

    pub const fn stock_protected_sector_count(&self) -> u32 {
        self.stock_protected_end_excl - self.stock_first_sector
    }

    pub const fn stock_embed_bytes(&self) -> usize {
        (self.stock_entries_end_excl as usize) * SECTOR_SIZE
    }

    pub const fn max_payload_sectors(&self) -> u32 {
        self.max_end_sector_excl - self.payload_start_sector
    }

    pub const fn max_payload_bytes(&self) -> usize {
        (self.max_payload_sectors() as usize) * SECTOR_SIZE
    }
}

/// Instruction-exact simulation of IBC 1.68.21's FlashFX sector reader (`0x009129fc..0x00912bec`
/// and Thumb bounds check `0x009192e8`), including the `0x00912af8` (`mov r5, #1`) bulk-loop
/// off-by-one bug (`page_count = floor(rem / spp) + 1`) across `spp in {1, 2, 4, 8, 16}`!
///
/// Returns `Ok(())` iff EVERY page geometry copies 100% of `[start_sector .. start_sector + num_sectors)`
/// without hitting `start_page + page_count > total_pages`!
pub fn simulate_ibc_ffx_read_ok(
    start_sector: u32,
    num_sectors: u32,
    total_sectors: u32,
) -> Result<(), OptionA2Error> {
    if start_sector == 0 || num_sectors == 0 {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "invalid sector range start={start_sector} count={num_sectors}"
        )));
    }
    let end_excl = start_sector
        .checked_add(num_sectors)
        .ok_or_else(|| OptionA2Error::IbcReadBugRisk("sector range overflow".to_string()))?;
    if end_excl > total_sectors {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "sector range [{start_sector}..{end_excl}) exceeds device sectors ({total_sectors})"
        )));
    }

    for spp in IBC_SIM_SPP_VALUES {
        let total_pages = total_sectors / spp;
        let mut cur = start_sector;
        let mut rem = num_sectors;

        // 1. Head partial page if start_sector is not page-aligned
        let head_off = cur % spp;
        if head_off != 0 {
            let head_page = cur / spp;
            if head_page >= total_pages {
                return Err(OptionA2Error::IbcReadBugRisk(format!(
                    "head partial OOB for spp={spp}: page {head_page} >= total_pages {total_pages}"
                )));
            }
            let take = (spp - head_off).min(rem);
            cur += take;
            rem -= take;
        }

        // 2. Bulk multi-page loop (0x00912af8: initializes r5=1 -> page_count = (rem / spp) + 1!)
        if rem >= spp {
            let start_page = cur / spp;
            let full_pages = rem / spp;
            let buggy_page_count = full_pages + 1; // exact 0x00912af8 `mov r5, #1` behavior!
            if start_page.saturating_add(buggy_page_count) > total_pages {
                return Err(OptionA2Error::IbcReadBugRisk(format!(
                    "IBC 0x00912af8 bulk-read OOB for spp={spp}: start_page({start_page}) + (full_pages({full_pages}) + 1) > total_pages({total_pages}) [sectors {start_sector}..{end_excl}]"
                )));
            }
            cur += full_pages * spp;
            rem -= full_pages * spp;
        }

        // 3. Tail partial page if remaining sectors > 0
        if rem > 0 {
            let tail_page = cur / spp;
            if tail_page >= total_pages {
                return Err(OptionA2Error::IbcReadBugRisk(format!(
                    "tail partial OOB for spp={spp}: page {tail_page} >= total_pages {total_pages}"
                )));
            }
        }
    }

    Ok(())
}

/// Parse and structurally validate a 512-byte sector-0 `"TOOB"` block against a dynamic
/// `/dev/ffx00` `total_sectors` capacity.
pub fn parse_toob_sector_for_total(
    sector0: &[u8],
    total_sectors: u32,
) -> Result<ToobTable, OptionA2Error> {
    if sector0.len() != SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "sector 0 must be exactly {SECTOR_SIZE} bytes, got {}",
            sector0.len()
        )));
    }
    let magic = u32::from_le_bytes(sector0[0..4].try_into().unwrap());
    if magic != TOOB_MAGIC {
        return Err(OptionA2Error::InvalidInput(format!(
            "sector 0 missing TOOB magic (got 0x{magic:08x}, expected 0x{TOOB_MAGIC:08x})"
        )));
    }
    let count = u32::from_le_bytes(sector0[4..8].try_into().unwrap()) as usize;
    if count == 0 || count > TOOB_MAX_ENTRIES {
        return Err(OptionA2Error::InvalidInput(format!(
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
            return Err(OptionA2Error::InvalidInput(format!(
                "TOOB entry[{i}] has invalid entry_size {} (expected {TOOB_ENTRY_SIZE})",
                entry.entry_size
            )));
        }
        let end = entry.end_sector_excl().ok_or_else(|| {
            OptionA2Error::InvalidInput(format!("TOOB entry[{i}] sector overflow"))
        })?;
        if entry.start_sector == 0 || entry.num_sectors == 0 || end > total_sectors {
            return Err(OptionA2Error::InvalidInput(format!(
                "TOOB entry[{i}] range [{}..{end}) outside 1..{total_sectors}",
                entry.start_sector
            )));
        }
        let capacity = (entry.num_sectors as u64) * (SECTOR_SIZE as u64);
        if entry.payload_bytes == 0 || (entry.payload_bytes as u64) > capacity {
            return Err(OptionA2Error::InvalidInput(format!(
                "TOOB entry[{i}] payload_bytes {} outside [1, {capacity}]",
                entry.payload_bytes
            )));
        }
        entries.push(entry);
    }
    Ok(ToobTable { entries })
}

/// Parse and structurally validate a 512-byte sector-0 `"TOOB"` block (bounded by
/// [`FFX00_MAX_TOTAL_SECTORS`]; prefer [`parse_toob_sector_for_total`] whenever live device
/// capacity is known).
pub fn parse_toob_sector(sector0: &[u8]) -> Result<ToobTable, OptionA2Error> {
    parse_toob_sector_for_total(sector0, FFX00_MAX_TOTAL_SECTORS)
}

/// Validate that a 512-byte factory sector-0 backup is a legitimate Stock 3.0.35 `TOOB` against a
/// dynamic `/dev/ffx00` `total_sectors` capacity.
pub fn validate_factory_sector0_for_total(
    factory_sector0: &[u8],
    total_sectors: u32,
) -> Result<(ToobTable, Ffx00Layout), OptionA2Error> {
    Ffx00Layout::from_factory_toob(factory_sector0, total_sectors)
}

/// Validate that a 512-byte factory sector-0 backup is a legitimate Stock 3.0.35 `TOOB` (structural
/// check without live `/dev/ffx00` size; rejects Option A2 / Stage 1 tables, shifted `type=0`
/// kernels starting at `>= 512`, and missing `type=0` kernel). Prefer
/// [`validate_factory_sector0_for_total`] whenever live capacity is known.
pub fn validate_factory_sector0(factory_sector0: &[u8]) -> Result<ToobTable, OptionA2Error> {
    let (table, _layout) =
        Ffx00Layout::from_factory_toob(factory_sector0, FFX00_MAX_TOTAL_SECTORS)?;
    Ok(table)
}

/// Build the 512-byte NUL-terminated Stage 1 `type=2` cmdline sector (`sector 8,192`).
pub fn build_cmdline_sector(cmdline: &str) -> Result<([u8; SECTOR_SIZE], u32), OptionA2Error> {
    if cmdline.is_empty() || cmdline.len() >= SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "type=2 cmdline must be 1..={} bytes (got {}) to prevent IBC strlen(NULL) bug",
            SECTOR_SIZE - 1,
            cmdline.len()
        )));
    }
    if cmdline.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(OptionA2Error::InvalidInput(
            "type=2 cmdline must contain only printable ASCII without interior NUL".to_string(),
        ));
    }
    let mut sec = [0u8; SECTOR_SIZE];
    sec[..cmdline.len()].copy_from_slice(cmdline.as_bytes());
    // Trailing bytes including NUL terminator are already 0.
    let payload_bytes = (cmdline.len() + 1) as u32;
    Ok((sec, payload_bytes))
}

/// Build and IBC-simulate the fail-closed 2-entry Option A2 / Stage 1 sector-0 `TOOB` against a
/// dynamic [`Ffx00Layout`].
pub fn build_option_a2_toob_sector_for_layout(
    layout: &Ffx00Layout,
    zimage_bytes: u32,
    zimage_sectors: u32,
    cmdline_payload_bytes: u32,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    if zimage_bytes == 0 || zimage_sectors == 0 || zimage_sectors > layout.max_payload_sectors() {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Option A2 kernel geometry bytes={zimage_bytes} sectors={zimage_sectors} (max {})",
            layout.max_payload_sectors()
        )));
    }
    if cmdline_payload_bytes == 0 || cmdline_payload_bytes as usize > SECTOR_SIZE {
        return Err(OptionA2Error::InvalidInput(format!(
            "invalid Option A2 cmdline payload_bytes={cmdline_payload_bytes}"
        )));
    }
    simulate_ibc_ffx_read_ok(
        layout.payload_start_sector,
        zimage_sectors,
        layout.total_sectors,
    )?;
    simulate_ibc_ffx_read_ok(layout.cmdline_sector, 1, layout.total_sectors)?;

    let mut sec0 = [0u8; SECTOR_SIZE];
    sec0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    sec0[4..8].copy_from_slice(&2u32.to_le_bytes()); // count = 2

    let write_entry = |buf: &mut [u8; SECTOR_SIZE], idx: usize, e: ToobEntry| {
        let off = TOOB_ENTRIES_OFFSET + idx * (TOOB_ENTRY_SIZE as usize);
        buf[off..off + 4].copy_from_slice(&e.kind.to_le_bytes());
        buf[off + 4..off + 8].copy_from_slice(&e.entry_size.to_le_bytes());
        buf[off + 8..off + 12].copy_from_slice(&e.payload_bytes.to_le_bytes());
        buf[off + 12..off + 16].copy_from_slice(&e.start_sector.to_le_bytes());
        buf[off + 16..off + 20].copy_from_slice(&e.num_sectors.to_le_bytes());
    };

    write_entry(
        &mut sec0,
        0,
        ToobEntry {
            kind: TOOB_TYPE_KERNEL,
            entry_size: TOOB_ENTRY_SIZE,
            payload_bytes: zimage_bytes,
            start_sector: layout.payload_start_sector,
            num_sectors: zimage_sectors,
        },
    );
    write_entry(
        &mut sec0,
        1,
        ToobEntry {
            kind: TOOB_TYPE_CMDLINE,
            entry_size: TOOB_ENTRY_SIZE,
            payload_bytes: cmdline_payload_bytes,
            start_sector: layout.cmdline_sector,
            num_sectors: 1,
        },
    );

    let parsed = parse_toob_sector_for_total(&sec0, layout.total_sectors)?;
    if parsed.entries.len() != 2 {
        return Err(OptionA2Error::IntegrityMismatch(
            "constructed Option A2 TOOB failed round-trip entry count check".to_string(),
        ));
    }
    Ok(sec0)
}

/// Build the 2-entry Option A2 sector-0 `TOOB` against the reference `74.00.324A` layout.
pub fn build_option_a2_toob_sector(
    zimage_bytes: u32,
    zimage_sectors: u32,
    cmdline_payload_bytes: u32,
) -> Result<[u8; SECTOR_SIZE], OptionA2Error> {
    build_option_a2_toob_sector_for_layout(
        &Ffx00Layout::reference_74(),
        zimage_bytes,
        zimage_sectors,
        cmdline_payload_bytes,
    )
}

/// Round `val` up to the next multiple of `align` (must be power of two).
pub const fn align_up_u32(val: u32, align: u32) -> Option<u32> {
    let rem = val % align;
    if rem == 0 {
        Some(val)
    } else {
        val.checked_add(align - rem)
    }
}

/// Return `true` iff `sector0` matches an existing valid Option A2 / Stage 1 / Split-TOOB table
/// inside the dynamic `[512 .. total_sectors - 64)` slot window.
pub fn is_valid_option_a2_toob_for_total(sector0: &[u8], total_sectors: u32) -> bool {
    let Ok(table) = parse_toob_sector_for_total(sector0, total_sectors) else {
        return false;
    };
    let max_end_excl = total_sectors.saturating_sub(IBC_TAIL_HEADROOM_SECTORS);
    let k = table.entries.iter().find(|e| e.kind == TOOB_TYPE_KERNEL);
    let c = table.entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE);
    let i = table.entries.iter().find(|e| e.kind == TOOB_TYPE_INITRD);
    match (table.entries.len(), k, c, i) {
        (2, Some(k), Some(c), None) => {
            let Some(k_end) = k.end_sector_excl() else {
                return false;
            };
            c.num_sectors == 1
                && c.start_sector >= FFX00_SLOT_ALIGN_SECTORS
                && c.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
                && k.start_sector
                    == c.start_sector
                        .saturating_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
                && k_end <= max_end_excl
        }
        (3, Some(k), Some(c), Some(i)) => {
            let Some(k_end) = k.end_sector_excl() else {
                return false;
            };
            let Some(i_end) = i.end_sector_excl() else {
                return false;
            };
            c.num_sectors == 1
                && c.start_sector >= FFX00_SLOT_ALIGN_SECTORS
                && c.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
                && k.start_sector
                    == c.start_sector
                        .saturating_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
                && (k.payload_bytes as usize) <= SPLIT_KERNEL_MAX_BYTES
                && i.start_sector >= k_end
                && i.start_sector.is_multiple_of(SPLIT_INITRD_ALIGN_SECTORS)
                && i_end <= max_end_excl
        }
        _ => false,
    }
}

/// Convenience wrapper checking [`is_valid_option_a2_toob_for_total`] against [`FFX00_MAX_TOTAL_SECTORS`].
pub fn is_valid_option_a2_toob(sector0: &[u8]) -> bool {
    is_valid_option_a2_toob_for_total(sector0, FFX00_MAX_TOTAL_SECTORS)
}
