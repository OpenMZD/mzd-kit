// SPDX-License-Identifier: GPL-3.0-or-later
//! Safe USB bundle auxiliary asset readers (`boot/install-tips.txt` and Bone-Stock
//! `MZD_RECOVERY/stock-ffx00.bin` fallback staging).

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use super::jobs::KeepaliveWorkerToken;

/// Maximum OS-sourced first-time install tips loaded from `boot/install-tips.txt`.
pub const MAX_INSTALL_TIPS: usize = 8;
/// Maximum byte length of each printable-ASCII OS-sourced install tip (`INTER_REG_22` 736 px cap).
pub const MAX_INSTALL_TIP_BYTES: usize = 72;
/// Maximum byte length of `install-tips.txt` (bounded read cap).
pub const MAX_INSTALL_TIPS_FILE_BYTES: u64 = 4096;

/// Maximum valid Stock 3.0.35 `0..=7,783` snapshot size (`3,985,408 B` <= `4 MiB`).
const MAX_USB_STOCK_TOOB_BYTES: u64 = 4 * 1024 * 1024;

enum TipsCandidate {
    NotFound,
    Rejected,
    Ready(PathBuf, std::fs::File),
}

fn open_regular_tips_file(bundle_dir: &Path, rel: &str) -> TipsCandidate {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    // Also reject symlinked intermediate `boot` directory!
    if rel.contains('/') {
        let boot_dir = bundle_dir.join("boot");
        match std::fs::symlink_metadata(&boot_dir) {
            Ok(m) if m.file_type().is_symlink() || !m.file_type().is_dir() => {
                eprintln!(
                    "MZD_BOOT_INSTALL_TIPS_WARN: refusing symlink/non-dir {}",
                    boot_dir.display()
                );
                return TipsCandidate::Rejected;
            }
            Err(_) => return TipsCandidate::NotFound,
            Ok(_) => {}
        }
    }
    let path = bundle_dir.join(rel);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return TipsCandidate::NotFound,
        Err(e) => {
            eprintln!("MZD_BOOT_INSTALL_TIPS_WARN: lstat {}: {e}", path.display());
            return TipsCandidate::Rejected;
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        eprintln!(
            "MZD_BOOT_INSTALL_TIPS_WARN: refusing symlink/non-regular {}",
            path.display()
        );
        return TipsCandidate::Rejected;
    }
    if meta.len() > MAX_INSTALL_TIPS_FILE_BYTES {
        eprintln!(
            "MZD_BOOT_INSTALL_TIPS_WARN: {} exceeds {} bytes ({} bytes); ignoring",
            path.display(),
            MAX_INSTALL_TIPS_FILE_BYTES,
            meta.len()
        );
        return TipsCandidate::Rejected;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    {
        #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
        const OPEN_NOFOLLOW: i32 = 0o100000;
        #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
        const OPEN_NOFOLLOW: i32 = 0o400000;
        const OPEN_CLOEXEC: i32 = 0o2000000;
        opts.custom_flags(OPEN_NOFOLLOW | OPEN_CLOEXEC);
    }
    #[cfg(target_os = "macos")]
    {
        const OPEN_NOFOLLOW: i32 = 0x0100;
        const OPEN_CLOEXEC: i32 = 0x0100_0000;
        opts.custom_flags(OPEN_NOFOLLOW | OPEN_CLOEXEC);
    }
    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("MZD_BOOT_INSTALL_TIPS_WARN: open {}: {e}", path.display());
            return TipsCandidate::Rejected;
        }
    };
    if !file.metadata().is_ok_and(|m| m.file_type().is_file()) {
        eprintln!(
            "MZD_BOOT_INSTALL_TIPS_WARN: {} is not a regular file after open; ignoring",
            path.display()
        );
        return TipsCandidate::Rejected;
    }
    TipsCandidate::Ready(path, file)
}

fn parse_install_tips_text(path: &Path, text: &str) -> Vec<String> {
    let mut tips = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if tips.len() >= MAX_INSTALL_TIPS {
            eprintln!(
                "MZD_BOOT_INSTALL_TIPS_WARN: {} has > {} tips; truncating",
                path.display(),
                MAX_INSTALL_TIPS
            );
            break;
        }
        if trimmed.len() > MAX_INSTALL_TIP_BYTES
            || !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b))
        {
            eprintln!(
                "MZD_BOOT_INSTALL_TIPS_WARN: {}:{} invalid printable-ASCII/length tip; skipping",
                path.display(),
                idx + 1
            );
            continue;
        }
        tips.push(trimmed.to_string());
    }
    tips
}

/// Load optional OS-sourced first-time install tips from `<bundle_dir>/boot/install-tips.txt` (or
/// fallback `<bundle_dir>/install-tips.txt`). Strictly rejects symlinks / non-regular files,
/// enforces a 4 KiB bounded read, trims each line, skips blank lines, rejects non-printable-ASCII
/// lines loudly, and caps at 8 lines × 72 bytes. Returns an empty `Vec` when omitted.
pub fn load_optional_install_tips(bundle_dir: &Path) -> Vec<String> {
    for rel in ["boot/install-tips.txt", "install-tips.txt"] {
        let (path, file) = match open_regular_tips_file(bundle_dir, rel) {
            TipsCandidate::NotFound => continue,
            TipsCandidate::Rejected => return Vec::new(),
            TipsCandidate::Ready(p, f) => (p, f),
        };
        let mut raw = Vec::new();
        if let Err(e) = file
            .take(MAX_INSTALL_TIPS_FILE_BYTES + 1)
            .read_to_end(&mut raw)
        {
            eprintln!("MZD_BOOT_INSTALL_TIPS_WARN: read {}: {e}", path.display());
            return Vec::new();
        }
        if (raw.len() as u64) > MAX_INSTALL_TIPS_FILE_BYTES {
            eprintln!(
                "MZD_BOOT_INSTALL_TIPS_WARN: {} grew past {} bytes during read; ignoring",
                path.display(),
                MAX_INSTALL_TIPS_FILE_BYTES
            );
            return Vec::new();
        }
        let text = match std::str::from_utf8(&raw) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "MZD_BOOT_INSTALL_TIPS_WARN: {} invalid UTF-8: {e}",
                    path.display()
                );
                return Vec::new();
            }
        };
        return parse_install_tips_text(&path, text);
    }
    Vec::new()
}

fn read_validated_usb_stock_toob(bundle_dir: &Path) -> Option<Vec<u8>> {
    let rec_dir = bundle_dir.join("MZD_RECOVERY");
    let rec_meta = match std::fs::symlink_metadata(&rec_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: stat {}: {e}",
                rec_dir.display()
            );
            return None;
        }
    };
    if rec_meta.file_type().is_symlink() || !rec_meta.file_type().is_dir() {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting non-dir/symlink {}",
            rec_dir.display()
        );
        return None;
    }
    let src = rec_dir.join("stock-ffx00.bin");
    let src_meta = match std::fs::symlink_metadata(&src) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: stat {}: {e}", src.display());
            return None;
        }
    };
    if src_meta.file_type().is_symlink()
        || !src_meta.file_type().is_file()
        || src_meta.len() < 512
        || src_meta.len() > MAX_USB_STOCK_TOOB_BYTES
    {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: invalid source {} (symlink={}, file={}, len={})",
            src.display(),
            src_meta.file_type().is_symlink(),
            src_meta.file_type().is_file(),
            src_meta.len()
        );
        return None;
    }
    let bytes = match std::fs::read(&src) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: read {}: {e}", src.display());
            return None;
        }
    };
    if bytes.len() < 512 || bytes.len() as u64 > MAX_USB_STOCK_TOOB_BYTES || &bytes[..4] != b"TOOB"
    {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: invalid TOOB header/len ({} B) in {}",
            bytes.len(),
            src.display()
        );
        return None;
    }
    Some(bytes)
}

fn write_atomic_stock_toob(dst: &Path, bytes: &[u8]) -> Option<PathBuf> {
    if let Some(parent) = dst.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(pm) => {
                if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
                    eprintln!(
                        "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting dst parent {}",
                        parent.display()
                    );
                    return None;
                }
            }
            Err(_) => {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    eprintln!(
                        "MZD_BOOT_STOCK_FALLBACK_SKIP: mkdir {}: {e}",
                        parent.display()
                    );
                    return None;
                }
            }
        }
    }
    if let Ok(dm) = std::fs::symlink_metadata(dst) {
        if dm.file_type().is_symlink() {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: rejecting symlink dst {}",
                dst.display()
            );
            return None;
        }
    }
    let tmp = dst.with_extension(format!("tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        let mut f = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) => {
                eprintln!(
                    "MZD_BOOT_STOCK_FALLBACK_SKIP: create {}: {e}",
                    tmp.display()
                );
                return None;
            }
        };
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            eprintln!(
                "MZD_BOOT_STOCK_FALLBACK_SKIP: write/sync {}: {e}",
                tmp.display()
            );
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444)) {
            eprintln!("MZD_BOOT_STOCK_FALLBACK_SKIP: chmod {}: {e}", tmp.display());
        }
    }
    if let Err(e) = std::fs::rename(&tmp, dst) {
        eprintln!(
            "MZD_BOOT_STOCK_FALLBACK_SKIP: rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        );
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(dst.to_path_buf())
}

/// Best-effort fail-closed copy of a Bone-Stock USB handoff snapshot
/// (`<usb_bundle_dir>/MZD_RECOVERY/stock-ffx00.bin`) into a RAM destination (e.g.
/// `/run/mzd-boot/ffx00-stock.bin`) when no on-board `/lib/stock/ffx00-stock.bin` exists yet.
/// Rejects symlinks, invalid sizes, and non-`TOOB` payloads (logging loudly when a present
/// snapshot is rejected or fails I/O).
pub fn stage_usb_stock_toob_fallback(bundle_dir: &Path, dst: &Path) -> Option<PathBuf> {
    let bytes = read_validated_usb_stock_toob(bundle_dir)?;
    write_atomic_stock_toob(dst, &bytes)
}

#[cfg(target_os = "linux")]
pub(super) fn stage_usb_stock_toob_fallback_blocking(
    _worker: KeepaliveWorkerToken,
    bundle_dir: &Path,
    dst: &Path,
) -> Option<PathBuf> {
    stage_usb_stock_toob_fallback(bundle_dir, dst)
}
