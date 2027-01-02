// SPDX-License-Identifier: GPL-3.0-or-later
//! High-level `MZF1` anchor read/ensure, fallback Sector-0 resolution, and factory `boot1` scrub.

use crate::mzf1::boot1_io::{
    Boot1ForceRoGuard, EmmcUserAreaGuard, flush_blkdev_cache, open_boot1, read_exact_at,
    write_all_at,
};
use crate::mzf1::{
    Boot1ScrubReport, DEFAULT_STOCK_TOOB_FALLBACK, FactorySector0Source, MZF1_MAGIC,
    MZF1_RECORD_LEN, MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET, Mzf1Anchor, Mzf1AnchorLoad,
    Mzf1AnchorOutcome, POST_SWITCH_ROOT_STOCK_TOOB_FALLBACK, ResolvedFactorySector0,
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
    let emmc_guard = EmmcUserAreaGuard::arm_hardware(is_block);
    let res = read_mzf1_anchor_from_file(&file, boot1_path);
    drop(file);
    match (res, emmc_guard.restore_now()) {
        (Ok(val), Ok(())) => Ok(val),
        (Ok(_), Err(restore_err)) => Err(restore_err),
        (Err(read_err), Ok(())) => Err(read_err),
        (Err(read_err), Err(restore_err)) => Err(OptionA2Error::Io(format!(
            "{read_err}; additionally failed to restore eMMC user area: {restore_err}"
        ))),
    }
}

fn decode_mzf1_slots_from_file(
    file: &File,
    path: &Path,
) -> Result<(Option<Mzf1Anchor>, Option<Mzf1Anchor>), OptionA2Error> {
    let mut raw_a = [0u8; MZF1_RECORD_LEN];
    let mut raw_b = [0u8; MZF1_RECORD_LEN];
    read_exact_at(file, &mut raw_a, MZF1_SLOT_A_OFFSET, path)?;
    read_exact_at(file, &mut raw_b, MZF1_SLOT_B_OFFSET, path)?;
    Ok((
        Mzf1Anchor::decode(&raw_a).ok(),
        Mzf1Anchor::decode(&raw_b).ok(),
    ))
}

fn read_mzf1_anchor_from_file(
    file: &File,
    path: &Path,
) -> Result<Option<Mzf1AnchorLoad>, OptionA2Error> {
    let (a, b) = decode_mzf1_slots_from_file(file, path)?;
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

const BOOT1_CONTROL_REGION_BYTES: u64 = 0x01000;
const BOOT1_RESERVED_SECTOR_4_OFFSET: u64 = 0x00800;
const BOOT1_MZF1_REGION_BYTES: usize = 1024;

/// Inspect `[start .. start + len)` in 64 KiB heap chunks (staying well inside Stock 3.0.35's
/// 128 KiB `RLIMIT_STACK`) and return `Ok(Some(0x00))` / `Ok(Some(0xFF))` when the entire range is
/// uniformly filled with that byte, or `Ok(None)` if mixed or empty.
fn detect_uniform_range_fill(
    file: &File,
    start: u64,
    len: u64,
    path: &Path,
) -> Result<Option<u8>, OptionA2Error> {
    if len == 0 {
        return Ok(None);
    }
    let mut buf = vec![0u8; 65_536];
    let mut all_zero = true;
    let mut all_ff = true;
    let mut off = start;
    let end = start.saturating_add(len);
    while off < end {
        let take = ((end - off) as usize).min(buf.len());
        read_exact_at(file, &mut buf[..take], off, path)?;
        if all_zero && buf[..take].iter().any(|&b| b != 0x00) {
            all_zero = false;
        }
        if all_ff && buf[..take].iter().any(|&b| b != 0xff) {
            all_ff = false;
        }
        if !all_zero && !all_ff {
            return Ok(None);
        }
        off += take as u64;
    }
    Ok(if all_zero {
        Some(0x00)
    } else if all_ff {
        Some(0xff)
    } else {
        None
    })
}

fn read_mzb1_sector_validity(file: &File, path: &Path) -> (bool, bool) {
    let mut s1 = [0u8; mzd_boot_layout::mzb1::MZB1_SIZE];
    let mut s5 = [0u8; mzd_boot_layout::mzb1::MZB1_SIZE];
    let a_ok = read_exact_at(file, &mut s1, mzd_boot_layout::mzb1::MZB1_OFFSET_A, path).is_ok()
        && mzd_boot_layout::mzb1::Mzb1ControlBlock::decode(&s1).is_ok();
    let b_ok = read_exact_at(file, &mut s5, mzd_boot_layout::mzb1::MZB1_OFFSET_B, path).is_ok()
        && mzd_boot_layout::mzb1::Mzb1ControlBlock::decode(&s5).is_ok();
    (a_ok, b_ok)
}

/// Detect the clean-canvas factory fill byte (`0x00` or `0xFF`) of a `boot1` image/device that
/// does not yet have an `MZF1` anchor.
fn detect_boot1_factory_fill(file: &File, size: u64, path: &Path) -> Result<u8, OptionA2Error> {
    if let Some(fill) = detect_uniform_range_fill(file, 0, size, path)? {
        return Ok(fill);
    }

    // Two-Stage Stage 1 (`MZB1 v2` @ sectors 1/5): verify reserved sectors `0`/`4`, sectors
    // `8..end`, and `MZF1` Slot B (`0x00C00..0x01000`) + Slot A slack (`0x00650..0x00800`) are
    // uniformly filled with the same `0x00`/`0xFF` factory byte. Accept either blank `slot_a` or a
    // torn partial `MZF1` Slot A write prefixed with `MZF1_MAGIC` so Install retry heals cleanly!
    let mut first4 = [0u8; 4];
    read_exact_at(file, &mut first4, 0, path)?;
    let (mzb1_a_ok, mzb1_b_ok) = read_mzb1_sector_validity(file, path);
    if !mzb1_a_ok && !mzb1_b_ok {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "refusing to write MZF1 onto unrecognized non-blank boot1 {} (first4={:02x?})",
            path.display(),
            first4
        )));
    }

    let slot_a_slack_off = MZF1_SLOT_A_OFFSET + MZF1_RECORD_LEN as u64;
    let slot_a_slack_len = BOOT1_RESERVED_SECTOR_4_OFFSET - slot_a_slack_off;
    let expected_regions = [
        (0u64, SECTOR_SIZE as u64),
        (BOOT1_RESERVED_SECTOR_4_OFFSET, SECTOR_SIZE as u64),
        (MZF1_SLOT_B_OFFSET, BOOT1_MZF1_REGION_BYTES as u64),
        (slot_a_slack_off, slot_a_slack_len),
        (
            BOOT1_CONTROL_REGION_BYTES,
            size.saturating_sub(BOOT1_CONTROL_REGION_BYTES),
        ),
    ];
    let mut common_fill: Option<u8> = None;
    for (start, len) in expected_regions {
        let Some(region_fill) = detect_uniform_range_fill(file, start, len, path)? else {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "refusing to write MZF1 onto {} — control/tail region 0x{start:x}..0x{:x} is not blank 0x00/0xFF",
                path.display(),
                start + len
            )));
        };
        if let Some(prev) = common_fill {
            if prev != region_fill {
                return Err(OptionA2Error::SafetyInterlock(format!(
                    "refusing to write MZF1 onto {} — mixed 0x00/0xFF fill across boot1 regions",
                    path.display()
                )));
            }
        } else {
            common_fill = Some(region_fill);
        }
    }
    let fill = common_fill.ok_or_else(|| {
        OptionA2Error::SafetyInterlock(format!(
            "refusing to write MZF1 onto {} — could not determine boot1 factory fill",
            path.display()
        ))
    })?;

    let mut slot_a = [0u8; MZF1_RECORD_LEN];
    read_exact_at(file, &mut slot_a, MZF1_SLOT_A_OFFSET, path)?;
    if slot_a.iter().all(|&b| b == fill) || slot_a.starts_with(&MZF1_MAGIC) {
        return Ok(fill);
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

fn heal_single_mzf1_slot(
    boot1_path: &Path,
    existing: &Mzf1AnchorLoad,
    is_block: bool,
    allow_regular_file: bool,
) -> Result<(), OptionA2Error> {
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
    Ok(())
}

enum ExistingMzf1State {
    Absent { fill: u8 },
    Present(Box<Mzf1AnchorLoad>),
    TornRefresh { fill: u8 },
}

fn inspect_existing_mzf1_for_upsert(
    ro_file: File,
    size: u64,
    boot1_path: &Path,
    factory_sector0: &[u8; SECTOR_SIZE],
    stock_protected_sha256: Digest,
    allow_overwrite_mismatch: bool,
) -> Result<ExistingMzf1State, OptionA2Error> {
    if !allow_overwrite_mismatch {
        return Ok(match read_mzf1_anchor_from_file(&ro_file, boot1_path)? {
            Some(existing) => ExistingMzf1State::Present(Box::new(existing)),
            None => ExistingMzf1State::Absent {
                fill: detect_boot1_factory_fill(&ro_file, size, boot1_path)?,
            },
        });
    }
    let (a, b) = decode_mzf1_slots_from_file(&ro_file, boot1_path)?;
    match (a, b) {
        (Some(aa), Some(bb)) if aa != bb => {
            let a_matches = aa.factory_sector0 == *factory_sector0
                && aa.stock_protected_sha256 == stock_protected_sha256;
            let b_matches = bb.factory_sector0 == *factory_sector0
                && bb.stock_protected_sha256 == stock_protected_sha256;
            if aa.boot1_factory_fill == bb.boot1_factory_fill && (a_matches || b_matches) {
                Ok(ExistingMzf1State::TornRefresh {
                    fill: aa.boot1_factory_fill,
                })
            } else {
                Err(OptionA2Error::IntegrityMismatch(format!(
                    "MZF1 Slot A and Slot B disagree on {} (A.s0={}, B.s0={})",
                    boot1_path.display(),
                    aa.sector0_sha256,
                    bb.sector0_sha256
                )))
            }
        }
        (Some(aa), Some(_)) => Ok(ExistingMzf1State::Present(Box::new(Mzf1AnchorLoad {
            anchor: aa,
            slot_a_valid: true,
            slot_b_valid: true,
        }))),
        (Some(aa), None) => Ok(ExistingMzf1State::Present(Box::new(Mzf1AnchorLoad {
            anchor: aa,
            slot_a_valid: true,
            slot_b_valid: false,
        }))),
        (None, Some(bb)) => Ok(ExistingMzf1State::Present(Box::new(Mzf1AnchorLoad {
            anchor: bb,
            slot_a_valid: false,
            slot_b_valid: true,
        }))),
        (None, None) => Ok(ExistingMzf1State::Absent {
            fill: detect_boot1_factory_fill(&ro_file, size, boot1_path)?,
        }),
    }
}

/// Single unified `MZF1` state/write path shared by [`ensure_mzf1_anchor`] (write-once /
/// fail-closed on mismatch) and [`refresh_mzf1_anchor_from_live_stock`] (post-`.up` refresh
/// preserving existing `boot1_factory_fill`). Unconditionally restores eMMC
/// `EXT_CSD[179] PARTITION_ACCESS = 0` before returning (Zero-Brick Invariant #6).
fn upsert_mzf1_anchor(
    boot1_path: &Path,
    factory_sector0: &[u8; SECTOR_SIZE],
    stock_protected_sha256: Digest,
    allow_regular_file: bool,
    dry_run: bool,
    allow_overwrite_mismatch: bool,
) -> Result<Mzf1AnchorOutcome, OptionA2Error> {
    validate_factory_sector0(factory_sector0)?;
    let (ro_file, size, is_block) = open_boot1(boot1_path, false, allow_regular_file)?;
    let emmc_guard = EmmcUserAreaGuard::arm_hardware(is_block);

    // Takes ownership of `ro_file` so it closes before any error return, RW reopen, or restore.
    let state = inspect_existing_mzf1_for_upsert(
        ro_file,
        size,
        boot1_path,
        factory_sector0,
        stock_protected_sha256,
        allow_overwrite_mismatch,
    )?;

    let (already_present, fill) = match state {
        ExistingMzf1State::Present(existing) => {
            let fill = existing.anchor.boot1_factory_fill;
            let s0_matches = existing.anchor.factory_sector0 == *factory_sector0;
            let stock_matches = existing.anchor.stock_protected_sha256 == stock_protected_sha256;
            if s0_matches && stock_matches {
                if dry_run {
                    emmc_guard.restore_now()?;
                    return Ok(Mzf1AnchorOutcome::DryRun {
                        already_present: true,
                        boot1_factory_fill: fill,
                    });
                }
                let healed_slot = !(existing.slot_a_valid && existing.slot_b_valid);
                if healed_slot {
                    heal_single_mzf1_slot(boot1_path, &existing, is_block, allow_regular_file)?;
                }
                emmc_guard.restore_now()?;
                return Ok(Mzf1AnchorOutcome::Preserved {
                    boot1_factory_fill: fill,
                    healed_slot,
                });
            }
            if !allow_overwrite_mismatch {
                if !s0_matches {
                    return Err(OptionA2Error::IntegrityMismatch(format!(
                        "existing MZF1 anchor factory_sector0 ({}) does not match supplied factory Sector 0 ({})",
                        existing.anchor.sector0_sha256,
                        Sha256::hash_bytes(factory_sector0)
                    )));
                }
                return Err(OptionA2Error::IntegrityMismatch(format!(
                    "existing MZF1 anchor stock_protected ({}) does not match live Stock ({stock_protected_sha256})",
                    existing.anchor.stock_protected_sha256
                )));
            }
            (true, fill)
        }
        ExistingMzf1State::TornRefresh { fill } => (true, fill),
        ExistingMzf1State::Absent { fill } => (false, fill),
    };

    if dry_run {
        emmc_guard.restore_now()?;
        return Ok(Mzf1AnchorOutcome::DryRun {
            already_present,
            boot1_factory_fill: fill,
        });
    }

    let anchor = Mzf1Anchor::new(*factory_sector0, stock_protected_sha256, fill)?;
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
    upsert_mzf1_anchor(
        boot1_path,
        factory_sector0,
        stock_protected_sha256,
        allow_regular_file,
        dry_run,
        false,
    )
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
    upsert_mzf1_anchor(
        boot1_path,
        live_factory_sector0,
        live_stock_protected_sha256,
        allow_regular_file,
        dry_run,
        true,
    )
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

enum Boot1ScrubSentinel {
    Mzb1B,
    Mzb1A,
    Mzf1 { slot_b_present: bool },
}

/// Atomic-sentinel `boot1` wipe: clears sectors `8..end`, reserved sectors `0`/`4`, `MZF1` Slots
/// A & B (`2..3`, `6..7`), and the non-sentinel `MZB1` sector first, flushes the block device, and
/// **DEAD LAST** overwrites the single 512 B sentinel `MZB1` sector (`5` when valid, else `1`) so
/// `probe_boot1_state` transitions atomically from `HasMzb1` to `Blank` with zero `CMU-B1-01`
/// power-cut window!
fn write_boot1_atomic_sentinel_scrub(
    rw_file: &File,
    size: u64,
    fill_byte: u8,
    sentinel: Boot1ScrubSentinel,
    is_block: bool,
    boot1_path: &Path,
) -> Result<(), OptionA2Error> {
    // Heap-allocated 64 KiB buffer stays safely inside Stock 3.0.35's 128 KiB RLIMIT_STACK.
    let chunk_buf = vec![fill_byte; 65_536];
    let sector_buf = [fill_byte; SECTOR_SIZE];
    let mzf1_buf = [fill_byte; BOOT1_MZF1_REGION_BYTES];

    let mut off = BOOT1_CONTROL_REGION_BYTES;
    while off < size {
        let take = ((size - off) as usize).min(chunk_buf.len());
        write_all_at(rw_file, &chunk_buf[..take], off, boot1_path)?;
        off += take as u64;
    }
    write_all_at(rw_file, &sector_buf, 0, boot1_path)?;
    write_all_at(
        rw_file,
        &sector_buf,
        BOOT1_RESERVED_SECTOR_4_OFFSET,
        boot1_path,
    )?;

    match sentinel {
        Boot1ScrubSentinel::Mzb1B => {
            write_all_at(rw_file, &mzf1_buf, MZF1_SLOT_A_OFFSET, boot1_path)?;
            write_all_at(rw_file, &mzf1_buf, MZF1_SLOT_B_OFFSET, boot1_path)?;
            write_all_at(
                rw_file,
                &sector_buf,
                mzd_boot_layout::mzb1::MZB1_OFFSET_A,
                boot1_path,
            )?;
            flush_blkdev_cache(rw_file, is_block);
            // DEAD LAST: single 512 B sentinel sector 5 (`MZB1 B`) -> atomic `HasMzb1 -> Blank`!
            write_all_at(
                rw_file,
                &sector_buf,
                mzd_boot_layout::mzb1::MZB1_OFFSET_B,
                boot1_path,
            )?;
            flush_blkdev_cache(rw_file, is_block);
        }
        Boot1ScrubSentinel::Mzb1A => {
            write_all_at(rw_file, &mzf1_buf, MZF1_SLOT_A_OFFSET, boot1_path)?;
            write_all_at(rw_file, &mzf1_buf, MZF1_SLOT_B_OFFSET, boot1_path)?;
            write_all_at(
                rw_file,
                &sector_buf,
                mzd_boot_layout::mzb1::MZB1_OFFSET_B,
                boot1_path,
            )?;
            flush_blkdev_cache(rw_file, is_block);
            // DEAD LAST: single 512 B sentinel sector 1 (`MZB1 A`) -> atomic `HasMzb1 -> Blank`!
            write_all_at(
                rw_file,
                &sector_buf,
                mzd_boot_layout::mzb1::MZB1_OFFSET_A,
                boot1_path,
            )?;
            flush_blkdev_cache(rw_file, is_block);
        }
        Boot1ScrubSentinel::Mzf1 { slot_b_present } => {
            write_all_at(
                rw_file,
                &sector_buf,
                mzd_boot_layout::mzb1::MZB1_OFFSET_A,
                boot1_path,
            )?;
            write_all_at(
                rw_file,
                &sector_buf,
                mzd_boot_layout::mzb1::MZB1_OFFSET_B,
                boot1_path,
            )?;
            let (first_mzf1, last_mzf1) = if slot_b_present {
                (MZF1_SLOT_A_OFFSET, MZF1_SLOT_B_OFFSET)
            } else {
                (MZF1_SLOT_B_OFFSET, MZF1_SLOT_A_OFFSET)
            };
            write_all_at(rw_file, &mzf1_buf, first_mzf1, boot1_path)?;
            flush_blkdev_cache(rw_file, is_block);
            write_all_at(rw_file, &mzf1_buf, last_mzf1, boot1_path)?;
            flush_blkdev_cache(rw_file, is_block);
        }
    }
    Ok(())
}

/// Scrub `mmcblk0boot1` (or an offline mock image) completely back to its factory fill byte
/// (`MZF1.boot1_factory_fill` if present, else `fill_override`, else uniform sectors `8..end`,
/// else `0x00`), verifying full readback equality and restoring `force_ro = 1` + eMMC
/// `PARTITION_ACCESS = 0`.
pub fn scrub_boot1_to_factory_fill(
    boot1_path: &Path,
    fill_override: Option<u8>,
    allow_regular_file: bool,
    dry_run: bool,
) -> Result<Boot1ScrubReport, OptionA2Error> {
    let (ro_file, size, is_block) = open_boot1(boot1_path, false, allow_regular_file)?;
    let emmc_guard = EmmcUserAreaGuard::arm_hardware(is_block);

    // Scope `ro_file` so it unconditionally closes BEFORE any error return, RW reopen, or
    // `EmmcUserAreaGuard` `EXT_CSD[179] = 0` restore. Recover `boot1_factory_fill` even across
    // a torn post-.up refresh (`Slot A = new, Slot B = old`) or retry after MZF1 was already
    // wiped (inferring from uniform sectors `8..end`).
    let (fill_byte, sentinel, dry_run_sha) = {
        let ro_file = ro_file;
        let (slot_a, slot_b) = decode_mzf1_slots_from_file(&ro_file, boot1_path)?;
        let (has_mzb1_a, has_mzb1_b) = read_mzb1_sector_validity(&ro_file, boot1_path);
        let sentinel = if has_mzb1_b {
            Boot1ScrubSentinel::Mzb1B
        } else if has_mzb1_a {
            Boot1ScrubSentinel::Mzb1A
        } else {
            Boot1ScrubSentinel::Mzf1 {
                slot_b_present: slot_b.is_some(),
            }
        };
        let detected_fill = match (slot_a, slot_b) {
            (Some(aa), Some(bb)) if aa.boot1_factory_fill == bb.boot1_factory_fill => {
                Some(aa.boot1_factory_fill)
            }
            (Some(a), None) | (None, Some(a)) => Some(a.boot1_factory_fill),
            _ => None,
        };
        let tail_fill = if fill_override.is_none() && detected_fill.is_none() {
            detect_uniform_range_fill(
                &ro_file,
                BOOT1_CONTROL_REGION_BYTES,
                size.saturating_sub(BOOT1_CONTROL_REGION_BYTES),
                boot1_path,
            )?
        } else {
            None
        };
        let fill_byte = fill_override
            .or(detected_fill)
            .or(tail_fill)
            .unwrap_or(0x00);
        if fill_byte != 0x00 && fill_byte != 0xff {
            return Err(OptionA2Error::InvalidInput(format!(
                "boot1 scrub fill byte must be 0x00 or 0xff (got 0x{fill_byte:02x})"
            )));
        }
        let dry_run_sha = if dry_run {
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 65_536];
            let mut off = 0u64;
            while off < size {
                let take = ((size - off) as usize).min(buf.len());
                read_exact_at(&ro_file, &mut buf[..take], off, boot1_path)?;
                hasher.update(&buf[..take]);
                off += take as u64;
            }
            Some(hasher.finalize())
        } else {
            None
        };
        (fill_byte, sentinel, dry_run_sha)
    };

    if let Some(full_boot1_sha256) = dry_run_sha {
        emmc_guard.restore_now()?;
        return Ok(Boot1ScrubReport {
            dry_run: true,
            size_bytes: size,
            fill_byte,
            full_boot1_sha256,
        });
    }

    let _ro_guard = Boot1ForceRoGuard::acquire(is_block)?;
    let (rw_file, rw_size, _) = open_boot1(boot1_path, true, allow_regular_file)?;
    if rw_size != size {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "boot1 size changed unexpectedly ({size} -> {rw_size})"
        )));
    }

    write_boot1_atomic_sentinel_scrub(&rw_file, size, fill_byte, sentinel, is_block, boot1_path)?;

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
