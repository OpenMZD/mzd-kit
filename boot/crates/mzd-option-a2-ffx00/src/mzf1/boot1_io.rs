// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-Brick `/dev/mmcblk0boot1` target validation, positioned I/O, `force_ro` RAII delegation
//! (`mzd_boot_layout::mzb1_io`), and eMMC `EXT_CSD[179] PARTITION_ACCESS = 0` restoration.

use crate::OptionA2Error;
use crate::ffx_io::flush_file_and_blkdev_cache;
use crate::mzf1::DEFAULT_BOOT1_DEVICE;
use mzd_boot_kexec::kexec::DEFAULT_EMMC_USER_DEV;
use mzd_boot_layout::mzb1_io::{Boot1ForceRoGuard as LayoutForceRoGuard, open_boot1_target};
use std::fs::File;
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::Path;

/// Strictly validate a `boot1` target path under Zero-Brick locks.
///
/// - When `allow_regular_file == false` (hardware CMU mode): ONLY exact `/dev/mmcblk0boot1` is
///   permitted. All other paths (`mmcblk0`, `mmcblk0p*`, `mmcblk0boot0`, `mmcblk0rpmb`, `mtd*`,
///   `spidev*`, `ocotp`, `nvmem`, `ffx*`, `/dev/mem`) are unconditionally rejected.
/// - When `allow_regular_file == true` (offline test image mode): still rejects any forbidden
///   hardware device path or symlink.
pub fn validate_boot1_target_path(
    path: &Path,
    allow_regular_file: bool,
) -> Result<(), OptionA2Error> {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if lower.is_empty() {
        return Err(OptionA2Error::ForbiddenTarget(
            "empty boot1 target path".to_string(),
        ));
    }
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    for forbidden in [
        "spidev",
        "ocotp",
        "nvmem",
        "mtdblock",
        "mmcblk0boot0",
        "mmcblk0rpmb",
    ] {
        if lower.contains(forbidden) {
            return Err(OptionA2Error::ForbiddenTarget(format!(
                "refusing forbidden path `{raw}` for boot1 anchor/scrub"
            )));
        }
    }
    if fname.starts_with("mtd")
        || fname.starts_with("ffx")
        || fname == "mem"
        || fname == "kmem"
        || fname == "port"
        || fname == "mmcblk0"
        || fname.starts_with("mmcblk0p")
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-boot1 hardware path `{raw}` (only {DEFAULT_BOOT1_DEVICE} is permitted)"
        )));
    }
    if !allow_regular_file && raw != DEFAULT_BOOT1_DEVICE {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "hardware boot1 write/scrub ONLY permits `{DEFAULT_BOOT1_DEVICE}` (got `{raw}`)"
        )));
    }
    Ok(())
}

pub(super) fn open_boot1(
    path: &Path,
    writable: bool,
    allow_regular_file: bool,
) -> Result<(File, u64, bool), OptionA2Error> {
    validate_boot1_target_path(path, allow_regular_file)?;
    open_boot1_target(path, writable, allow_regular_file).map_err(|msg| {
        if msg.contains("refusing ") || msg.contains("TOCTOU") {
            OptionA2Error::ForbiddenTarget(msg)
        } else if msg.contains("outside safe bounds") {
            OptionA2Error::SafetyInterlock(msg)
        } else {
            OptionA2Error::Io(msg)
        }
    })
}

pub(super) fn read_exact_at(
    file: &File,
    buf: &mut [u8],
    offset: u64,
    path: &Path,
) -> Result<(), OptionA2Error> {
    file.read_exact_at(buf, offset)
        .map_err(|e| OptionA2Error::Io(format!("pread {} @ 0x{offset:x}: {e}", path.display())))
}

pub(super) fn write_all_at(
    file: &File,
    buf: &[u8],
    offset: u64,
    path: &Path,
) -> Result<(), OptionA2Error> {
    file.write_all_at(buf, offset)
        .map_err(|e| OptionA2Error::Io(format!("pwrite {} @ 0x{offset:x}: {e}", path.display())))
}

pub(super) fn acquire_boot1_force_ro(
    is_hardware_block: bool,
) -> Result<LayoutForceRoGuard, OptionA2Error> {
    LayoutForceRoGuard::unlock_if_needed(cfg!(target_os = "linux") && is_hardware_block).map_err(
        |msg| {
            if msg.contains("refusing symlink") {
                OptionA2Error::ForbiddenTarget(msg)
            } else {
                OptionA2Error::Io(msg)
            }
        },
    )
}

pub(super) fn flush_blkdev_cache(file: &File, is_block: bool) -> Result<(), OptionA2Error> {
    flush_file_and_blkdev_cache(file, is_block)
}

/// Perform a strictly read-only `BLKFLSBUF` + 512-byte read on `emmc_user_dev` so
/// `mmc_blk_part_switch()` unconditionally restores `EXT_CSD[179] PARTITION_ACCESS = 0`
/// (User Data Area) before returning to Stock Linux `3.0.35` (Zero-Brick Invariant #6).
pub fn restore_emmc_user_area_dev(emmc_user_dev: &Path) -> Result<(), OptionA2Error> {
    let switched = mzd_boot_kexec::kexec::switch_emmc_to_user_area(emmc_user_dev).map_err(|e| {
        OptionA2Error::Io(format!(
            "restore eMMC EXT_CSD[179] PARTITION_ACCESS=0 via {}: {e}",
            emmc_user_dev.display()
        ))
    })?;
    if !switched {
        return Err(OptionA2Error::Io(format!(
            "restore eMMC EXT_CSD[179] PARTITION_ACCESS=0 failed: {} missing",
            emmc_user_dev.display()
        )));
    }
    Ok(())
}

/// On Linux hardware (`is_hardware_block == true`), restore eMMC `EXT_CSD[179] PARTITION_ACCESS = 0`
/// via `/dev/mmcblk0`. No-op for offline regular-file images or non-Linux hosts.
pub fn restore_emmc_user_area_if_linux(is_hardware_block: bool) -> Result<(), OptionA2Error> {
    if cfg!(target_os = "linux") && is_hardware_block {
        restore_emmc_user_area_dev(Path::new(DEFAULT_EMMC_USER_DEV))
    } else {
        Ok(())
    }
}

/// RAII guard guaranteeing `EXT_CSD[179] PARTITION_ACCESS = 0` is restored on EVERY exit path
/// (including error returns and unwinds) after accessing `/dev/mmcblk0boot1` (Zero-Brick
/// Invariant #6). Call [`Self::restore_now`] on normal exit paths to propagate failures loudly.
pub struct EmmcUserAreaGuard<'a> {
    dev: Option<&'a Path>,
}

impl<'a> EmmcUserAreaGuard<'a> {
    /// Arm for an explicit eMMC user-area device path (`Some(dev)` restores unconditionally on
    /// `restore_now` / drop; `None` is a no-op).
    pub const fn for_dev(dev: Option<&'a Path>) -> Self {
        Self { dev }
    }

    /// Arm for hardware `/dev/mmcblk0` on Linux when `is_hardware_block` is true.
    pub fn arm_hardware(is_hardware_block: bool) -> Self {
        if cfg!(target_os = "linux") && is_hardware_block {
            Self {
                dev: Some(Path::new(DEFAULT_EMMC_USER_DEV)),
            }
        } else {
            Self { dev: None }
        }
    }

    /// Restore eMMC user area immediately and propagate any failure loudly.
    pub fn restore_now(mut self) -> Result<(), OptionA2Error> {
        match self.dev.take() {
            Some(dev) => restore_emmc_user_area_dev(dev),
            None => Ok(()),
        }
    }
}

impl Drop for EmmcUserAreaGuard<'_> {
    fn drop(&mut self) {
        if let Some(dev) = self.dev.take()
            && let Err(e) = restore_emmc_user_area_dev(dev)
        {
            eprintln!("MZF1_EMMC_USER_AREA_RESTORE_WARN: {e}");
        }
    }
}

pub(crate) fn finish_with_emmc_restore<T>(
    res: Result<T, OptionA2Error>,
    emmc_guard: EmmcUserAreaGuard<'_>,
) -> Result<T, OptionA2Error> {
    match (res, emmc_guard.restore_now()) {
        (Ok(val), Ok(())) => Ok(val),
        (Ok(_), Err(restore_err)) => Err(restore_err),
        (Err(op_err), Ok(())) => Err(op_err),
        (Err(op_err), Err(restore_err)) => Err(OptionA2Error::Io(format!(
            "{op_err}; additionally failed to restore eMMC user area: {restore_err}"
        ))),
    }
}

fn is_hardware_boot1_target(boot1_path: &Path) -> bool {
    boot1_path == Path::new(DEFAULT_BOOT1_DEVICE)
        || std::fs::symlink_metadata(boot1_path).is_ok_and(|m| m.file_type().is_block_device())
}

/// Guarded `MZB1 v2` read on `boot1` guaranteeing `EXT_CSD[179] PARTITION_ACCESS = 0` restoration
/// on both normal return and error paths (Zero-Brick Invariant #6).
pub fn read_mzb1_guarded(
    boot1_path: &Path,
    allow_regular_file: bool,
) -> Result<Option<mzd_boot_layout::mzb1::Mzb1Arbitration>, OptionA2Error> {
    let emmc_guard = EmmcUserAreaGuard::arm_hardware(is_hardware_boot1_target(boot1_path));
    let res = mzd_boot_layout::mzb1_io::read_mzb1_from_boot1(boot1_path, allow_regular_file)
        .map_err(OptionA2Error::Io);
    finish_with_emmc_restore(res, emmc_guard)
}

/// Guarded atomic `MZB1 v2` write on `boot1` guaranteeing `EXT_CSD[179] PARTITION_ACCESS = 0`
/// restoration on both normal return and write-error paths (Zero-Brick Invariant #6).
pub fn write_mzb1_guarded(
    boot1_path: &Path,
    block: &mzd_boot_layout::mzb1::Mzb1ControlBlock,
    allow_regular_file: bool,
) -> Result<mzd_boot_layout::mzb1::Mzb1Arbitration, OptionA2Error> {
    let emmc_guard = EmmcUserAreaGuard::arm_hardware(is_hardware_boot1_target(boot1_path));
    let res =
        mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1(boot1_path, block, allow_regular_file)
            .map_err(OptionA2Error::Io);
    finish_with_emmc_restore(res, emmc_guard)
}

/// Guarded atomic `MZB1 v2` read-modify-write on `boot1` guaranteeing
/// `EXT_CSD[179] PARTITION_ACCESS = 0` restoration on both normal return and error paths
/// (Zero-Brick Invariant #6).
pub fn update_mzb1_guarded<F>(
    boot1_path: &Path,
    allow_regular_file: bool,
    mutate: F,
) -> Result<mzd_boot_layout::mzb1::Mzb1Arbitration, OptionA2Error>
where
    F: FnOnce(
        &mzd_boot_layout::mzb1::Mzb1ControlBlock,
    ) -> Result<mzd_boot_layout::mzb1::Mzb1ControlBlock, String>,
{
    let emmc_guard = EmmcUserAreaGuard::arm_hardware(is_hardware_boot1_target(boot1_path));
    let res = mzd_boot_layout::mzb1_io::update_mzb1_atomic_on_boot1(
        boot1_path,
        allow_regular_file,
        mutate,
    )
    .map_err(OptionA2Error::Io);
    finish_with_emmc_restore(res, emmc_guard)
}
