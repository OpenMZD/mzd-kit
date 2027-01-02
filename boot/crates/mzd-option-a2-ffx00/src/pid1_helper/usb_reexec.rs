// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed `.mzd` Boot Menu / Recovery PID-1 self-upgrade (`execve`) validation and RAM staging.

use crate::OptionA2Error;
use crate::sha256::Digest;
use mzd_boot_menu::mzd_boot_kexec::kexec::MzdBundleReader;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// CLI sentinel flag passed when Recovery PID 1 `execve`s into a verified `.mzd` `mzd-boot`.
pub const USB_REEXEC_FLAG: &str = "--usb-reexec";
/// RAM sentinel created strictly before PID-1 `execve` to guarantee at most one re-exec per boot.
pub const USB_REEXEC_SENTINEL_PATH: &str = "/run/mzd-boot-reexeced";
/// RAM staging path (`0700`) for the verified `mzd-boot` ELF extracted from `boot/recovery.cpio.*`.
pub const USB_REEXEC_STAGED_BIN_PATH: &str = "/tmp/mzd-boot-usb-exec";
/// Hard maximum executable size accepted for PID-1 self-upgrade (`8 MiB`).
pub const USB_REEXEC_MAX_BIN_BYTES: usize = 8 * 1024 * 1024;
/// Hard maximum uncompressed CPIO size accepted when extracting `/mzd-boot` (`16 MiB`).
pub const USB_REEXEC_MAX_OVERLAY_UNCOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
/// Hard maximum compressed `boot/recovery.cpio.*` size (`12 MiB`, matching `mzd-boot-kexec`).
const USB_REEXEC_MAX_OVERLAY_COMPRESSED_BYTES: u64 = 12 * 1024 * 1024;

/// Return `true` iff this PID-1 boot has already executed a verified self-upgrade (either
/// `--usb-reexec` is present in `args` or the RAM sentinel file exists). Fails closed on any
/// sentinel inode type (even a symlink/dir) so a re-exec loop is impossible.
pub fn is_usb_reexec_active(args: &[String], sentinel_path: &Path) -> bool {
    args.iter().any(|a| a == USB_REEXEC_FLAG) || std::fs::symlink_metadata(sentinel_path).is_ok()
}

/// Build the `argv` vector passed to `execve` for a verified PID-1 self-upgrade: guarantees
/// `argv[0]` triggers [`super::should_auto_run_pid1`] and includes [`USB_REEXEC_FLAG`] once.
pub fn build_usb_reexec_argv(orig_args: &[String]) -> Vec<String> {
    let argv0 = orig_args
        .first()
        .filter(|a0| {
            matches!(
                Path::new(a0).file_name().and_then(|s| s.to_str()),
                Some("mzd-boot" | "gl-flash-helper")
            )
        })
        .cloned()
        .unwrap_or_else(|| "/mzd-boot".to_string());
    let mut out = Vec::with_capacity(orig_args.len() + 2);
    out.push(argv0);
    out.push(USB_REEXEC_FLAG.to_string());
    for arg in orig_args.iter().skip(1) {
        if !arg.is_empty() && arg != USB_REEXEC_FLAG {
            out.push(arg.clone());
        }
    }
    out
}

/// Strictly validate that `bytes` is a non-empty, bounded (`<= 8 MiB`), statically linked
/// 32-bit little-endian ARM ELF executable (`ET_EXEC`/`ET_DYN`, `EM_ARM`, valid `PT_LOAD`,
/// zero `PT_INTERP`) safe to `execve` directly as Stock `3.0.35` PID 1.
pub fn validate_stage2_arm32_static_elf(bytes: &[u8]) -> Result<(), OptionA2Error> {
    if bytes.len() < 52 || bytes.len() > USB_REEXEC_MAX_BIN_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "mzd-boot ELF size {} out of bounds (52..={USB_REEXEC_MAX_BIN_BYTES})",
            bytes.len()
        )));
    }
    if &bytes[0..4] != b"\x7fELF" || bytes[4] != 1 || bytes[5] != 1 || bytes[6] != 1 {
        return Err(OptionA2Error::InvalidInput(
            "mzd-boot missing ELF32 little-endian v1 header".to_string(),
        ));
    }
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    if e_type != 2 && e_type != 3 {
        return Err(OptionA2Error::InvalidInput(format!(
            "mzd-boot unexpected ELF e_type {e_type} (expected ET_EXEC=2 or ET_DYN=3)"
        )));
    }
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    if e_machine != 40 {
        return Err(OptionA2Error::InvalidInput(format!(
            "mzd-boot unexpected ELF e_machine {e_machine} (expected EM_ARM=40)"
        )));
    }
    let e_phoff = u32::from_le_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]) as usize;
    let e_phentsize = u16::from_le_bytes([bytes[42], bytes[43]]) as usize;
    let e_phnum = u16::from_le_bytes([bytes[44], bytes[45]]) as usize;
    if e_phoff == 0 || e_phentsize < 32 || e_phnum == 0 || e_phnum > 64 {
        return Err(OptionA2Error::InvalidInput(format!(
            "mzd-boot invalid ELF program header table (phoff={e_phoff}, phentsize={e_phentsize}, phnum={e_phnum})"
        )));
    }
    let ph_table_end = e_phnum
        .checked_mul(e_phentsize)
        .and_then(|sz| e_phoff.checked_add(sz))
        .ok_or_else(|| {
            OptionA2Error::InvalidInput("mzd-boot ELF program header overflow".to_string())
        })?;
    if ph_table_end > bytes.len() {
        return Err(OptionA2Error::InvalidInput(
            "mzd-boot ELF program header table truncated".to_string(),
        ));
    }
    const PT_LOAD: u32 = 1;
    const PT_INTERP: u32 = 3;
    let mut has_load = false;
    for idx in 0..e_phnum {
        let off = e_phoff + idx * e_phentsize;
        let p_type =
            u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        if p_type == PT_INTERP {
            return Err(OptionA2Error::InvalidInput(format!(
                "refusing mzd-boot ELF with PT_INTERP program header (phdr[{idx}]); static ARMv7 musl required for PID 1"
            )));
        }
        if p_type == PT_LOAD {
            let p_offset = u32::from_le_bytes([
                bytes[off + 4],
                bytes[off + 5],
                bytes[off + 6],
                bytes[off + 7],
            ]) as usize;
            let p_filesz = u32::from_le_bytes([
                bytes[off + 16],
                bytes[off + 17],
                bytes[off + 18],
                bytes[off + 19],
            ]) as usize;
            let seg_end = p_offset.checked_add(p_filesz).ok_or_else(|| {
                OptionA2Error::InvalidInput("mzd-boot ELF PT_LOAD overflow".to_string())
            })?;
            if seg_end > bytes.len() {
                return Err(OptionA2Error::InvalidInput(
                    "mzd-boot ELF PT_LOAD segment extends past EOF".to_string(),
                ));
            }
            if p_filesz > 0 {
                has_load = true;
            }
        }
    }
    if !has_load {
        return Err(OptionA2Error::InvalidInput(
            "mzd-boot ELF contains no non-empty PT_LOAD segment".to_string(),
        ));
    }
    Ok(())
}

/// Decision returned by [`stage_verified_mzd_overlay_for_reexec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbReexecDecision {
    /// `--usb-reexec` flag or RAM sentinel is already active (guaranteed zero re-exec loop).
    AlreadyReexeced,
    /// Verified `.mzd` bundle does not include a `boot/recovery.cpio.*` image.
    NotApplicable { reason: String },
    /// Verified bundled `/mzd-boot` is bit-exact identical to the currently running binary.
    UpToDate { sha256: Digest },
    /// Verified, newer/different static ARM32 `/mzd-boot` staged at `staged_path` (`0700`) and
    /// SHA-256 readback verified; ready for in-place PID-1 `execve`.
    ReadyToExec {
        staged_path: PathBuf,
        old_sha256: Digest,
        new_sha256: Digest,
        size_bytes: usize,
    },
}

/// Read the currently running binary from `self_exe_path` (e.g. `/proc/self/exe`, which is a
/// kernel magic symlink on Linux, so we open directly and validate `fstat().is_file()` + bound).
fn read_self_exe_bounded(self_exe_path: &Path, max_bytes: usize) -> Result<Vec<u8>, OptionA2Error> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_cloexec())
        .open(self_exe_path)
        .map_err(|e| {
            OptionA2Error::Io(format!("open self exe {}: {e}", self_exe_path.display()))
        })?;
    let meta = f.metadata().map_err(|e| {
        OptionA2Error::Io(format!("fstat self exe {}: {e}", self_exe_path.display()))
    })?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > max_bytes as u64 {
        return Err(OptionA2Error::InvalidInput(format!(
            "self exe {} invalid regular size {} (1..={max_bytes})",
            self_exe_path.display(),
            meta.len()
        )));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    f.take((max_bytes as u64) + 1)
        .read_to_end(&mut out)
        .map_err(|e| {
            OptionA2Error::Io(format!("read self exe {}: {e}", self_exe_path.display()))
        })?;
    if out.len() > max_bytes {
        return Err(OptionA2Error::InvalidInput(format!(
            "self exe {} grew beyond {max_bytes} bytes",
            self_exe_path.display()
        )));
    }
    Ok(out)
}

/// Write `bytes` atomically (`O_NOFOLLOW | O_CLOEXEC`, mode `0o700`, rename, SHA-256 readback) to
/// `staged_bin_path`, refusing symlinks or directories at target or temp path.
fn write_staged_usb_exec_atomic(
    staged_bin_path: &Path,
    bytes: &[u8],
    expected_sha: Digest,
) -> Result<(), OptionA2Error> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = staged_bin_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", parent.display())))?;
    }
    if let Ok(m) = std::fs::symlink_metadata(staged_bin_path)
        && (m.file_type().is_symlink() || m.file_type().is_dir())
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink or directory staged exec target {}",
            staged_bin_path.display()
        )));
    }
    let tmp_path = staged_bin_path.with_extension("tmp-exec");
    if let Ok(m) = std::fs::symlink_metadata(&tmp_path)
        && (m.file_type().is_symlink() || m.file_type().is_dir())
    {
        return Err(OptionA2Error::ForbiddenTarget(format!(
            "refusing symlink or directory staged exec temp {}",
            tmp_path.display()
        )));
    }
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o700)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(&tmp_path)
        .map_err(|e| OptionA2Error::Io(format!("create {}: {e}", tmp_path.display())))?;
    if let Err(e) = f.write_all(bytes).and_then(|()| f.flush()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(OptionA2Error::Io(format!(
            "write {}: {e}",
            tmp_path.display()
        )));
    }
    drop(f);
    if let Err(e) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o700)) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(OptionA2Error::Io(format!(
            "chmod 0700 {}: {e}",
            tmp_path.display()
        )));
    }
    if let Err(e) = std::fs::rename(&tmp_path, staged_bin_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(OptionA2Error::Io(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            staged_bin_path.display()
        )));
    }
    let readback = crate::read_bounded_regular(staged_bin_path, (bytes.len() as u64) + 1)?;
    let actual_sha = crate::sha256::Sha256::hash_bytes(&readback);
    if actual_sha != expected_sha {
        let _ = std::fs::remove_file(staged_bin_path);
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "staged mzd-boot readback SHA-256 mismatch (expected {expected_sha}, got {actual_sha})"
        )));
    }
    Ok(())
}

/// Fail-closed PID-1 self-upgrade staging directly from a single-file `.mzd` OS bundle:
/// 1. Loop-guard check (`--usb-reexec` or sentinel file -> [`UsbReexecDecision::AlreadyReexeced`]).
/// 2. Opens `bundle_path` via [`MzdBundleReader`] (`O_NOFOLLOW`, full ZIP CD + `manifest.toml` audit).
/// 3. Verifies `boot/recovery.cpio.*` SHA-256 against both `manifest.toml` and optional prior
///    `expected_overlay_sha256` (closing TOCTOU swaps without re-hashing the 30–64 MiB rootfs!).
/// 4. Extracts `/mzd-boot`, validates static ARM32 ELF32 (`PT_INTERP == None`), compares against
///    `self_exe_path`, and atomically stages (`0700` + readback SHA-256) when different.
pub fn stage_verified_mzd_overlay_for_reexec(
    bundle_path: &Path,
    expected_overlay_sha256: Option<&str>,
    self_exe_path: &Path,
    staged_bin_path: &Path,
    sentinel_path: &Path,
    argv: &[String],
) -> Result<UsbReexecDecision, OptionA2Error> {
    if is_usb_reexec_active(argv, sentinel_path) {
        return Ok(UsbReexecDecision::AlreadyReexeced);
    }

    let mut reader = MzdBundleReader::open(bundle_path)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("open .mzd bundle failed: {e}")))?;
    let manifest = reader.manifest().clone();
    let (Some(ov_rel), Some(manifest_ov_sha)) = (
        manifest.stage2_overlay.as_ref(),
        manifest.sha256.stage2_overlay,
    ) else {
        return Ok(UsbReexecDecision::NotApplicable {
            reason: "OS bundle omits boot/recovery.cpio.*".to_string(),
        });
    };

    if let Some(exp_hex) = expected_overlay_sha256
        && manifest_ov_sha.to_string() != exp_hex.to_ascii_lowercase()
    {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Boot Menu / Recovery TOCTOU manifest SHA-256 mismatch (expected {exp_hex}, got {manifest_ov_sha})"
        )));
    }

    let never_cancel = AtomicBool::new(false);
    let ov_bytes = reader
        .read_entry_bounded(
            ov_rel.as_str(),
            USB_REEXEC_MAX_OVERLAY_COMPRESSED_BYTES,
            &never_cancel,
        )
        .map_err(|e| {
            OptionA2Error::IntegrityMismatch(format!("read `{}` from .mzd failed: {e}", ov_rel))
        })?;
    drop(reader);

    let ov_actual_sha = crate::sha256::Sha256::hash_bytes(&ov_bytes);
    if ov_actual_sha != manifest_ov_sha {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "Boot Menu / Recovery SHA-256 mismatch (expected {manifest_ov_sha}, got {ov_actual_sha})"
        )));
    }

    let new_bin = crate::cpio::extract_stage2_overlay_member(
        &ov_bytes,
        "mzd-boot",
        USB_REEXEC_MAX_OVERLAY_UNCOMPRESSED_BYTES,
    )?;
    validate_stage2_arm32_static_elf(&new_bin)?;

    let new_sha256 = crate::sha256::Sha256::hash_bytes(&new_bin);
    let old_bin = read_self_exe_bounded(self_exe_path, USB_REEXEC_MAX_BIN_BYTES)?;
    let old_sha256 = crate::sha256::Sha256::hash_bytes(&old_bin);
    if new_sha256 == old_sha256 {
        let _ = std::fs::remove_file(staged_bin_path);
        return Ok(UsbReexecDecision::UpToDate { sha256: new_sha256 });
    }

    write_staged_usb_exec_atomic(staged_bin_path, &new_bin, new_sha256)?;
    Ok(UsbReexecDecision::ReadyToExec {
        staged_path: staged_bin_path.to_path_buf(),
        old_sha256,
        new_sha256,
        size_bytes: new_bin.len(),
    })
}
