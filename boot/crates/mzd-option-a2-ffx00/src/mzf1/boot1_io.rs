// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-Brick `/dev/mmcblk0boot1` target validation, positioned I/O, and `force_ro` RAII guard.

use crate::OptionA2Error;
use crate::mzf1::DEFAULT_BOOT1_DEVICE;
use crate::preflight::{MAX_BOOT1_BYTES, MIN_BOOT1_BYTES};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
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

fn query_file_or_blkdev_size(file: &File, path: &Path) -> Result<u64, OptionA2Error> {
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    let ft = meta.file_type();
    if ft.is_file() {
        Ok(meta.len())
    } else if ft.is_block_device() {
        let mut f = file;
        let end = f
            .seek(SeekFrom::End(0))
            .map_err(|e| OptionA2Error::Io(format!("seek end {}: {e}", path.display())))?;
        let _ = f.seek(SeekFrom::Start(0));
        Ok(end)
    } else {
        Err(OptionA2Error::InvalidInput(format!(
            "{} must be a regular file or block device",
            path.display()
        )))
    }
}

pub(super) fn open_boot1(
    path: &Path,
    writable: bool,
    allow_regular_file: bool,
) -> Result<(File, u64, bool), OptionA2Error> {
    validate_boot1_target_path(path, allow_regular_file)?;
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink boot1 target: {}",
            path.display()
        )));
    }
    let is_block = sym.file_type().is_block_device();
    if !is_block && !allow_regular_file {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-block boot1 target without allow_regular_file: {}",
            path.display()
        )));
    }
    if is_block && path.to_string_lossy() != DEFAULT_BOOT1_DEVICE {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing non-boot1 block device: {}",
            path.display()
        )));
    }

    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .map_err(|e| {
            OptionA2Error::Io(format!(
                "open {} ({}): {e}",
                path.display(),
                if writable { "rw" } else { "ro" }
            ))
        })?;
    let size = query_file_or_blkdev_size(&file, path)?;
    if !(MIN_BOOT1_BYTES..=MAX_BOOT1_BYTES).contains(&size) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "boot1 target {} size {size} bytes outside safe bounds [{MIN_BOOT1_BYTES}, {MAX_BOOT1_BYTES}]",
            path.display()
        )));
    }
    Ok((file, size, is_block))
}

pub(super) fn read_exact_at(
    file: &File,
    buf: &mut [u8],
    offset: u64,
    path: &Path,
) -> Result<(), OptionA2Error> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = file
            .read_at(&mut buf[done..], offset + done as u64)
            .map_err(|e| {
                OptionA2Error::Io(format!(
                    "pread {} @ 0x{:x}: {e}",
                    path.display(),
                    offset + done as u64
                ))
            })?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "unexpected EOF reading {} @ 0x{:x}",
                path.display(),
                offset + done as u64
            )));
        }
        done += n;
    }
    Ok(())
}

pub(super) fn write_all_at(
    file: &File,
    buf: &[u8],
    offset: u64,
    path: &Path,
) -> Result<(), OptionA2Error> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = file
            .write_at(&buf[done..], offset + done as u64)
            .map_err(|e| {
                OptionA2Error::Io(format!(
                    "pwrite {} @ 0x{:x}: {e}",
                    path.display(),
                    offset + done as u64
                ))
            })?;
        if n == 0 {
            return Err(OptionA2Error::Io(format!(
                "zero-byte write on {} @ 0x{:x}",
                path.display(),
                offset + done as u64
            )));
        }
        done += n;
    }
    Ok(())
}

/// RAII guard temporarily unlocking `/sys/block/mmcblk0boot1/force_ro` on Linux hardware and
/// unconditionally re-locking `force_ro = 1` on drop.
pub(super) struct Boot1ForceRoGuard {
    #[cfg(target_os = "linux")]
    unlocked: bool,
}

impl Boot1ForceRoGuard {
    pub(super) fn acquire(is_hardware_block: bool) -> Result<Self, OptionA2Error> {
        #[cfg(target_os = "linux")]
        {
            if !is_hardware_block {
                return Ok(Self { unlocked: false });
            }
            const FORCE_RO: &str = "/sys/block/mmcblk0boot1/force_ro";
            let p = Path::new(FORCE_RO);
            if p.exists() {
                let sym = std::fs::symlink_metadata(p)
                    .map_err(|e| OptionA2Error::Io(format!("lstat {FORCE_RO}: {e}")))?;
                if sym.file_type().is_symlink() {
                    return Err(OptionA2Error::ForbiddenTarget(format!(
                        "refusing symlink {FORCE_RO}"
                    )));
                }
                let mut f = OpenOptions::new()
                    .write(true)
                    .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                    .open(p)
                    .map_err(|e| OptionA2Error::Io(format!("open {FORCE_RO} rw: {e}")))?;
                std::io::Write::write_all(&mut f, b"0\n")
                    .map_err(|e| OptionA2Error::Io(format!("unlock {FORCE_RO}: {e}")))?;
                return Ok(Self { unlocked: true });
            }
            Ok(Self { unlocked: false })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = is_hardware_block;
            Ok(Self {})
        }
    }
}

impl Drop for Boot1ForceRoGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.unlocked {
            const FORCE_RO: &str = "/sys/block/mmcblk0boot1/force_ro";
            if let Ok(mut f) = OpenOptions::new()
                .write(true)
                .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
                .open(FORCE_RO)
            {
                let _ = std::io::Write::write_all(&mut f, b"1\n");
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn flush_blkdev_cache(file: &File, is_block: bool) {
    let _ = file.sync_all();
    if is_block {
        use std::os::unix::io::AsRawFd;
        const BLKFLSBUF: usize = 0x1261;
        unsafe extern "C" {
            fn ioctl(fd: std::ffi::c_int, request: usize, ...) -> std::ffi::c_int;
        }
        // SAFETY: Valid open block-device fd with no pointer argument for BLKFLSBUF.
        unsafe {
            let _ = ioctl(file.as_raw_fd(), BLKFLSBUF);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn flush_blkdev_cache(file: &File, _is_block: bool) {
    let _ = file.sync_all();
}

/// Default eMMC User Data Area block device used to restore `EXT_CSD[179] PARTITION_ACCESS = 0`.
pub const DEFAULT_EMMC_USER_DEV: &str = "/dev/mmcblk0";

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
