// SPDX-License-Identifier: GPL-3.0-or-later
//! Fail-closed USB Stage 2 PID-1 self-upgrade (`execve`) validation and RAM staging.

use crate::OptionA2Error;
use crate::sha256::Digest;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// CLI sentinel flag passed when Stage 2 PID 1 `execve`s into a verified USB `mzd-boot`.
pub const USB_REEXEC_FLAG: &str = "--usb-reexec";
/// RAM sentinel created strictly before PID-1 `execve` to guarantee at most one re-exec per boot.
pub const USB_REEXEC_SENTINEL_PATH: &str = "/run/mzd-boot-reexeced";
/// RAM staging path (`0700`) for the verified USB `mzd-boot` ELF extracted from `stage2-overlay`.
pub const USB_REEXEC_STAGED_BIN_PATH: &str = "/tmp/mzd-boot-usb-exec";
/// Hard maximum executable size accepted for USB Stage 2 PID-1 self-upgrade (`8 MiB`).
pub const USB_REEXEC_MAX_BIN_BYTES: usize = 8 * 1024 * 1024;
/// Hard maximum uncompressed CPIO size accepted when extracting `/mzd-boot` (`16 MiB`).
pub const USB_REEXEC_MAX_OVERLAY_UNCOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
/// Hard maximum compressed `stage2-overlay.cpio[.gz]` size (`12 MiB`, matching `mzd-boot-kexec`).
const USB_REEXEC_MAX_OVERLAY_COMPRESSED_BYTES: u64 = 12 * 1024 * 1024;

/// Return `true` iff this PID-1 boot has already executed a verified USB self-upgrade (either
/// `--usb-reexec` is present in `args` or the RAM sentinel file exists). Fails closed on any
/// sentinel inode type (even a symlink/dir) so a re-exec loop is impossible.
pub fn is_usb_reexec_active(args: &[String], sentinel_path: &Path) -> bool {
    args.iter().any(|a| a == USB_REEXEC_FLAG) || std::fs::symlink_metadata(sentinel_path).is_ok()
}

/// Build the `argv` vector passed to `execve` for a verified USB Stage 2 PID-1 self-upgrade:
/// guarantees `argv[0]` triggers [`super::should_auto_run_pid1`] (`"/mzd-boot"` or preserved
/// `mzd-boot`/`gl-flash-helper`) and includes [`USB_REEXEC_FLAG`] exactly once.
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
            "USB mzd-boot ELF size {} out of bounds (52..={USB_REEXEC_MAX_BIN_BYTES})",
            bytes.len()
        )));
    }
    if &bytes[0..4] != b"\x7fELF" || bytes[4] != 1 || bytes[5] != 1 || bytes[6] != 1 {
        return Err(OptionA2Error::InvalidInput(
            "USB mzd-boot missing ELF32 little-endian v1 header".to_string(),
        ));
    }
    let e_type = u16::from_le_bytes([bytes[16], bytes[17]]);
    if e_type != 2 && e_type != 3 {
        return Err(OptionA2Error::InvalidInput(format!(
            "USB mzd-boot unexpected ELF e_type {e_type} (expected ET_EXEC=2 or ET_DYN=3)"
        )));
    }
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    if e_machine != 40 {
        return Err(OptionA2Error::InvalidInput(format!(
            "USB mzd-boot unexpected ELF e_machine {e_machine} (expected EM_ARM=40)"
        )));
    }
    let e_phoff = u32::from_le_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]) as usize;
    let e_phentsize = u16::from_le_bytes([bytes[42], bytes[43]]) as usize;
    let e_phnum = u16::from_le_bytes([bytes[44], bytes[45]]) as usize;
    if e_phoff == 0 || e_phentsize < 32 || e_phnum == 0 || e_phnum > 64 {
        return Err(OptionA2Error::InvalidInput(format!(
            "USB mzd-boot invalid ELF program header table (phoff={e_phoff}, phentsize={e_phentsize}, phnum={e_phnum})"
        )));
    }
    let ph_table_end = e_phnum
        .checked_mul(e_phentsize)
        .and_then(|sz| e_phoff.checked_add(sz))
        .ok_or_else(|| {
            OptionA2Error::InvalidInput("USB mzd-boot ELF program header overflow".to_string())
        })?;
    if ph_table_end > bytes.len() {
        return Err(OptionA2Error::InvalidInput(
            "USB mzd-boot ELF program header table truncated".to_string(),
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
                "refusing USB mzd-boot ELF with PT_INTERP program header (phdr[{idx}]); static ARMv7 musl required for PID 1"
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
                OptionA2Error::InvalidInput("USB mzd-boot ELF PT_LOAD overflow".to_string())
            })?;
            if seg_end > bytes.len() {
                return Err(OptionA2Error::InvalidInput(
                    "USB mzd-boot ELF PT_LOAD segment extends past EOF".to_string(),
                ));
            }
            if p_filesz > 0 {
                has_load = true;
            }
        }
    }
    if !has_load {
        return Err(OptionA2Error::InvalidInput(
            "USB mzd-boot ELF contains no non-empty PT_LOAD segment".to_string(),
        ));
    }
    Ok(())
}

/// Cross-check an artifact's verified SHA-256 against `SHA256SUMS` (if present in `bundle_dir`
/// or its parent when `bundle_dir` is `.../boot`), refusing symlinks or digest mismatches.
fn cross_check_sha256sums_entry(
    bundle_dir: &Path,
    rel_path: &Path,
    expected_hex: &str,
) -> Result<(), OptionA2Error> {
    let rel_str = rel_path.to_string_lossy();
    let rel_norm = rel_str.trim_start_matches("./");
    let mut candidates = vec![(bundle_dir.join("SHA256SUMS"), vec![rel_norm.to_string()])];
    if bundle_dir.file_name().and_then(|n| n.to_str()) == Some("boot")
        && let Some(parent) = bundle_dir.parent()
    {
        candidates.push((
            parent.join("SHA256SUMS"),
            vec![format!("boot/{rel_norm}"), rel_norm.to_string()],
        ));
    }

    for (sums_path, wanted_names) in candidates {
        let meta = match std::fs::symlink_metadata(&sums_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(OptionA2Error::Io(format!(
                    "lstat {}: {e}",
                    sums_path.display()
                )));
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(OptionA2Error::InvalidInput(format!(
                "refusing non-regular or symlink {}",
                sums_path.display()
            )));
        }
        let raw = crate::read_bounded_regular(&sums_path, 64 * 1024)?;
        let txt = std::str::from_utf8(&raw).map_err(|_| {
            OptionA2Error::InvalidInput(format!("{} is not valid UTF-8", sums_path.display()))
        })?;
        for line in txt.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let (Some(hex), Some(rest)) = (parts.next(), parts.next()) else {
                continue;
            };
            let name = rest.trim().trim_start_matches('*').trim_start_matches("./");
            if wanted_names.iter().any(|w| w == name) {
                let parsed = Digest::from_hex(hex).map_err(|e| {
                    OptionA2Error::InvalidInput(format!(
                        "invalid SHA256SUMS digest for `{name}`: {e}"
                    ))
                })?;
                if parsed.to_string() != expected_hex.to_ascii_lowercase() {
                    return Err(OptionA2Error::IntegrityMismatch(format!(
                        "SHA256SUMS mismatch for `{name}`: manifest={expected_hex}, SHA256SUMS={parsed}"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Decision returned by [`stage_verified_usb_mzd_boot_for_reexec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsbReexecDecision {
    /// `--usb-reexec` flag or RAM sentinel is already active (guaranteed zero re-exec loop).
    AlreadyReexeced,
    /// Verified bundle does not include a `stage2_overlay` payload.
    NotApplicable { reason: String },
    /// Verified USB `/mzd-boot` is bit-exact identical to the currently running binary.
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
            "staged USB mzd-boot readback SHA-256 mismatch (expected {expected_sha}, got {actual_sha})"
        )));
    }
    Ok(())
}

/// Full fail-closed USB Stage 2 self-upgrade verification and staging pipeline:
/// 1. Loop-guard check (`--usb-reexec` or sentinel file -> [`UsbReexecDecision::AlreadyReexeced`]).
/// 2. Full `verify_os_bundle(bundle_dir)` (`cmu-boot.toml` + `SHA256SUMS` cross-check + all
///    hashes) before reading `stage2-overlay.cpio[.gz]`.
/// 3. Re-reads `stage2-overlay.cpio[.gz]` (`O_NOFOLLOW`, re-verified SHA-256 against TOCTOU),
///    extracts regular member `/mzd-boot` via pure-Rust gzip + SVR4 CPIO, and validates static
///    ARM32 ELF32 (`EM_ARM`, `PT_INTERP == None`, `<= 8 MiB`).
/// 4. Compares SHA-256 against `self_exe_path`: identical -> [`UsbReexecDecision::UpToDate`];
///    different -> atomically stages `0700` to `staged_bin_path` with readback verification and
///    returns [`UsbReexecDecision::ReadyToExec`].
pub fn stage_verified_usb_mzd_boot_for_reexec(
    bundle_dir: &Path,
    self_exe_path: &Path,
    staged_bin_path: &Path,
    sentinel_path: &Path,
    argv: &[String],
) -> Result<UsbReexecDecision, OptionA2Error> {
    if is_usb_reexec_active(argv, sentinel_path) {
        return Ok(UsbReexecDecision::AlreadyReexeced);
    }

    let rep = mzd_boot_menu::mzd_boot_kexec::kexec::verify_os_bundle(bundle_dir)
        .map_err(|e| OptionA2Error::IntegrityMismatch(format!("verify_os_bundle failed: {e}")))?;
    let (Some(ov_rel), Some(ov_expected_sha)) = (
        rep.stage2_overlay_path.as_deref(),
        rep.stage2_overlay_sha256.as_deref(),
    ) else {
        return Ok(UsbReexecDecision::NotApplicable {
            reason: "bundle omits stage2_overlay".to_string(),
        });
    };

    cross_check_sha256sums_entry(bundle_dir, ov_rel, ov_expected_sha)?;

    let ov_path = bundle_dir.join(ov_rel);
    let ov_bytes = crate::read_bounded_regular(&ov_path, USB_REEXEC_MAX_OVERLAY_COMPRESSED_BYTES)?;
    let ov_actual_sha = crate::sha256::Sha256::hash_bytes(&ov_bytes).to_string();
    if ov_actual_sha != ov_expected_sha.to_ascii_lowercase() {
        return Err(OptionA2Error::IntegrityMismatch(format!(
            "stage2_overlay TOCTOU SHA-256 mismatch (expected {ov_expected_sha}, got {ov_actual_sha})"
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
