// SPDX-License-Identifier: GPL-3.0-or-later
//! Reliance Nitro (`relfs`) mount-option validation and safe CLI argument builders for
//! `/dev/mmcblk0p1` (Stock `/tmp/mnt/resources`).

#![forbid(unsafe_code)]

use crate::LayoutError;

/// Verified Stock Reliance Nitro logical block size for freshly formatted `mmcblk0p1` (`4096 B`,
/// matching Stock `74.00.324A` `/` and `/tmp/mnt/data`). Live-silicon benchmarks show `mkfs.relfs
/// -B:4096` delivers `3.16x` write and `2.0x` read throughput vs `-B:512` with only `53 KiB`
/// format overhead and `~2.3 MiB` (`0.26%`) tail slack across 1,184 `/tmp/mnt/resources` files.
pub const RELFS_LOGICAL_BLOCK_SIZE: u64 = 4096;

/// Safe Reliance Nitro bulk-restore mount option string (`trans=5020` = `VOLFULL | UMOUNT | SYNC`).
///
/// Disables ONLY the 5 s periodic timed flush thread during bulk tar restore while strictly
/// preserving `RelDriverVolumeTransact()` on `sync()` and `umount()`.
///
/// **HARD SAFETY INVARIANT:** NEVER pass `ignoresync` or `trans=0` — live silicon verification
/// proved `ignoresync` skips `RelDriverVolumeTransact()` on `umount` and silently drops all data.
pub const RELFS_BULK_RESTORE_MOUNT_OPTS: &str = "trans=5020";

/// Stock Reliance Nitro formatter binary path on Mazda Connect Gen-1 rootfs.
pub const MKFS_RELFS_BIN: &str = "/sbin/mkfs.relfs";

/// Stock Reliance Nitro integrity checker binary path on Mazda Connect Gen-1 rootfs.
pub const FSCK_RELFS_BIN: &str = "/sbin/fsck.relfs";

/// Validate Reliance Nitro (`relfs`) mount options fail-closed before invoking `mount(2)`.
///
/// Rejects `ignoresync`, `trans=0` (in decimal/octal/hex), whitespace/control chars, and any
/// `trans=<mask>` that clears the `UMOUNT` (`0x0020`) or `SYNC` (`0x1000`) commit bits.
pub fn validate_relfs_mount_opts(opts: &str) -> Result<(), LayoutError> {
    if opts
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(LayoutError::InvariantViolation(
            "relfs mount options contain forbidden whitespace or control bytes",
        ));
    }
    for tok in opts.split(',').filter(|t| !t.is_empty()) {
        let lower = tok.to_ascii_lowercase();
        if lower.contains("ignoresync") {
            return Err(LayoutError::InvariantViolation(
                "forbidden relfs mount option `ignoresync` (skips umount transaction commit)",
            ));
        }
        if let Some(raw_val) = lower.strip_prefix("trans=") {
            let hex_val = raw_val.strip_prefix("0x").unwrap_or(raw_val);
            if hex_val.is_empty() || !hex_val.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(LayoutError::InvariantViolation(
                    "malformed relfs `trans=` mount option",
                ));
            }
            let mask = u32::from_str_radix(hex_val, 16).map_err(|_| {
                LayoutError::InvariantViolation("overflowing relfs `trans=` mount option")
            })?;
            if mask == 0 || (mask & 0x1020) != 0x1020 {
                return Err(LayoutError::InvariantViolation(
                    "forbidden relfs `trans=` mask (must never be 0 and must keep UMOUNT|SYNC bits 0x1020)",
                ));
            }
        }
    }
    Ok(())
}

/// Validate a target device path for `mkfs.relfs` / `fsck.relfs`.
///
/// Strictly permits ONLY `/dev/mmcblk0p1` (the read-only Stock resources partition)
/// or loopback test devices (`/dev/loop[0-9]+`, `/tmp/loop[0-9]+`). Fails closed on
/// `/dev/mmcblk0p2`, whole-disk `/dev/mmcblk0`, MTD/SPI-NOR, or any other path.
pub fn validate_relfs_target_device(dev: &str) -> Result<(), LayoutError> {
    if dev == "/dev/mmcblk0p1" {
        return Ok(());
    }
    for prefix in ["/dev/loop", "/tmp/loop"] {
        if let Some(suffix) = dev.strip_prefix(prefix) {
            if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(());
            }
        }
    }
    Err(LayoutError::InvariantViolation(
        "refusing mkfs.relfs/fsck.relfs target outside /dev/mmcblk0p1 or loopback device",
    ))
}

/// Construct verified Stock `/sbin/mkfs.relfs` arguments (`DevName` MUST precede options;
/// passing flags before `DevName` fails with Reliance status `0x10310002`).
pub fn build_mkfs_relfs_args(dev: &str) -> Result<Vec<String>, LayoutError> {
    validate_relfs_target_device(dev)?;
    Ok(vec![
        dev.to_string(),
        format!("-B:{RELFS_LOGICAL_BLOCK_SIZE}"),
        "-V:3".to_string(),
        "-NoConfirm".to_string(),
    ])
}

/// Construct verified Stock `/sbin/fsck.relfs` arguments (`DevName` MUST precede options).
pub fn build_fsck_relfs_args(dev: &str, quick: bool) -> Result<Vec<String>, LayoutError> {
    validate_relfs_target_device(dev)?;
    let mut args = vec![dev.to_string(), "-V:3".to_string()];
    if quick {
        args.push("-Quick".to_string());
    }
    Ok(args)
}
