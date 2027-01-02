// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only Layer-2 clean-canvas pre-flight checks for `/dev/ffx00` and
//! `/dev/mmcblk0boot1` (`Guard #1`).

use crate::{FFX_ERASED_FILL_BYTE, OptionA2Error, is_valid_option_a2_toob_for_total};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;

/// Minimum required `/dev/mmcblk0boot1` partition size (`512 KiB`; dynamic — never hardcoded 1 MiB!).
pub const MIN_BOOT1_BYTES: u64 = 512 * 1024;
/// Maximum bounded read size for `/dev/mmcblk0boot1` clean-canvas check (`16 MiB`).
pub const MAX_BOOT1_BYTES: u64 = 16 * 1024 * 1024;

/// Read-only Layer-2 `mmcblk0boot1` clean-canvas check status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot1CanvasState {
    BlankZero,
    BlankFf,
    ExistingMzdBoot([u8; 4]),
}

/// Read-only Layer-2 clean-canvas pre-flight result.
#[derive(Debug, Clone)]
pub struct CleanCanvasReport {
    pub ffx00_tail_erased_fe: bool,
    pub ffx00_is_existing_option_a2: bool,
    pub boot1_bytes: Option<u64>,
    pub boot1_state: Option<Boot1CanvasState>,
}

fn open_ro_nofollow(path: &Path) -> Result<std::fs::File, OptionA2Error> {
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink in pre-flight check: {}",
            path.display()
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {} RO: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    let ft = meta.file_type();
    if !ft.is_file() && !ft.is_char_device() && !ft.is_block_device() {
        return Err(OptionA2Error::InvalidInput(format!(
            "{} is not a readable file/device",
            path.display()
        )));
    }
    Ok(file)
}

pub(crate) struct Boot1ScanSummary {
    pub(crate) total_bytes: u64,
    pub(crate) is_block: bool,
    pub(crate) all_zero: bool,
    pub(crate) all_ff: bool,
    pub(crate) first4: [u8; 4],
}

/// Strictly read-only bounded streaming scan of `boot1_path` with `O_NOFOLLOW | O_CLOEXEC`,
/// 64 KiB heap buffer (128 KiB stack-safe), and unconditional `EXT_CSD[179] = 0` restore.
pub(crate) fn scan_boot1_ro(boot1_path: &Path) -> Result<Boot1ScanSummary, OptionA2Error> {
    let file = open_ro_nofollow(boot1_path)?;
    let is_block = file
        .metadata()
        .map(|m| m.file_type().is_block_device())
        .unwrap_or(false);
    let emmc_guard = crate::mzf1::EmmcUserAreaGuard::arm_hardware(is_block);

    // Move `file` into the inner closure so it unconditionally closes BEFORE `emmc_guard`
    // restores `EXT_CSD[179] = 0`, even on early read/cap errors.
    let scan_res: Result<Boot1ScanSummary, OptionA2Error> = (move || {
        let mut file = file;
        // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
        let mut buf = vec![0u8; 65_536];
        let mut total_bytes: u64 = 0;
        let mut all_zero = true;
        let mut all_ff = true;
        let mut first4 = [0u8; 4];
        let mut have_first4 = 0usize;

        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", boot1_path.display())))?;
            if n == 0 {
                break;
            }
            if have_first4 < 4 {
                let take = (4 - have_first4).min(n);
                first4[have_first4..have_first4 + take].copy_from_slice(&buf[..take]);
                have_first4 += take;
            }
            if all_zero && buf[..n].iter().any(|&b| b != 0x00) {
                all_zero = false;
            }
            if all_ff && buf[..n].iter().any(|&b| b != 0xff) {
                all_ff = false;
            }
            total_bytes = total_bytes.saturating_add(n as u64);
            if total_bytes > MAX_BOOT1_BYTES {
                return Err(OptionA2Error::InvalidInput(format!(
                    "{} exceeds bounded boot1 read cap {MAX_BOOT1_BYTES} bytes",
                    boot1_path.display()
                )));
            }
        }
        Ok(Boot1ScanSummary {
            total_bytes,
            is_block,
            all_zero,
            all_ff,
            first4,
        })
    })();
    crate::mzf1::finish_with_emmc_restore(scan_res, emmc_guard)
}

/// **Layer 2 (`mmcblk0boot1`) Clean-Canvas Check:** Strictly read-only inspection verifying that
/// `boot1_path` is `>= 512 KiB` and is either 100% `0x00`, 100% `0xff`, or (ONLY when
/// `allow_existing_mzd_boot == true`) carries a valid `MZF1` factory anchor or `MZB1 v2` control
/// block. Any other non-blank content fails closed!
pub fn verify_boot1_clean_canvas(
    boot1_path: &Path,
    allow_existing_mzd_boot: bool,
) -> Result<(u64, Boot1CanvasState), OptionA2Error> {
    let scan = scan_boot1_ro(boot1_path)?;
    if scan.total_bytes < MIN_BOOT1_BYTES {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "Layer 2 REFUSED: {} size {} bytes < minimum {MIN_BOOT1_BYTES} bytes (512 KiB)",
            boot1_path.display(),
            scan.total_bytes
        )));
    }
    if scan.all_zero {
        return Ok((scan.total_bytes, Boot1CanvasState::BlankZero));
    }
    if scan.all_ff {
        return Ok((scan.total_bytes, Boot1CanvasState::BlankFf));
    }
    if allow_existing_mzd_boot {
        if let Ok(Some(_mzf1)) = crate::mzf1::read_mzf1_anchor(boot1_path) {
            return Ok((
                scan.total_bytes,
                Boot1CanvasState::ExistingMzdBoot(crate::mzf1::MZF1_MAGIC),
            ));
        }
        if let Ok(Some(_mzb1)) = crate::mzf1::read_mzb1_guarded(boot1_path, !scan.is_block) {
            return Ok((
                scan.total_bytes,
                Boot1CanvasState::ExistingMzdBoot(mzd_boot_layout::mzb1::MZB1_MAGIC),
            ));
        }
    }

    Err(OptionA2Error::SafetyInterlock(format!(
        "Layer 2 REFUSED: {} is NOT blank (first 4 bytes {:02x} {:02x} {:02x} {:02x}); refusing to overwrite unknown eMMC boot1 data",
        boot1_path.display(),
        scan.first4[0],
        scan.first4[1],
        scan.first4[2],
        scan.first4[3]
    )))
}

/// **Layer 2 Clean-Canvas Check (`/dev/ffx00` tail + optional `/dev/mmcblk0boot1`):**
/// - Fresh install (`allow_upgrade == false`): requires `/dev/ffx00` tail `7,789..44,743` to be
///   100% `0xfe` AND (if `boot1_path` is provided) `boot1` to be 100% `0x00` or `0xff`.
/// - Upgrade (`allow_upgrade == true`): permits non-`0xfe` tail ONLY if live sector 0 is a valid
///   existing 2-entry Stage 1 `TOOB` table, and permits existing `MZF1`/`MZB1 v2` on `boot1`.
pub fn verify_clean_canvas(
    ffx00_path: &Path,
    boot1_path: Option<&Path>,
    allow_upgrade: bool,
) -> Result<CleanCanvasReport, OptionA2Error> {
    let insp = crate::inspect_target(ffx00_path)?;
    let opened = crate::open_target_ro(ffx00_path)?;
    let mut sec0 = [0u8; crate::SECTOR_SIZE];
    crate::read_exact_at_offset_pub(&opened, &mut sec0, 0)?;
    let ffx00_is_existing_option_a2 = is_valid_option_a2_toob_for_total(&sec0, insp.total_sectors);

    if !insp.tail_is_erased_fe && !(allow_upgrade && ffx00_is_existing_option_a2) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "Layer 2 REFUSED: {} tail sectors {}..{} contain non-0x{:02x} bytes on non-Option-A2 device (refusing to clobber unknown data)",
            ffx00_path.display(),
            insp.stock_protected_end_excl,
            insp.total_sectors - 1,
            FFX_ERASED_FILL_BYTE
        )));
    }

    let (boot1_bytes, boot1_state) = if let Some(b1) = boot1_path {
        let (sz, st) = verify_boot1_clean_canvas(b1, allow_upgrade)?;
        (Some(sz), Some(st))
    } else {
        (None, None)
    };

    Ok(CleanCanvasReport {
        ffx00_tail_erased_fe: insp.tail_is_erased_fe,
        ffx00_is_existing_option_a2,
        boot1_bytes,
        boot1_state,
    })
}
