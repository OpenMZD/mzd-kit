// SPDX-License-Identifier: GPL-3.0-or-later
//! Stage 1 `MZD1` SPL installation (6-layer zero-brick protocol) and live read-only inspection.

use crate::ffx_io::{
    OpenedTarget, check_range_is_all_byte, flush_and_drop_cache, hash_range,
    hash_stock_protected_range, open_target, read_exact_at_offset, write_all_at_offset,
    write_sector_aligned_chunks,
};
use crate::mzf1;
use crate::sha256::{Digest, Sha256};
use crate::sys_io::read_bounded_regular;
use crate::toob::{
    Ffx00Layout, build_cmdline_sector, build_option_a2_toob_sector_for_layout,
    is_valid_option_a2_toob_for_total, parse_toob_sector_for_total,
    validate_factory_sector0_for_total,
};
use crate::{
    FFX_ERASED_FILL_BYTE, FFX00_PAYLOAD_OFFSET_FROM_CMDLINE, FFX00_SLOT_ALIGN_SECTORS,
    IBC_TAIL_HEADROOM_SECTORS, OptionA2Error, SECTOR_SIZE, TOOB_TYPE_CMDLINE, TOOB_TYPE_KERNEL,
    WriteSafetyAuth,
};
use std::path::Path;

/// Default 1-sector NUL-terminated `type=2` cmdline written alongside Stage 1 in `/dev/ffx00`
/// (defeats IBC `0x00915890 -> 0x00918928` `strlen(NULL)` bug; Stage 1 reads Stock's factory
/// cmdline from `p3:/mzd-boot/factory/stock-cmdline` or falls back to this ATAG_CMDLINE).
pub const DEFAULT_STAGE1_CMDLINE: &str = "console=ttymxc1,115200";

/// Options for [`install_stage1_toob`] (`#38` Two-Stage bare-metal Stage 1 SPL in `/dev/ffx00`).
#[derive(Debug, Clone)]
pub struct Stage1InstallOptions {
    /// 1-sector NUL-terminated `type=2` cmdline at sector `8,192` (non-empty ASCII).
    pub cmdline: String,
    pub expected_stock_sha256: Option<Digest>,
    pub expected_stage1_sha256: Option<Digest>,
    /// Optional `/dev/mmcblk0boot1` (or offline mock) path to write/verify the immutable `MZF1`
    /// mirrored factory Sector-0 anchor (`0x00400` / `0x00C00`).
    pub boot1_path: Option<std::path::PathBuf>,
    /// Require clean-canvas `0xFE` tail on fresh Stock installs (default `true`).
    pub require_clean_canvas: bool,
    /// Permit upgrading from an existing valid Option A2 / Split-TOOB / Stage 1 `/dev/ffx00`
    /// via Layer 6 Stage-0 Stock-First sector-0 safety revert.
    pub allow_upgrade_from_option_a2: bool,
    pub dry_run: bool,
    pub auth: WriteSafetyAuth,
}

impl Default for Stage1InstallOptions {
    fn default() -> Self {
        Self {
            cmdline: DEFAULT_STAGE1_CMDLINE.to_string(),
            expected_stock_sha256: None,
            expected_stage1_sha256: None,
            boot1_path: None,
            require_clean_canvas: true,
            allow_upgrade_from_option_a2: true,
            dry_run: true,
            auth: WriteSafetyAuth::default(),
        }
    }
}

/// Summary returned by [`install_stage1_toob`].
#[derive(Debug, Clone)]
pub struct Stage1InstallReport {
    pub dry_run: bool,
    pub sector0_flipped: bool,
    pub stage0_reverted_stock: bool,
    pub stage1_header: mzd_boot_layout::mzd1::Mzd1Header,
    pub stage1_bytes: usize,
    pub stage1_sectors: u32,
    pub tail_margin_sectors: u32,
    pub stage1_sha256: Digest,
    pub cmdline_sector_sha256: Digest,
    pub stock_protected_sha256: Digest,
    pub old_sector0_sha256: Digest,
    pub new_sector0_sha256: Digest,
    pub mzf1_outcome: Option<mzf1::Mzf1AnchorOutcome>,
}

/// Verified live Stage 1 `MZD1` SPL currently installed in `/dev/ffx00`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledStage1Info {
    pub header: mzd_boot_layout::mzd1::Mzd1Header,
    pub sha256: Digest,
}

struct Stage1InstallPlan {
    opened: OpenedTarget,
    layout: Ffx00Layout,
    stage1_bytes: Vec<u8>,
    stage1_header: mzd_boot_layout::mzd1::Mzd1Header,
    stage1_sectors: u32,
    tail_margin_sectors: u32,
    stage1_sha256: Digest,
    cmdline_sec: [u8; SECTOR_SIZE],
    cmdline_sector_sha256: Digest,
    new_sec0: [u8; SECTOR_SIZE],
    new_sector0_sha256: Digest,
    old_sector0_sha256: Digest,
    is_fresh_stock: bool,
    stock_before_sha256: Digest,
    mzf1_outcome: Option<mzf1::Mzf1AnchorOutcome>,
}

fn prepare_stage1_install_bytes(
    target_path: &Path,
    stage1_bytes: Vec<u8>,
    factory_sec0: &[u8; SECTOR_SIZE],
    opts: &Stage1InstallOptions,
) -> Result<Stage1InstallPlan, OptionA2Error> {
    if stage1_bytes.is_empty() || stage1_bytes.len() > mzd_boot_layout::mzd1::MZD1_MAX_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "bootloader loader.bin size {} outside 1..={}",
            stage1_bytes.len(),
            mzd_boot_layout::mzd1::MZD1_MAX_BYTES
        )));
    }
    let stage1_header = mzd_boot_layout::mzd1::parse_and_verify_mzd1(&stage1_bytes)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("MZD1 verify failed: {e}")))?;
    let stage1_sha256 = Sha256::hash_bytes(&stage1_bytes);
    if let Some(expected) = opts.expected_stage1_sha256
        && stage1_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stage 1 SHA-256 mismatch: got {stage1_sha256}, expected {expected}"
        )));
    }

    let opened = open_target(
        target_path,
        !opts.dry_run,
        (!opts.dry_run).then_some(opts.auth),
    )?;
    let (_factory_tbl, layout) =
        validate_factory_sector0_for_total(factory_sec0, opened.total_sectors)?;

    let stage1_sectors = stage1_bytes.len().div_ceil(SECTOR_SIZE) as u32;
    let (cmdline_sec, cmdline_payload_bytes) = build_cmdline_sector(&opts.cmdline)?;
    let cmdline_sector_sha256 = Sha256::hash_bytes(&cmdline_sec);
    let new_sec0 = build_option_a2_toob_sector_for_layout(
        &layout,
        stage1_bytes.len() as u32,
        stage1_sectors,
        cmdline_payload_bytes,
    )?;
    let new_sector0_sha256 = Sha256::hash_bytes(&new_sec0);
    let tail_margin_sectors = layout.total_sectors - (layout.payload_start_sector + stage1_sectors);
    if tail_margin_sectors < IBC_TAIL_HEADROOM_SECTORS {
        return Err(OptionA2Error::IbcReadBugRisk(format!(
            "Stage 1 tail margin {tail_margin_sectors} < required {IBC_TAIL_HEADROOM_SECTORS}"
        )));
    }

    let mut cur_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut cur_sec0, 0)?;
    let old_sector0_sha256 = Sha256::hash_bytes(&cur_sec0);

    let is_fresh_stock = cur_sec0 == *factory_sec0;
    if !is_fresh_stock
        && !(opts.allow_upgrade_from_option_a2
            && is_valid_option_a2_toob_for_total(&cur_sec0, opened.total_sectors))
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "live target sector 0 ({old_sector0_sha256}) does not match factory Sector 0 ({}) and upgrade is disallowed",
            Sha256::hash_bytes(factory_sec0)
        )));
    }

    if is_fresh_stock && opts.require_clean_canvas {
        let tail_start = (layout.stock_protected_end_excl as u64) * (SECTOR_SIZE as u64);
        let tail_len = opened.size_bytes - tail_start;
        let tail_clean =
            check_range_is_all_byte(&opened.file, tail_start, tail_len, FFX_ERASED_FILL_BYTE)?;
        if !tail_clean {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "Layer 2 REFUSED: {} tail sectors {}..{} are not pure 0x{:02x} on fresh install",
                target_path.display(),
                layout.stock_protected_end_excl,
                layout.total_sectors - 1,
                FFX_ERASED_FILL_BYTE
            )));
        }
    }

    let stock_before_sha256 =
        hash_stock_protected_range(&opened.file, layout.stock_protected_end_excl)?;
    if let Some(expected) = opts.expected_stock_sha256
        && stock_before_sha256 != expected
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Stock protected sectors 1..={} SHA-256 mismatch before write: got {stock_before_sha256}, expected {expected}",
            layout.stock_protected_last_sector_incl()
        )));
    }

    let mzf1_outcome = if let Some(ref b1_path) = opts.boot1_path {
        Some(mzf1::ensure_mzf1_anchor(
            b1_path,
            factory_sec0,
            stock_before_sha256,
            opts.auth.allow_regular_file,
            opts.dry_run,
        )?)
    } else {
        None
    };

    Ok(Stage1InstallPlan {
        opened,
        layout,
        stage1_bytes,
        stage1_header,
        stage1_sectors,
        tail_margin_sectors,
        stage1_sha256,
        cmdline_sec,
        cmdline_sector_sha256,
        new_sec0,
        new_sector0_sha256,
        old_sector0_sha256,
        is_fresh_stock,
        stock_before_sha256,
        mzf1_outcome,
    })
}

fn run_stage0_stock_revert(
    opened: &OpenedTarget,
    factory_sec0: &[u8; SECTOR_SIZE],
) -> Result<(), OptionA2Error> {
    let factory_s0_sha = Sha256::hash_bytes(factory_sec0);
    write_all_at_offset(&opened.file, factory_sec0, 0)?;
    flush_and_drop_cache(opened)?;
    let mut s0_check = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut s0_check, 0)?;
    if Sha256::hash_bytes(&s0_check) != factory_s0_sha {
        return Err(OptionA2Error::IntegrityMismatch(
            "ABORTED BEFORE STAGE A: Stage-0 sector-0 revert to Stock failed readback".to_string(),
        ));
    }
    Ok(())
}

fn write_and_verify_stage_a(plan: &Stage1InstallPlan) -> Result<(), OptionA2Error> {
    let cmd_off = (plan.layout.cmdline_sector as u64) * (SECTOR_SIZE as u64);
    let payload_off = (plan.layout.payload_start_sector as u64) * (SECTOR_SIZE as u64);
    write_all_at_offset(&plan.opened.file, &plan.cmdline_sec, cmd_off)?;
    write_sector_aligned_chunks(&plan.opened.file, payload_off, &[&plan.stage1_bytes])?;
    flush_and_drop_cache(&plan.opened)?;

    let mut cmd_readback = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&plan.opened.file, &mut cmd_readback, cmd_off)?;
    if Sha256::hash_bytes(&cmd_readback) != plan.cmdline_sector_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stage 1 cmdline sector {} readback mismatch",
            plan.layout.cmdline_sector
        )));
    }
    let stage1_readback_sha = hash_range(
        &plan.opened.file,
        payload_off,
        plan.stage1_bytes.len() as u64,
    )?;
    if stage1_readback_sha != plan.stage1_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: Stage 1 readback SHA-256 mismatch (got {stage1_readback_sha}, expected {})",
            plan.stage1_sha256
        )));
    }
    let stock_after_a =
        hash_stock_protected_range(&plan.opened.file, plan.layout.stock_protected_end_excl)?;
    if stock_after_a != plan.stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "ABORTED BEFORE SECTOR-0 FLIP: protected Stock 1..={} changed during Stage A",
            plan.layout.stock_protected_last_sector_incl()
        )));
    }
    Ok(())
}

fn commit_stage_b_sector0(plan: &Stage1InstallPlan) -> Result<Digest, OptionA2Error> {
    write_all_at_offset(&plan.opened.file, &plan.new_sec0, 0)?;
    flush_and_drop_cache(&plan.opened)?;
    let mut final_sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&plan.opened.file, &mut final_sec0, 0)?;
    if Sha256::hash_bytes(&final_sec0) != plan.new_sector0_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(
            "Stage 1 Sector 0 readback SHA-256 mismatch after atomic flip".to_string(),
        ));
    }
    let stock_final =
        hash_stock_protected_range(&plan.opened.file, plan.layout.stock_protected_end_excl)?;
    if stock_final != plan.stock_before_sha256 {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "protected Stock 1..={} changed after Stage B",
            plan.layout.stock_protected_last_sector_incl()
        )));
    }
    Ok(stock_final)
}

/// Flash a verified `MZD1` bootloader image (`boot/loader.bin`, `<= 256 KiB`) from in-memory
/// bytes into `/dev/ffx00` using the mandatory 2-entry `TOOB` (`type=0` @ sector `8,208` +
/// 1-sector NUL `type=2` @ sector `8,192`), preserving Stock `1..=7,788` 100% untouched!
///
/// Enforces ALL 6 zero-brick armor layers: `MZD1` header + payload CRC-32 validation, clean-canvas
/// check on fresh Stock, immutable `MZF1` anchor on `boot1`, Layer-6 Stage-0 Stock-first revert on
/// upgrades, Stage-A SHA-256 readback before touching Sector 0, and Stage-B atomic 512 B Sector 0
/// flip with `BLKFLSBUF` readback verification.
pub fn install_stage1_toob_bytes(
    target_path: &Path,
    stage1_bytes: &[u8],
    factory_sec0: &[u8; SECTOR_SIZE],
    opts: &Stage1InstallOptions,
) -> Result<Stage1InstallReport, OptionA2Error> {
    let plan =
        prepare_stage1_install_bytes(target_path, stage1_bytes.to_vec(), factory_sec0, opts)?;

    if opts.dry_run {
        return Ok(Stage1InstallReport {
            dry_run: true,
            sector0_flipped: false,
            stage0_reverted_stock: false,
            stage1_header: plan.stage1_header,
            stage1_bytes: plan.stage1_bytes.len(),
            stage1_sectors: plan.stage1_sectors,
            tail_margin_sectors: plan.tail_margin_sectors,
            stage1_sha256: plan.stage1_sha256,
            cmdline_sector_sha256: plan.cmdline_sector_sha256,
            stock_protected_sha256: plan.stock_before_sha256,
            old_sector0_sha256: plan.old_sector0_sha256,
            new_sector0_sha256: plan.new_sector0_sha256,
            mzf1_outcome: plan.mzf1_outcome,
        });
    }

    // STAGE 0 (Layer 6 Safe Update): revert Sector 0 to Stock BEFORE overwriting dynamic slot
    let stage0_reverted_stock = if !plan.is_fresh_stock {
        run_stage0_stock_revert(&plan.opened, factory_sec0)?;
        true
    } else {
        false
    };

    // STAGE A: write cmdline + Stage 1 MZD1 image at dynamic slot, flush & SHA-256 readback verify!
    write_and_verify_stage_a(&plan)?;

    // STAGE B: atomic 512 B Sector 0 commit + readback verify!
    let stock_final = commit_stage_b_sector0(&plan)?;

    Ok(Stage1InstallReport {
        dry_run: false,
        sector0_flipped: true,
        stage0_reverted_stock,
        stage1_header: plan.stage1_header,
        stage1_bytes: plan.stage1_bytes.len(),
        stage1_sectors: plan.stage1_sectors,
        tail_margin_sectors: plan.tail_margin_sectors,
        stage1_sha256: plan.stage1_sha256,
        cmdline_sector_sha256: plan.cmdline_sector_sha256,
        stock_protected_sha256: stock_final,
        old_sector0_sha256: plan.old_sector0_sha256,
        new_sector0_sha256: plan.new_sector0_sha256,
        mzf1_outcome: plan.mzf1_outcome,
    })
}

/// File-backed wrapper around [`install_stage1_toob_bytes`].
pub fn install_stage1_toob(
    target_path: &Path,
    stage1_bin_path: &Path,
    factory_sec0: &[u8; SECTOR_SIZE],
    opts: &Stage1InstallOptions,
) -> Result<Stage1InstallReport, OptionA2Error> {
    let stage1_bytes = read_bounded_regular(
        stage1_bin_path,
        mzd_boot_layout::mzd1::MZD1_MAX_BYTES as u64,
    )?;
    install_stage1_toob_bytes(target_path, &stage1_bytes, factory_sec0, opts)
}

/// Read-only inspection of `/dev/ffx00` returning the installed Stage 1 [`InstalledStage1Info`]
/// when Sector 0 points to a valid `MZD1` Stage 1 SPL (`Ok(None)` for factory Stock or legacy
/// Split-TOOB). Works across any dynamic Stage 1 slot offset (`cmdline + 16`).
pub fn inspect_installed_stage1_mzd1(
    target_path: &Path,
) -> Result<Option<InstalledStage1Info>, OptionA2Error> {
    let opened = open_target(target_path, false, None)?;
    let mut sec0 = [0u8; SECTOR_SIZE];
    read_exact_at_offset(&opened.file, &mut sec0, 0)?;
    let Ok(table) = parse_toob_sector_for_total(&sec0, opened.total_sectors) else {
        return Ok(None);
    };
    if table.entries.len() != 2 {
        return Ok(None);
    }
    let Some(k) = table.entries.iter().find(|e| e.kind == TOOB_TYPE_KERNEL) else {
        return Ok(None);
    };
    let Some(c) = table.entries.iter().find(|e| e.kind == TOOB_TYPE_CMDLINE) else {
        return Ok(None);
    };
    if c.num_sectors != 1
        || c.start_sector < FFX00_SLOT_ALIGN_SECTORS
        || !c.start_sector.is_multiple_of(FFX00_SLOT_ALIGN_SECTORS)
        || k.start_sector
            != c.start_sector
                .saturating_add(FFX00_PAYLOAD_OFFSET_FROM_CMDLINE)
        || (k.payload_bytes as usize) < mzd_boot_layout::mzd1::MZD1_MIN_BYTES
        || (k.payload_bytes as usize) > mzd_boot_layout::mzd1::MZD1_MAX_BYTES
    {
        return Ok(None);
    }
    let mut buf = vec![0u8; k.payload_bytes as usize];
    read_exact_at_offset(
        &opened.file,
        &mut buf,
        (k.start_sector as u64) * (SECTOR_SIZE as u64),
    )?;
    match mzd_boot_layout::mzd1::parse_and_verify_mzd1(&buf) {
        Ok(header) => Ok(Some(InstalledStage1Info {
            header,
            sha256: Sha256::hash_bytes(&buf),
        })),
        Err(_) => Ok(None),
    }
}
