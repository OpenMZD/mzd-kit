// SPDX-License-Identifier: GPL-3.0-or-later
//! Structured Stage 2 error codes and atomic durable `last-boot-error.txt` persistence on `p4`.

use crate::OptionA2Error;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Relative path under `p4` where Stage 2 persists its latest diagnostic failure summary.
pub const LAST_BOOT_ERROR_REL_PATH: &str = "mzd-boot/persist/mzd/last-boot-error.txt";
/// Hard cap on persisted `last-boot-error.txt` size (`4 KiB`).
pub const MAX_LAST_BOOT_ERROR_BYTES: usize = 4096;
/// Maximum trailing RAM diag ring lines captured into `last-boot-error.txt`.
pub const MAX_LAST_BOOT_ERROR_RING_LINES: usize = 20;

// Structured Stage 2 error codes displayed on Screen::Error and persisted to last-boot-error.txt.
pub const ERR_UPD_ROOTFS: &str = "E-UPD-ROOTFS";
pub const ERR_UPD_VIP: &str = "E-UPD-VIP";
pub const ERR_UPD_MZB1: &str = "E-UPD-MZB1";
pub const ERR_UPD_P3RW: &str = "E-UPD-P3RW";
pub const ERR_UPD_PREFLIGHT: &str = "E-UPD-PREFLIGHT";
pub const ERR_UPD_VERIFY: &str = "E-UPD-VERIFY";
pub const ERR_UPD_EXTRACT: &str = "E-UPD-EXTRACT";
pub const ERR_UPD_STAGE: &str = "E-UPD-STAGE";
pub const ERR_UPD_STAGED_MISSING: &str = "E-UPD-STAGED-MISSING";
pub const ERR_UPD_RESUME: &str = "E-UPD-RESUME";
pub const ERR_INS_SCRATCH: &str = "E-INS-SCRATCH";
pub const ERR_INS_TWOS: &str = "E-INS-TWOS";
pub const ERR_INS_VIP: &str = "E-INS-VIP";
pub const ERR_INS_PREFLIGHT: &str = "E-INS-PREFLIGHT";
pub const ERR_INS_ROOTFS: &str = "E-INS-ROOTFS";
pub const ERR_INS_MOUNT: &str = "E-INS-MOUNT";
pub const ERR_INS_EXEC: &str = "E-INS-EXEC";
pub const ERR_RST_SCRATCH: &str = "E-RST-SCRATCH";
pub const ERR_RST_VIP: &str = "E-RST-VIP";
pub const ERR_RST_MOUNT: &str = "E-RST-MOUNT";
pub const ERR_RST_EXEC: &str = "E-RST-EXEC";
pub const ERR_BOOT_OS: &str = "E-BOOT-OS";
pub const ERR_BOOT_STOCK: &str = "E-BOOT-STOCK";
pub const ERR_TRY_USB: &str = "E-TRY-USB";
pub const ERR_BATT_LOW: &str = "E-BATT-LOW";

/// Classify an [`OptionA2Error`] from `execute_single_slot_update_with_progress` into a
/// concrete `E-UPD-*` diagnostic code.
pub fn classify_update_error_code(err: &OptionA2Error) -> &'static str {
    match err {
        OptionA2Error::IntegrityMismatch(_) => ERR_UPD_VERIFY,
        OptionA2Error::InvalidInput(msg) | OptionA2Error::Io(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("cpio")
                || lower.contains("zstd")
                || lower.contains("initramfs")
                || lower.contains("rootfs")
            {
                ERR_UPD_EXTRACT
            } else {
                ERR_UPD_STAGE
            }
        }
        OptionA2Error::SafetyInterlock(msg) => {
            if msg.to_ascii_lowercase().contains("mzb1") {
                ERR_UPD_MZB1
            } else {
                ERR_UPD_STAGE
            }
        }
        OptionA2Error::ForbiddenTarget(_) => ERR_UPD_STAGE,
        OptionA2Error::IbcReadBugRisk(_) => ERR_UPD_VERIFY,
    }
}

fn sanitize_single_line(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for ch in raw.chars() {
        let mapped = if ch == '\t' || ch == '\r' || ch == '\n' || ch.is_control() || ch == '\u{7f}'
        {
            ' '
        } else {
            ch
        };
        if out.len() + mapped.len_utf8() > max_bytes {
            break;
        }
        out.push(mapped);
    }
    out.trim().to_string()
}

/// Format a bounded (`<= 4 KiB`, valid UTF-8) Stage 2 error report combining Stage 1/2 versions,
/// structured error code, concrete error message, and up to the newest 20 RAM diag ring lines.
pub fn format_last_boot_error(
    stage1_version: Option<&str>,
    stage2_version: &str,
    code: &str,
    detail: &str,
    ring_tail: &[String],
) -> Vec<u8> {
    let s1 = sanitize_single_line(stage1_version.unwrap_or("unknown"), 64);
    let s2 = sanitize_single_line(stage2_version, 64);
    let clean_code = sanitize_single_line(code, 32);
    let clean_detail = sanitize_single_line(detail, 512);
    let mut out = format!(
        "stage1_version={s1}\nstage2_version={s2}\nerror_code={clean_code}\nerror_detail={clean_detail}\n--- diag_tail ---\n"
    );
    if out.len() >= MAX_LAST_BOOT_ERROR_BYTES {
        let mut end = MAX_LAST_BOOT_ERROR_BYTES.saturating_sub(1);
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('\n');
        return out.into_bytes();
    }

    let tail_slice = if ring_tail.len() > MAX_LAST_BOOT_ERROR_RING_LINES {
        &ring_tail[ring_tail.len() - MAX_LAST_BOOT_ERROR_RING_LINES..]
    } else {
        ring_tail
    };
    let budget = MAX_LAST_BOOT_ERROR_BYTES - out.len();
    let mut selected: Vec<String> = Vec::with_capacity(tail_slice.len());
    let mut used = 0usize;
    for raw_line in tail_slice.iter().rev() {
        let clean = sanitize_single_line(raw_line, 256);
        if clean.is_empty() {
            continue;
        }
        let line_bytes = clean.len() + 1;
        if used + line_bytes > budget {
            break;
        }
        used += line_bytes;
        selected.push(clean);
    }
    for line in selected.into_iter().rev() {
        out.push_str(&line);
        out.push('\n');
    }
    out.into_bytes()
}

fn ensure_real_dir_nofollow(path: &Path, create_if_missing: bool) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.file_type().is_dir() {
                return Err(format!(
                    "refusing symlink or non-directory {}",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create_if_missing => {
            fs::create_dir(path).map_err(|ce| format!("mkdir {}: {ce}", path.display()))
        }
        Err(e) => Err(format!("lstat {}: {e}", path.display())),
    }
}

fn fsync_dir_nofollow(dir: &Path) -> Result<(), String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(dir)
        .map_err(|e| format!("open dir {} for fsync: {e}", dir.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync dir {}: {e}", dir.display()))
}

/// Atomically persist `payload` (`<= 4 KiB`) to `<data_root>/mzd-boot/persist/mzd/last-boot-error.txt`
/// using `O_NOFOLLOW`, `fsync`, atomic rename, and parent-dir `fsync`.
///
/// Requires `<data_root>/mzd-boot` to already exist as a real non-symlink directory so Stage 2
/// never writes into an unmounted `/tmp/mzd-data` directory on a Bone-Stock car.
pub fn persist_last_boot_error_atomic(data_root: &Path, payload: &[u8]) -> Result<PathBuf, String> {
    if payload.len() > MAX_LAST_BOOT_ERROR_BYTES {
        return Err(format!(
            "last-boot-error payload {} exceeds {MAX_LAST_BOOT_ERROR_BYTES} bytes",
            payload.len()
        ));
    }
    ensure_real_dir_nofollow(data_root, false)?;
    let mzd_boot_dir = data_root.join("mzd-boot");
    ensure_real_dir_nofollow(&mzd_boot_dir, false)?;
    let persist_dir = mzd_boot_dir.join("persist");
    ensure_real_dir_nofollow(&persist_dir, true)?;
    let mzd_dir = persist_dir.join("mzd");
    ensure_real_dir_nofollow(&mzd_dir, true)?;

    let dst = mzd_dir.join("last-boot-error.txt");
    if let Ok(m) = fs::symlink_metadata(&dst)
        && (m.file_type().is_symlink() || !m.file_type().is_file())
    {
        return Err(format!("refusing symlink or non-regular {}", dst.display()));
    }
    let tmp = mzd_dir.join(format!(".last-boot-error.tmp.{}", std::process::id()));
    if let Ok(m) = fs::symlink_metadata(&tmp)
        && (m.file_type().is_symlink() || m.file_type().is_dir())
    {
        return Err(format!("refusing symlink or directory {}", tmp.display()));
    }
    let _ = fs::remove_file(&tmp);

    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(&tmp)
        .map_err(|e| format!("create {}: {e}", tmp.display()))?;
    if let Err(e) = f.write_all(payload).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("write/sync {}: {e}", tmp.display()));
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp, &dst) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        ));
    }
    fsync_dir_nofollow(&mzd_dir)?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mzd-err-report-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn format_last_boot_error_bounds_size_and_keeps_newest_ring_lines() {
        let lines: Vec<String> = (0..40)
            .map(|i| format!("[  {i:2}.000s] LINE_{i:02}_PAYLOAD_{}", "X".repeat(160)))
            .collect();
        let bytes = format_last_boot_error(
            Some("0.4.9"),
            "v0.4.9",
            ERR_UPD_ROOTFS,
            "bundle initramfs is gzip\nnot zstd",
            &lines,
        );
        assert!(bytes.len() <= MAX_LAST_BOOT_ERROR_BYTES);
        let text = std::str::from_utf8(&bytes).expect("valid UTF-8");
        assert!(text.contains("stage1_version=0.4.9\n"));
        assert!(text.contains("stage2_version=v0.4.9\n"));
        assert!(text.contains("error_code=E-UPD-ROOTFS\n"));
        assert!(text.contains("error_detail=bundle initramfs is gzip not zstd\n"));
        assert!(text.contains("LINE_39_PAYLOAD"));
        assert!(!text.contains("LINE_00_PAYLOAD"));
    }

    #[test]
    fn persist_last_boot_error_requires_mzd_boot_and_refuses_symlinks() {
        let tmp = temp_dir("persist");
        let payload = format_last_boot_error(Some("0.4.9"), "v0.4.9", ERR_UPD_P3RW, "err", &[]);

        // Missing mzd-boot/ dir must fail closed (never write to unmounted /tmp/mzd-data).
        assert!(persist_last_boot_error_atomic(&tmp, &payload).is_err());

        fs::create_dir_all(tmp.join("mzd-boot")).unwrap();
        let dst = persist_last_boot_error_atomic(&tmp, &payload).unwrap();
        assert_eq!(dst, tmp.join(LAST_BOOT_ERROR_REL_PATH));
        assert_eq!(fs::read(&dst).unwrap(), payload);

        // Symlinked target file must be refused without touching outside file.
        let outside = tmp.join("outside.txt");
        fs::write(&outside, b"keep").unwrap();
        fs::remove_file(&dst).unwrap();
        symlink(&outside, &dst).unwrap();
        assert!(persist_last_boot_error_atomic(&tmp, &payload).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");

        // Symlinked persist directory must also be refused.
        let tmp2 = temp_dir("symdir");
        fs::create_dir_all(tmp2.join("mzd-boot")).unwrap();
        let decoy_dir = tmp2.join("decoy");
        fs::create_dir_all(&decoy_dir).unwrap();
        symlink(&decoy_dir, tmp2.join("mzd-boot/persist")).unwrap();
        assert!(persist_last_boot_error_atomic(&tmp2, &payload).is_err());

        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&tmp2);
    }
}
