// SPDX-License-Identifier: GPL-3.0-or-later
//! High-level `MZF1` anchor read/ensure, fallback Sector-0 resolution, and factory `boot1` scrub.

use crate::mzf1::boot1_io::{
    Boot1ForceRoGuard, EmmcUserAreaGuard, flush_blkdev_cache, open_boot1, read_exact_at,
    write_all_at,
};
use crate::mzf1::{
    Boot1ScrubReport, DEFAULT_STOCK_TOOB_FALLBACK, FactorySector0Source, MZF1_RECORD_LEN,
    MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET, Mzf1Anchor, Mzf1AnchorLoad, Mzf1AnchorOutcome,
    POST_SWITCH_ROOT_STOCK_TOOB_FALLBACK, ResolvedFactorySector0,
};
use crate::sha256::{Digest, Sha256};
use crate::{OptionA2Error, SECTOR_SIZE, validate_factory_sector0};
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Read and verify the mirrored A/B `MZF1` anchor from `boot1_path` (strictly read-only).
///
/// - Returns `Ok(None)` when neither slot holds a valid `MZF1` record (e.g. blank `boot1`).
/// - Returns `Ok(Some(...))` when Slot A and/or Slot B decodes cleanly (self-healing if one
///   slot was torn by a power cut).
/// - Fails closed with `IntegrityMismatch` if BOTH slots decode validly but disagree!
pub fn read_mzf1_anchor(boot1_path: &Path) -> Result<Option<Mzf1AnchorLoad>, OptionA2Error> {
    let (file, _size, is_block) = open_boot1(boot1_path, false, true)?;
    let emmc_guard = EmmcUserAreaGuard::arm(is_block);
    let res = read_mzf1_anchor_from_file(&file, boot1_path);
    drop(file);
    let _ = emmc_guard.restore_now();
    res
}

fn read_mzf1_anchor_from_file(
    file: &File,
    path: &Path,
) -> Result<Option<Mzf1AnchorLoad>, OptionA2Error> {
    let mut raw_a = [0u8; MZF1_RECORD_LEN];
    let mut raw_b = [0u8; MZF1_RECORD_LEN];
    read_exact_at(file, &mut raw_a, MZF1_SLOT_A_OFFSET, path)?;
    read_exact_at(file, &mut raw_b, MZF1_SLOT_B_OFFSET, path)?;

    let a = Mzf1Anchor::decode(&raw_a).ok();
    let b = Mzf1Anchor::decode(&raw_b).ok();

    match (a, b) {
        (Some(aa), Some(bb)) => {
            if aa != bb {
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "MZF1 Slot A and Slot B disagree on {} (A.s0={}, B.s0={})",
                    path.display(),
                    aa.sector0_sha256,
                    bb.sector0_sha256
                )));
            }
            Ok(Some(Mzf1AnchorLoad {
                anchor: aa,
                slot_a_valid: true,
                slot_b_valid: true,
            }))
        }
        (Some(aa), None) => Ok(Some(Mzf1AnchorLoad {
            anchor: aa,
            slot_a_valid: true,
            slot_b_valid: false,
        })),
        (None, Some(bb)) => Ok(Some(Mzf1AnchorLoad {
            anchor: bb,
            slot_a_valid: false,
            slot_b_valid: true,
        })),
        (None, None) => Ok(None),
    }
}

/// Detect the clean-canvas factory fill byte (`0x00` or `0xFF`) of a `boot1` image/device that
/// does not yet have an `MZF1` anchor.
fn detect_boot1_factory_fill(file: &File, size: u64, path: &Path) -> Result<u8, OptionA2Error> {
    // First check if the entire partition is clean-canvas 0x00 or 0xFF.
    let mut buf = vec![0u8; 65_536];
    let mut all_zero = true;
    let mut all_ff = true;
    let mut off = 0u64;
    while off < size {
        let take = ((size - off) as usize).min(buf.len());
        read_exact_at(file, &mut buf[..take], off, path)?;
        if all_zero && buf[..take].iter().any(|&b| b != 0x00) {
            all_zero = false;
        }
        if all_ff && buf[..take].iter().any(|&b| b != 0xff) {
            all_ff = false;
        }
        if !all_zero && !all_ff {
            break;
        }
        off += take as u64;
    }
    if all_zero {
        return Ok(0x00);
    }
    if all_ff {
        return Ok(0xff);
    }

    // Two-Stage Stage 1 (`MZB1 v2` @ sectors 1/5):
    // verify unused MZF1 slots (0x00400/0x00C00) are pure 0x00 or 0xFF!
    let mut first4 = [0u8; 4];
    read_exact_at(file, &mut first4, 0, path)?;
    let has_valid_mzb1 = {
        let mut s1 = [0u8; mzd_boot_layout::mzb1::MZB1_SIZE];
        let mut s5 = [0u8; mzd_boot_layout::mzb1::MZB1_SIZE];
        read_exact_at(file, &mut s1, mzd_boot_layout::mzb1::MZB1_OFFSET_A, path).is_ok()
            && read_exact_at(file, &mut s5, mzd_boot_layout::mzb1::MZB1_OFFSET_B, path).is_ok()
            && mzd_boot_layout::mzb1::Mzb1ControlBlock::arbitrate(&s1, &s5).is_ok()
    };
    if !has_valid_mzb1 {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "refusing to write MZF1 onto unrecognized non-blank boot1 {} (first4={:02x?})",
            path.display(),
            first4
        )));
    }
    let mut slot_a = [0u8; MZF1_RECORD_LEN];
    let mut slot_b = [0u8; MZF1_RECORD_LEN];
    read_exact_at(file, &mut slot_a, MZF1_SLOT_A_OFFSET, path)?;
    read_exact_at(file, &mut slot_b, MZF1_SLOT_B_OFFSET, path)?;
    if slot_a.iter().all(|&b| b == 0x00) && slot_b.iter().all(|&b| b == 0x00) {
        return Ok(0x00);
    }
    if slot_a.iter().all(|&b| b == 0xff) && slot_b.iter().all(|&b| b == 0xff) {
        return Ok(0xff);
    }
    Err(OptionA2Error::SafetyInterlock(format!(
        "refusing to write MZF1 onto {} — control slack 0x00400/0x00C00 is not blank 0x00/0xFF",
        path.display()
    )))
}

fn write_both_mzf1_slots_verified(
    boot1_path: &Path,
    anchor: &Mzf1Anchor,
    is_block: bool,
    allow_regular_file: bool,
) -> Result<(), OptionA2Error> {
    let encoded = anchor.encode();
    let _ro_guard = Boot1ForceRoGuard::acquire(is_block)?;
    let (rw_file, _, _) = open_boot1(boot1_path, true, allow_regular_file)?;

    write_all_at(&rw_file, &encoded, MZF1_SLOT_A_OFFSET, boot1_path)?;
    flush_blkdev_cache(&rw_file, is_block);
    write_all_at(&rw_file, &encoded, MZF1_SLOT_B_OFFSET, boot1_path)?;
    flush_blkdev_cache(&rw_file, is_block);

    let mut rb_a = [0u8; MZF1_RECORD_LEN];
    let mut rb_b = [0u8; MZF1_RECORD_LEN];
    read_exact_at(&rw_file, &mut rb_a, MZF1_SLOT_A_OFFSET, boot1_path)?;
    read_exact_at(&rw_file, &mut rb_b, MZF1_SLOT_B_OFFSET, boot1_path)?;
    if rb_a != encoded || rb_b != encoded {
        return Err(OptionA2Error::IntegrityMismatch(
            "MZF1 readback verification failed after writing Slots A/B".to_string(),
        ));
    }
    drop(rw_file);
    drop(_ro_guard);
    Ok(())
}

/// Write-once / preserve-on-upgrade helper for mirrored A/B `MZF1` anchors in `mmcblk0boot1`.
///
/// - On first install: captures clean-canvas `boot1_factory_fill`, writes Copy A (`0x00400`)
///   + sync, writes Copy B (`0x00C00`) + sync, and verifies byte-exact readback of both copies.
/// - On OS-to-OS overwrite: verifies existing `MZF1` matches `factory_sector0` and
///   `stock_protected_sha256` and leaves it **untouched** (healing a damaged mirror copy if one
///   slot was torn by a prior power cut).
pub fn ensure_mzf1_anchor(
    boot1_path: &Path,
    factory_sector0: &[u8; SECTOR_SIZE],
    stock_protected_sha256: Digest,
    allow_regular_file: bool,
    dry_run: bool,
) -> Result<Mzf1AnchorOutcome, OptionA2Error> {
    validate_factory_sector0(factory_sector0)?;
    let (ro_file, size, is_block) = open_boot1(boot1_path, false, allow_regular_file)?;
    let emmc_guard = EmmcUserAreaGuard::arm(is_block);

    if let Some(existing) = read_mzf1_anchor_from_file(&ro_file, boot1_path)? {
        if existing.anchor.factory_sector0 != *factory_sector0 {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "existing MZF1 anchor factory_sector0 ({}) does not match supplied factory Sector 0 ({})",
                existing.anchor.sector0_sha256,
                Sha256::hash_bytes(factory_sector0)
            )));
        }
        if existing.anchor.stock_protected_sha256 != stock_protected_sha256 {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "existing MZF1 anchor stock_protected ({}) does not match live Stock ({stock_protected_sha256})",
                existing.anchor.stock_protected_sha256
            )));
        }
        let fill = existing.anchor.boot1_factory_fill;
        if existing.slot_a_valid && existing.slot_b_valid {
            drop(ro_file);
            emmc_guard.restore_now()?;
            return Ok(if dry_run {
                Mzf1AnchorOutcome::DryRun {
                    already_present: true,
                    boot1_factory_fill: fill,
                }
            } else {
                Mzf1AnchorOutcome::Preserved {
                    boot1_factory_fill: fill,
                    healed_slot: false,
                }
            });
        }
        if dry_run {
            drop(ro_file);
            emmc_guard.restore_now()?;
            return Ok(Mzf1AnchorOutcome::DryRun {
                already_present: true,
                boot1_factory_fill: fill,
            });
        }
        drop(ro_file);
        let _ro_guard = Boot1ForceRoGuard::acquire(is_block)?;
        let (rw_file, _, _) = open_boot1(boot1_path, true, allow_regular_file)?;
        let encoded = existing.anchor.encode();
        let heal_off = if !existing.slot_a_valid {
            MZF1_SLOT_A_OFFSET
        } else {
            MZF1_SLOT_B_OFFSET
        };
        write_all_at(&rw_file, &encoded, heal_off, boot1_path)?;
        flush_blkdev_cache(&rw_file, is_block);
        let mut rb = [0u8; MZF1_RECORD_LEN];
        read_exact_at(&rw_file, &mut rb, heal_off, boot1_path)?;
        if rb != encoded {
            return Err(OptionA2Error::IntegrityMismatch(
                "MZF1 mirror-slot heal readback mismatch".to_string(),
            ));
        }
        drop(rw_file);
        drop(_ro_guard);
        emmc_guard.restore_now()?;
        return Ok(Mzf1AnchorOutcome::Preserved {
            boot1_factory_fill: fill,
            healed_slot: true,
        });
    }

    let fill = detect_boot1_factory_fill(&ro_file, size, boot1_path)?;
    let anchor = Mzf1Anchor::new(*factory_sector0, stock_protected_sha256, fill)?;
    drop(ro_file);
    if dry_run {
        emmc_guard.restore_now()?;
        return Ok(Mzf1AnchorOutcome::DryRun {
            already_present: false,
            boot1_factory_fill: fill,
        });
    }

    write_both_mzf1_slots_verified(boot1_path, &anchor, is_block, allow_regular_file)?;
    emmc_guard.restore_now()?;

    Ok(Mzf1AnchorOutcome::WrittenFresh {
        boot1_factory_fill: fill,
    })
}

/// Post-`.up` self-repair helper: refresh mirrored A/B `MZF1` anchors in `mmcblk0boot1` from live
/// `/dev/ffx00` `FactoryStock` Sector 0 + live `stock_protected_sha256`, **preserving** any
/// existing `boot1_factory_fill` byte (`0x00`/`0xFF`) and **unconditionally restoring** eMMC
/// `EXT_CSD[179] PARTITION_ACCESS = 0` before returning (Zero-Brick Invariant #6).
pub fn refresh_mzf1_anchor_from_live_stock(
    boot1_path: &Path,
    live_factory_sector0: &[u8; SECTOR_SIZE],
    live_stock_protected_sha256: Digest,
    allow_regular_file: bool,
    dry_run: bool,
) -> Result<Mzf1AnchorOutcome, OptionA2Error> {
    validate_factory_sector0(live_factory_sector0)?;
    let (ro_file, size, is_block) = open_boot1(boot1_path, false, allow_regular_file)?;
    let emmc_guard = EmmcUserAreaGuard::arm(is_block);

    let existing_opt = read_mzf1_anchor_from_file(&ro_file, boot1_path)?;
    let (fill, already_present, unchanged_and_both_valid) = match existing_opt {
        Some(existing) => {
            let matches = existing.anchor.factory_sector0 == *live_factory_sector0
                && existing.anchor.stock_protected_sha256 == live_stock_protected_sha256;
            (
                existing.anchor.boot1_factory_fill,
                true,
                matches && existing.slot_a_valid && existing.slot_b_valid,
            )
        }
        None => (
            detect_boot1_factory_fill(&ro_file, size, boot1_path)?,
            false,
            false,
        ),
    };
    drop(ro_file);

    if unchanged_and_both_valid {
        emmc_guard.restore_now()?;
        return Ok(if dry_run {
            Mzf1AnchorOutcome::DryRun {
                already_present: true,
                boot1_factory_fill: fill,
            }
        } else {
            Mzf1AnchorOutcome::Preserved {
                boot1_factory_fill: fill,
                healed_slot: false,
            }
        });
    }
    if dry_run {
        emmc_guard.restore_now()?;
        return Ok(Mzf1AnchorOutcome::DryRun {
            already_present,
            boot1_factory_fill: fill,
        });
    }

    let anchor = Mzf1Anchor::new(*live_factory_sector0, live_stock_protected_sha256, fill)?;
    write_both_mzf1_slots_verified(boot1_path, &anchor, is_block, allow_regular_file)?;
    emmc_guard.restore_now()?;

    Ok(if already_present {
        Mzf1AnchorOutcome::Refreshed {
            boot1_factory_fill: fill,
        }
    } else {
        Mzf1AnchorOutcome::WrittenFresh {
            boot1_factory_fill: fill,
        }
    })
}

/// Resolve the vehicle's 512-byte factory Sector 0 strictly read-only for Zero-USB Uninstall:
/// 1. Primary: mirrored A/B `MZF1` anchor in `boot1_path` (`0x00400` / `0x00C00`).
/// 2. Fallback: bytes `[0..512]` of read-only embedded `/lib/stock/ffx00-stock.bin` so even a
///    wiped or corrupted `mmcblk0boot1` NEVER breaks Zero-USB Uninstall.
pub fn resolve_factory_sector0_with_fallback(
    boot1_path: Option<&Path>,
    stock_toob_fallback: Option<&Path>,
) -> Result<ResolvedFactorySector0, OptionA2Error> {
    if let Some(b1) = boot1_path
        && let Ok(Some(loaded)) = read_mzf1_anchor(b1)
    {
        return Ok(ResolvedFactorySector0 {
            factory_sector0: loaded.anchor.factory_sector0,
            sector0_sha256: loaded.anchor.sector0_sha256,
            stock_protected_sha256: Some(loaded.anchor.stock_protected_sha256),
            source: FactorySector0Source::Boot1Mzf1 {
                boot1_factory_fill: loaded.anchor.boot1_factory_fill,
            },
        });
    }

    let resolved_stock_path = match stock_toob_fallback {
        Some(p) if p.exists() => Some(p),
        Some(p) if p == Path::new(DEFAULT_STOCK_TOOB_FALLBACK) => {
            let run_copy = Path::new(POST_SWITCH_ROOT_STOCK_TOOB_FALLBACK);
            if run_copy.exists() {
                Some(run_copy)
            } else {
                Some(p)
            }
        }
        other => other,
    };

    if let Some(stock_path) = resolved_stock_path {
        let sym = std::fs::symlink_metadata(stock_path)
            .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", stock_path.display())))?;
        if sym.file_type().is_symlink() || !sym.file_type().is_file() {
            return Err(OptionA2Error::InvalidInput(format!(
                "stock TOOB fallback {} must be a regular non-symlink file",
                stock_path.display()
            )));
        }
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
            .open(stock_path)
            .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", stock_path.display())))?;
        let mut sec0 = [0u8; SECTOR_SIZE];
        f.read_exact(&mut sec0).map_err(|e| {
            OptionA2Error::Io(format!(
                "read 512 B sector 0 from {}: {e}",
                stock_path.display()
            ))
        })?;
        validate_factory_sector0(&sec0)?;
        let sha = Sha256::hash_bytes(&sec0);
        return Ok(ResolvedFactorySector0 {
            factory_sector0: sec0,
            sector0_sha256: sha,
            stock_protected_sha256: None,
            source: FactorySector0Source::StockToobFallback,
        });
    }

    Err(OptionA2Error::SafetyInterlock(
        "no valid MZF1 anchor in boot1 and no valid stock TOOB fallback available".to_string(),
    ))
}

/// Scrub `mmcblk0boot1` (or an offline mock image) completely back to its factory fill byte
/// (`MZF1.boot1_factory_fill` if present, else `fill_override`, else `0x00`), verifying full
/// readback equality and restoring `force_ro = 1` + eMMC `PARTITION_ACCESS = 0`.
pub fn scrub_boot1_to_factory_fill(
    boot1_path: &Path,
    fill_override: Option<u8>,
    allow_regular_file: bool,
    dry_run: bool,
) -> Result<Boot1ScrubReport, OptionA2Error> {
    let (ro_file, size, is_block) = open_boot1(boot1_path, false, allow_regular_file)?;
    let emmc_guard = EmmcUserAreaGuard::arm(is_block);
    let detected_fill = read_mzf1_anchor_from_file(&ro_file, boot1_path)
        .ok()
        .flatten()
        .map(|l| l.anchor.boot1_factory_fill);
    let fill_byte = fill_override.or(detected_fill).unwrap_or(0x00);
    if fill_byte != 0x00 && fill_byte != 0xff {
        return Err(OptionA2Error::InvalidInput(format!(
            "boot1 scrub fill byte must be 0x00 or 0xff (got 0x{fill_byte:02x})"
        )));
    }

    if dry_run {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 65_536];
        let mut off = 0u64;
        while off < size {
            let take = ((size - off) as usize).min(buf.len());
            read_exact_at(&ro_file, &mut buf[..take], off, boot1_path)?;
            hasher.update(&buf[..take]);
            off += take as u64;
        }
        drop(ro_file);
        emmc_guard.restore_now()?;
        return Ok(Boot1ScrubReport {
            dry_run: true,
            size_bytes: size,
            fill_byte,
            full_boot1_sha256: hasher.finalize(),
        });
    }
    drop(ro_file);

    let _ro_guard = Boot1ForceRoGuard::acquire(is_block)?;
    let (rw_file, rw_size, _) = open_boot1(boot1_path, true, allow_regular_file)?;
    if rw_size != size {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "boot1 size changed unexpectedly ({size} -> {rw_size})"
        )));
    }

    // Heap-allocated 64 KiB buffer stays safely inside Stock 3.0.35's 128 KiB RLIMIT_STACK.
    let chunk_buf = vec![fill_byte; 65_536];
    let mut off = 0u64;
    while off < size {
        let take = ((size - off) as usize).min(chunk_buf.len());
        write_all_at(&rw_file, &chunk_buf[..take], off, boot1_path)?;
        off += take as u64;
    }
    flush_blkdev_cache(&rw_file, is_block);

    // Full readback verification proving 0 bytes differ from factory fill!
    let mut rb = vec![0u8; 65_536];
    let mut hasher = Sha256::new();
    let mut voff = 0u64;
    while voff < size {
        let take = ((size - voff) as usize).min(rb.len());
        read_exact_at(&rw_file, &mut rb[..take], voff, boot1_path)?;
        if rb[..take].iter().any(|&b| b != fill_byte) {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "boot1 scrub readback mismatch on {} around offset 0x{voff:x} (expected 0x{fill_byte:02x})",
                boot1_path.display()
            )));
        }
        hasher.update(&rb[..take]);
        voff += take as u64;
    }

    drop(rw_file);
    drop(_ro_guard);
    emmc_guard.restore_now()?;

    Ok(Boot1ScrubReport {
        dry_run: false,
        size_bytes: size,
        fill_byte,
        full_boot1_sha256: hasher.finalize(),
    })
}
