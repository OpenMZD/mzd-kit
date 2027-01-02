// SPDX-License-Identifier: GPL-3.0-or-later
//! High-level `/dev/ffx00` inspection, 1-command factory revert, and per-vehicle Stock 3.0.35
//! component extraction.

use crate::ffx_io::{
    check_range_is_all_byte, flush_and_drop_cache, hash_range, hash_stock_protected_range,
    open_target, read_exact_at_offset, write_all_at_offset,
};
use crate::mzf1;
use crate::sha256::{Digest, Sha256};
use crate::sys_io::read_bounded_regular;
use crate::toob::{
    Ffx00Layout, ToobEntry, ToobTable, parse_toob_sector_for_total, simulate_ibc_ffx_read_ok,
    validate_factory_sector0_for_total,
};
use crate::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FFX_ERASED_FILL_BYTE, FFX00_SLOT_ALIGN_SECTORS,
    OptionA2Error, SECTOR_SIZE, STOCK_PROTECTED_FIRST_SECTOR, TOOB_TYPE_CMDLINE, TOOB_TYPE_INITRD,
    TOOB_TYPE_KERNEL, WriteSafetyAuth,
};
use std::path::Path;

/// Summary returned by [`inspect_target`].
#[derive(Debug, Clone)]
pub struct InspectReport {
    pub size_bytes: u64,
    pub total_sectors: u32,
    /// Dynamic exclusive end of protected Stock sectors (`1..stock_protected_end_excl`).
    pub stock_protected_end_excl: u32,
    pub is_block_device: bool,
    pub sector0_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub toob: Option<ToobTable>,
    pub toob_error: Option<String>,
    pub tail_is_erased_fe: bool,
    pub ibc_sim_all_ok: bool,
}

/// Options for [`revert_to_factory`].
#[derive(Debug, Clone)]
pub struct RevertOptions {
    pub expected_stock_sha256: Option<Digest>,
    /// After sector 0 is restored and verified, refill sectors `8,192..44,680` with `0xfe`.
    pub restore_erased_fill: bool,
    /// Optional `/dev/mmcblk0boot1` (or offline mock image) path to scrub back to factory fill
    /// AFTER `/dev/ffx00` is 100% restored and verified.
    pub boot1_path: Option<std::path::PathBuf>,
    /// Scrub `boot1_path` back to its factory fill byte (`MZF1.boot1_factory_fill`, else `0x00`)
    /// after `/dev/ffx00` revert succeeds, achieving 0-byte-diff across every flash chip.
    pub scrub_boot1: bool,
    pub dry_run: bool,
    pub auth: WriteSafetyAuth,
}

impl Default for RevertOptions {
    fn default() -> Self {
        Self {
            expected_stock_sha256: None,
            restore_erased_fill: false,
            boot1_path: None,
            scrub_boot1: false,
            dry_run: true,
            auth: WriteSafetyAuth::default(),
        }
    }
}

/// Summary returned by [`revert_to_factory`].
#[derive(Debug, Clone)]
pub struct RevertReport {
    pub dry_run: bool,
    pub restored_erased_fill: bool,
    pub factory_sector0_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub full_image_sha256: Digest,
    pub boot1_scrub: Option<mzf1::Boot1ScrubReport>,
}

/// Extracted per-vehicle Stock `3.0.35` components read strictly from `/dev/ffx00` sectors
/// `1..=7,788` using the validated factory Sector 0 `TOOB` (zero proprietary blobs in git!).
#[derive(Debug, Clone)]
pub struct ExtractedStockComponents {
    pub stock_zimage: Vec<u8>,
    pub stock_initrd: Vec<u8>,
    pub stock_cmdline: String,
    pub stock_protected_sha256: Digest,
}

/// Strictly read-only invariant check inspecting live `/dev/ffx00` Sector 0 directly:
/// - `Ok(Some(sec0))` iff live Sector 0 is a valid factory Stock `3.0.35` `TOOB` for the live
///   device's total sector capacity,
/// - `Ok(None)` when `/dev/ffx00` was opened & read cleanly and Sector 0 is not `FactoryStock`
///   (e.g. installed Stage 1 2-entry `TOOB`),
/// - `Err(_)` loudly on open / probe / read I/O errors (never silently swallowing device failures).
pub fn probe_live_factory_stock_sector0(
    target_path: &Path,
) -> Result<Option<[u8; SECTOR_SIZE]>, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    if validate_factory_sector0_for_total(&sec0, opened.total_sectors).is_ok() {
        Ok(Some(sec0))
    } else {
        Ok(None)
    }
}

/// 100% read-only inspection of a `/dev/ffx00` device or mock image (dynamic geometry & Stock ceiling).
pub fn inspect_target(target_path: &Path) -> Result<InspectReport, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let sector0_sha256 = Sha256::hash_bytes(&sec0);

    let (toob, toob_error, ibc_sim_all_ok) =
        match parse_toob_sector_for_total(&sec0, opened.total_sectors) {
            Ok(tbl) => {
                let mut all_ok = true;
                for e in &tbl.entries {
                    if simulate_ibc_ffx_read_ok(e.start_sector, e.num_sectors, opened.total_sectors)
                        .is_err()
                    {
                        all_ok = false;
                    }
                }
                (Some(tbl), None, all_ok)
            }
            Err(e) => (None, Some(e.to_string()), false),
        };

    let stock_protected_end_excl =
        if let Ok((_, lay)) = Ffx00Layout::from_factory_toob(&sec0, opened.total_sectors) {
            lay.stock_protected_end_excl
        } else if let Some(ref tbl) = toob
            && let Some(min_start) = tbl.entries.iter().map(|e| e.start_sector).min()
        {
            min_start.clamp(STOCK_PROTECTED_FIRST_SECTOR + 1, opened.total_sectors)
        } else {
            FFX00_SLOT_ALIGN_SECTORS.min(opened.total_sectors)
        };

    let stock_protected_sha256 =
        hash_stock_protected_range(&opened.file, stock_protected_end_excl)?;

    let tail_start = (stock_protected_end_excl as u64) * (SECTOR_SIZE as u64);
    let tail_len = opened.size_bytes.saturating_sub(tail_start);
    let tail_is_erased_fe =
        check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;

    Ok(InspectReport {
        size_bytes: opened.size_bytes,
        total_sectors: opened.total_sectors,
        stock_protected_end_excl,
        is_block_device: opened.is_block_device,
        sector0_sha256,
        stock_protected_sha256,
        toob,
        toob_error,
        tail_is_erased_fe,
        ibc_sim_all_ok,
    })
}

/// 1-command atomic factory revert:
/// 1. Validates `factory_sector0_path` (512 B valid Stock `TOOB` strictly inside `1..=7,788`).
/// 2. Verifies Stock sectors `1..=7,788` are intact before flipping sector 0.
/// 3. Atomically writes the 512 B factory sector 0 + `fsync` + `BLKFLSBUF` + SHA-256 readback.
/// 4. Optionally (`restore_erased_fill = true`): refills sectors `8,192..44,680` back to `0xfe`
///    AFTER sector 0 is verified restored, proving byte-identical revert to factory SHA-256!
pub fn revert_to_factory(
    target_path: &Path,
    factory_sector0_path: &Path,
    opts: &RevertOptions,
) -> Result<RevertReport, OptionA2Error> {
    let factory_sec0 = read_bounded_regular(factory_sector0_path, SECTOR_SIZE as u64)?;
    let factory_sec0_arr: [u8; SECTOR_SIZE] = factory_sec0.as_slice().try_into().map_err(|_| {
        OptionA2Error::InvalidInput("factory_sector0 must be exactly 512 bytes".to_string())
    })?;
    revert_to_factory_from_bytes(target_path, &factory_sec0_arr, opts)
}

/// 1-command atomic factory revert directly from a validated in-memory 512-byte factory Sector 0
/// (e.g., resolved from mirrored `MZF1` in `mmcblk0boot1` or read-only `/lib/stock/ffx00-stock.bin`).
pub fn revert_to_factory_from_bytes(
    target_path: &Path,
    factory_sec0: &[u8; SECTOR_SIZE],
    opts: &RevertOptions,
) -> Result<RevertReport, OptionA2Error> {
    let factory_sector0_sha256 = Sha256::hash_bytes(factory_sec0);

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;
    let (_tbl, layout) = validate_factory_sector0_for_total(factory_sec0, opened.total_sectors)?;
    let stock_before = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch: got {stock_before}, expected {expected}",
            layout.stock_protected_last_sector_incl()
        )));
    }

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;

    if opts.dry_run {
        let full_image_sha256 = hash_range(&opened.file, 0, opened.size_bytes)?;
        let boot1_scrub = if opts.scrub_boot1
            && let Some(ref b1) = opts.boot1_path
        {
            Some(mzf1::scrub_boot1_to_factory_fill(
                b1,
                None,
                opts.auth.allow_regular_file,
                true,
            )?)
        } else {
            None
        };
        return Ok(RevertReport {
            dry_run: true,
            restored_erased_fill: false,
            factory_sector0_sha256,
            stock_protected_sha256: stock_before,
            full_image_sha256,
            boot1_scrub,
        });
    }

    // 1. Atomic 512 B sector-0 restore to Stock FIRST (so Stock is immediately bootable!).
    //    When live Sector 0 already equals `factory_sec0` (e.g. post-.up live FactoryStock or
    //    tail scrub after Step 2 already restored Sector 0), leave Sector 0 literally untouched!
    if cur_sec0 != *factory_sec0 {
        write_all_at_offset(&opened.file, factory_sec0, 0)?;
        flush_and_drop_cache(&opened)?;

        let mut readback = [0u8; SECTOR_SIZE];
        read_exact_at_offset(&opened.file, &mut readback, 0)?;
        let readback_sha = Sha256::hash_bytes(&readback);
        if readback_sha != factory_sector0_sha256 {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "sector-0 readback mismatch after factory revert (got {readback_sha}, expected {factory_sector0_sha256})"
            )));
        }
    }

    // 2. Optional byte-for-byte FlashFX 0xfe refill strictly past live `stock_protected_end_excl`!
    if opts.restore_erased_fill {
        let fill_start = (layout.stock_protected_end_excl as u64) * (SECTOR_SIZE as u64);
        let fill_end = (layout.max_end_sector_excl as u64) * (SECTOR_SIZE as u64);
        // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
        let fill_buf = vec![FFX_ERASED_FILL_BYTE; 65_536];
        let mut off = fill_start;
        while off < fill_end {
            let chunk = ((fill_end - off) as usize).min(fill_buf.len());
            write_all_at_offset(&opened.file, &fill_buf[..chunk], off)?;
            off += chunk as u64;
        }
        flush_and_drop_cache(&opened)?;
    }

    let stock_after = hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if stock_after != stock_before {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} changed during revert (before={stock_before}, after={stock_after})",
            layout.stock_protected_last_sector_incl()
        )));
    }
    let full_image_sha256 = hash_range(&opened.file, 0, opened.size_bytes)?;

    // 3. ONLY AFTER `/dev/ffx00` is 100% restored & verified, scrub `mmcblk0boot1` back to
    //    its recorded factory fill byte (`MZF1.boot1_factory_fill`, else `0x00`).
    let boot1_scrub = if opts.scrub_boot1
        && let Some(ref b1) = opts.boot1_path
    {
        Some(mzf1::scrub_boot1_to_factory_fill(
            b1,
            None,
            opts.auth.allow_regular_file,
            false,
        )?)
    } else {
        None
    };

    Ok(RevertReport {
        dry_run: false,
        restored_erased_fill: opts.restore_erased_fill,
        factory_sector0_sha256,
        stock_protected_sha256: stock_after,
        full_image_sha256,
        boot1_scrub,
    })
}

/// Read the vehicle's own Stock `3.0.35` `type=0` (`stock-zimage`), `type=1` (`stock-initrd`),
/// and `type=2` (`stock-cmdline`) strictly from live `/dev/ffx00` sectors `1..=7,788` so Stage 2
/// can populate kernel-RO `mmcblk0p3:/mzd-boot/factory/` without redistributing any OEM image.
pub fn extract_stock_components_from_ffx00(
    target_path: &Path,
    factory_sec0: &[u8; SECTOR_SIZE],
) -> Result<ExtractedStockComponents, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let (table, layout) = validate_factory_sector0_for_total(factory_sec0, opened.total_sectors)?;
    let stock_protected_sha256 =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;

    let k_entry = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_KERNEL)
        .ok_or_else(|| {
            OptionA2Error::InvalidInput("factory TOOB missing type=0 Stock kernel".to_string())
        })?;
    let i_entry = table
        .entries
        .iter()
        .find(|e| e.kind == TOOB_TYPE_INITRD)
        .ok_or_else(|| {
            OptionA2Error::InvalidInput("factory TOOB missing type=1 Stock initrd".to_string())
        })?;
    let c_entry = table.entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE);

    let read_entry = |entry: &ToobEntry, label: &str| -> Result<Vec<u8>, OptionA2Error> {
        let end_excl = entry
            .end_sector_excl()
            .ok_or_else(|| OptionA2Error::InvalidInput(format!("{label} sector overflow")))?;
        if entry.start_sector < layout.stock_first_sector
            || end_excl > layout.stock_protected_end_excl
        {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "{label} sectors {}..{end_excl} lie outside protected Stock range 1..={}",
                entry.start_sector,
                layout.stock_protected_last_sector_incl()
            )));
        }
        let max_len = (entry.num_sectors as usize) * SECTOR_SIZE;
        let payload_len = entry.payload_bytes as usize;
        if payload_len == 0 || payload_len > max_len {
            return Err(OptionA2Error::InvalidInput(format!(
                "{label} payload_bytes={payload_len} outside 1..={max_len}"
            )));
        }
        let mut buf = vec![0u8; payload_len];
        read_exact_at_offset(
            &opened.file,
            &mut buf,
            (entry.start_sector as u64) * (SECTOR_SIZE as u64),
        )?;
        Ok(buf)
    };

    let stock_zimage = read_entry(k_entry, "Stock zImage")?;
    if stock_zimage.len() < ARM_ZIMAGE_MAGIC_OFFSET + 4
        || stock_zimage[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE
    {
        return Err(OptionA2Error::IntegrityMismatch(
            "extracted Stock zImage missing ARM32 zImage magic 0x016f2818".to_string(),
        ));
    }
    let stock_initrd = read_entry(i_entry, "Stock initrd")?;
    let stock_cmdline = if let Some(ce) = c_entry {
        let raw = read_entry(ce, "Stock cmdline")?;
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let s = std::str::from_utf8(&raw[..end]).map_err(|e| {
            OptionA2Error::IntegrityMismatch(format!("extracted Stock cmdline non-UTF-8: {e}"))
        })?;
        s.trim_end_matches(['\r', '\n', ' ']).to_string()
    } else {
        "console=ttymxc1,115200".to_string()
    };

    Ok(ExtractedStockComponents {
        stock_zimage,
        stock_initrd,
        stock_cmdline,
        stock_protected_sha256,
    })
}
