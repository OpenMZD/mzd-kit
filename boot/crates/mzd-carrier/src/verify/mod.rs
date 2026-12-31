// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming SHA-256 payload verification with `openat(..., O_NOFOLLOW)` containment.
//!
//! Guarantees:
//! - Every payload path in `cmu-boot.toml` is opened step-by-step from an open `boot_dir`
//!   directory descriptor via `openat(O_NOFOLLOW | O_CLOEXEC)` — closing check-then-open
//!   symlink TOCTOU races (100% Linux 3.0.35 compatible; `openat` landed in Linux 2.6.16).
//! - Rejects empty (0-byte) payloads, non-regular files (dirs/FIFOs/devices), and enforces
//!   strict per-payload size caps (`dtb <= 4 MiB`, `kexec_module <= 64 MiB`,
//!   `kernel <= 64 MiB`, `initramfs <= 256 MiB`).
//! - Uses fallible `try_reserve_exact` when loading `kexec_module` into memory so OOM falls
//!   through cleanly to stock Mazda Connect instead of aborting.

mod containment;

pub use containment::{open_contained_file, resolve_contained_file};

use crate::manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, KexecMode, PayloadKind, SafeRelPath,
};
use crate::sha256::{Digest, Sha256};
use crate::stager::{
    MAX_STAGED_JUMP_MODULE_BYTES, MAX_STAGED_PAYLOAD_BYTES, StagedPayloadPlan,
    plan_staged_payload_from_slices,
};
use containment::{hash_reader_with_header, map_staged_preflight_error, validate_staged_preflight};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Maximum decoupled `oc_kexec_jump.ko` size accepted into memory (512 KiB).
pub const MAX_KEXEC_MODULE_BYTES: u64 = MAX_STAGED_JUMP_MODULE_BYTES;
/// Maximum `zImage` kernel size (64 MiB).
pub const MAX_KERNEL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum compiled Device Tree Blob size (4 MiB).
pub const MAX_DTB_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum `initramfs.cpio.gz` / `initramfs.cpio.xz` size (256 MiB).
pub const MAX_INITRAMFS_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum `#38` Stage 1 bare-metal SPL size (256 KiB).
pub const MAX_STAGE1_BIN_BYTES: u64 = 256 * 1024;
/// Maximum `#37` Stock-`3.0.35` Stage 2 overlay size (12 MiB).
pub const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

/// ELF magic (`\x7fELF`) required at offset 0 for `kexec_module` (`oc_kexec.ko`).
pub const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
/// Flattened Device Tree (FDT) big-endian magic (`0xd00dfeed`) required at offset 0 for `dtb`.
pub const FDT_MAGIC: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];
/// ARM Linux `zImage` little-endian magic (`0x016f2818`) at byte offset `0x24` (36..40).
pub const ARM_ZIMAGE_MAGIC_OFFSET: usize = 0x24;
pub const ARM_ZIMAGE_MAGIC_LE: [u8; 4] = [0x18, 0x28, 0x6f, 0x01];
/// Legacy U-Boot `uImage` big-endian magic (`0x27051956`) at offset 0 (also accepted for `kernel`).
pub const UIMAGE_MAGIC_BE: [u8; 4] = [0x27, 0x05, 0x19, 0x56];

/// Validate payload binary header magic (ELF for `kexec_module`, FDT for `dtb`,
/// ARM `zImage`/`uImage` for `kernel`) from the first >= 40 bytes of the file.
pub fn validate_payload_magic(
    kind: PayloadKind,
    rel: &SafeRelPath,
    header: &[u8],
) -> Result<(), VerifyError> {
    let invalid = |expected: &'static str| VerifyError::InvalidMagic {
        kind,
        rel_path: rel.as_str().to_string(),
        expected,
    };
    let has_arm_zimage = || {
        header.len() >= ARM_ZIMAGE_MAGIC_OFFSET + 4
            && header[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] == ARM_ZIMAGE_MAGIC_LE
    };
    match kind {
        PayloadKind::KexecModule => (header.len() >= 4 && header[..4] == ELF_MAGIC)
            .then_some(())
            .ok_or_else(|| invalid("ELF header (\\x7fELF)")),
        PayloadKind::Dtb => (header.len() >= 4 && header[..4] == FDT_MAGIC)
            .then_some(())
            .ok_or_else(|| invalid("FDT DTB magic (0xd00dfeed)")),
        PayloadKind::Kernel => {
            let is_uimage = header.len() >= 4 && header[..4] == UIMAGE_MAGIC_BE;
            (has_arm_zimage() || is_uimage)
                .then_some(())
                .ok_or_else(|| {
                    invalid("ARM zImage magic (0x016f2818 @ 0x24) or uImage magic (0x27051956)")
                })
        }
        PayloadKind::Stage1Bin => has_arm_zimage()
            .then_some(())
            .ok_or_else(|| invalid("Stage 1 ARM zImage header (0x016f2818 @ 0x24)")),
        PayloadKind::Stage2Overlay => {
            let is_gzip = header.len() >= 2 && header[0] == 0x1f && header[1] == 0x8b;
            let is_cpio =
                header.len() >= 6 && (&header[..6] == b"070701" || &header[..6] == b"070702");
            (is_gzip || is_cpio)
                .then_some(())
                .ok_or_else(|| invalid("gzip (1f 8b) or newc CPIO (070701/070702)"))
        }
        PayloadKind::Initramfs | PayloadKind::SlotInitramfs => Ok(()),
    }
}

/// Return the hard safety size cap for a given payload slot.
pub fn max_bytes_for_payload(kind: PayloadKind) -> u64 {
    max_bytes_for_manifest_payload(kind, KexecMode::Staged)
}

/// Return the hard safety size cap for a payload slot under a specific [`KexecMode`].
pub fn max_bytes_for_manifest_payload(kind: PayloadKind, _mode: KexecMode) -> u64 {
    match kind {
        PayloadKind::KexecModule => MAX_STAGED_JUMP_MODULE_BYTES,
        PayloadKind::Kernel => MAX_KERNEL_BYTES,
        PayloadKind::Dtb => MAX_DTB_BYTES,
        PayloadKind::Stage1Bin => MAX_STAGE1_BIN_BYTES,
        PayloadKind::Stage2Overlay => MAX_STAGE2_OVERLAY_BYTES,
        PayloadKind::Initramfs | PayloadKind::SlotInitramfs => MAX_INITRAMFS_BYTES,
    }
}

/// Verified metadata for a single chainload payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPayload {
    pub kind: PayloadKind,
    pub rel_path: SafeRelPath,
    pub resolved_path: PathBuf,
    pub size_bytes: u64,
    pub sha256: Digest,
}

/// Complete integrity verification report for all 4 payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub payloads: Vec<VerifiedPayload>,
    pub total_bytes: u64,
}

/// Failure during payload resolution or SHA-256 verification (always fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    Missing {
        kind: PayloadKind,
        path: PathBuf,
    },
    SymlinkRejected {
        kind: PayloadKind,
        path: PathBuf,
    },
    NotRegularFile {
        kind: PayloadKind,
        path: PathBuf,
    },
    EscapesBootDir {
        kind: PayloadKind,
        path: PathBuf,
    },
    EmptyPayload {
        kind: PayloadKind,
        rel_path: String,
    },
    TooLarge {
        kind: PayloadKind,
        size: u64,
        limit: u64,
    },
    InvalidMagic {
        kind: PayloadKind,
        rel_path: String,
        expected: &'static str,
    },
    HashMismatch {
        kind: PayloadKind,
        rel_path: String,
        expected: Digest,
        actual: Digest,
    },
    Io {
        kind: PayloadKind,
        path: PathBuf,
        source: String,
    },
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { kind, path } => {
                write!(f, "missing payload `{kind}` at {}", path.display())
            }
            Self::SymlinkRejected { kind, path } => {
                write!(
                    f,
                    "symlink rejected while resolving payload `{kind}` at {}",
                    path.display()
                )
            }
            Self::NotRegularFile { kind, path } => {
                write!(
                    f,
                    "payload `{kind}` at {} is not a regular file",
                    path.display()
                )
            }
            Self::EscapesBootDir { kind, path } => {
                write!(
                    f,
                    "payload `{kind}` at {} escapes boot directory root",
                    path.display()
                )
            }
            Self::EmptyPayload { kind, rel_path } => {
                write!(f, "payload `{kind}` ({rel_path}) is empty (0 bytes)")
            }
            Self::TooLarge { kind, size, limit } => {
                write!(
                    f,
                    "payload `{kind}` size {size} bytes exceeds safety limit of {limit} bytes"
                )
            }
            Self::InvalidMagic {
                kind,
                rel_path,
                expected,
            } => write!(
                f,
                "invalid binary header magic for `{kind}` ({rel_path}): expected {expected}"
            ),
            Self::HashMismatch {
                kind,
                rel_path,
                expected,
                actual,
            } => write!(
                f,
                "SHA-256 mismatch for `{kind}` ({rel_path}): expected {expected}, got {actual}"
            ),
            Self::Io { kind, path, source } => {
                write!(
                    f,
                    "I/O error verifying `{kind}` at {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for VerifyError {}

pub(super) fn open_contained_file_err(
    kind: PayloadKind,
    path: &Path,
    source: impl Into<String>,
) -> VerifyError {
    VerifyError::Io {
        kind,
        path: path.to_path_buf(),
        source: source.into(),
    }
}

fn open_checked_payload(
    boot_dir: &Path,
    kind: PayloadKind,
    rel: &SafeRelPath,
    limit: u64,
) -> Result<(File, PathBuf, u64), VerifyError> {
    let (file, resolved) = open_contained_file(boot_dir, kind, rel)?;
    let meta = file
        .metadata()
        .map_err(|e| open_contained_file_err(kind, &resolved, e.to_string()))?;
    if meta.len() == 0 {
        return Err(VerifyError::EmptyPayload {
            kind,
            rel_path: rel.as_str().to_string(),
        });
    }
    if meta.len() > limit {
        return Err(VerifyError::TooLarge {
            kind,
            size: meta.len(),
            limit,
        });
    }
    Ok((file, resolved, meta.len()))
}

fn stream_verify_single(
    file: File,
    resolved: PathBuf,
    kind: PayloadKind,
    rel: &SafeRelPath,
    expected: Digest,
    limit: u64,
) -> Result<VerifiedPayload, VerifyError> {
    let mut bounded = file.take(limit + 1);
    let (actual, size_bytes, header, header_len) = hash_reader_with_header(&mut bounded)
        .map_err(|e| open_contained_file_err(kind, &resolved, e.to_string()))?;
    if size_bytes == 0 {
        return Err(VerifyError::EmptyPayload {
            kind,
            rel_path: rel.as_str().to_string(),
        });
    }
    if size_bytes > limit {
        return Err(VerifyError::TooLarge {
            kind,
            size: size_bytes,
            limit,
        });
    }
    if !actual.ct_eq(&expected) {
        return Err(VerifyError::HashMismatch {
            kind,
            rel_path: rel.as_str().to_string(),
            expected,
            actual,
        });
    }
    validate_payload_magic(kind, rel, &header[..header_len])?;
    Ok(VerifiedPayload {
        kind,
        rel_path: rel.clone(),
        resolved_path: resolved,
        size_bytes,
        sha256: actual,
    })
}

fn load_and_verify_single(
    file: File,
    resolved: PathBuf,
    meta_len: u64,
    kind: PayloadKind,
    rel: &SafeRelPath,
    expected: Digest,
    limit: u64,
) -> Result<(VerifiedPayload, Vec<u8>), VerifyError> {
    let cap = usize::try_from(meta_len).map_err(|_| VerifyError::TooLarge {
        kind,
        size: meta_len,
        limit,
    })?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(cap).map_err(|e| {
        open_contained_file_err(
            kind,
            &resolved,
            format!("fallible allocation of {cap} bytes failed: {e}"),
        )
    })?;
    file.take(limit + 1)
        .read_to_end(&mut buf)
        .map_err(|e| open_contained_file_err(kind, &resolved, e.to_string()))?;
    if buf.is_empty() {
        return Err(VerifyError::EmptyPayload {
            kind,
            rel_path: rel.as_str().to_string(),
        });
    }
    if buf.len() as u64 > limit {
        return Err(VerifyError::TooLarge {
            kind,
            size: buf.len() as u64,
            limit,
        });
    }
    let actual = Sha256::hash_bytes(&buf);
    let size_bytes = buf.len() as u64;
    if !actual.ct_eq(&expected) {
        return Err(VerifyError::HashMismatch {
            kind,
            rel_path: rel.as_str().to_string(),
            expected,
            actual,
        });
    }
    validate_payload_magic(kind, rel, &buf)?;
    Ok((
        VerifiedPayload {
            kind,
            rel_path: rel.clone(),
            resolved_path: resolved,
            size_bytes,
            sha256: actual,
        },
        buf,
    ))
}

/// Verify all 4 payloads using streaming 64 KiB SHA-256 (zero large allocations).
pub fn verify_all_streaming(
    boot_dir: &Path,
    manifest: &BootManifest,
) -> Result<VerificationReport, VerifyError> {
    let mut verified = Vec::with_capacity(4);
    let mut total_bytes = 0u64;

    for (kind, rel, expected) in manifest.payloads() {
        let limit = max_bytes_for_manifest_payload(kind, manifest.kexec_mode);
        let (file, resolved, _) = open_checked_payload(boot_dir, kind, rel, limit)?;
        let item = stream_verify_single(file, resolved, kind, rel, expected, limit)?;
        total_bytes = total_bytes.saturating_add(item.size_bytes);
        verified.push(item);
    }

    validate_staged_preflight(boot_dir, manifest)?;

    Ok(VerificationReport {
        payloads: verified,
        total_bytes,
    })
}

/// SHA-256-verified in-memory `kernel` + `dtb` (+ optional external `initramfs`) buffers
/// prepared for zero-TOCTOU, single-pass DDR3 staging in `KexecMode::Staged`.
#[derive(Debug, Clone)]
pub struct StagedBootBuffers {
    pub kernel_bytes: Vec<u8>,
    pub dtb_bytes: Vec<u8>,
    pub initramfs_bytes: Option<Vec<u8>>,
    pub plan: StagedPayloadPlan,
}

/// Result of [`verify_and_load_boot_payloads`] for live `execute_boot()`.
#[derive(Debug)]
pub struct VerifiedBootPayloads {
    /// Payloads cryptographically verified with SHA-256 during this boot.
    pub report: VerificationReport,
    /// Exact verified bytes of `oc_kexec_jump.ko` (zero-TOCTOU).
    pub module_bytes: Vec<u8>,
    /// Pre-verified RAM buffers for `GLK2` cached staging (`kernel_bytes` + `dtb_bytes` + `plan`).
    pub staged_buffers: StagedBootBuffers,
    /// Contained canonical path of optional `manifest.initramfs` (`None` in 3-payload manifests).
    pub initramfs_path: Option<PathBuf>,
}

/// Verify and load active boot payloads in a single RAM pass for `GLK2` `execute_boot()`:
/// - Verifies `kexec_module`, `kernel`, `dtb`, and optional external `initramfs` in a SINGLE pass
///   into fallibly-reserved RAM buffers (eliminating redundant SD reads, duplicate SHA-256 passes,
///   and TOCTOU windows).
/// - When `manifest.initramfs` is declared (e.g. `--fastboot-emmc-boot1` bundles), verifies its
///   SHA-256 digest and keeps the verified bytes in RAM so `GLK2` can stage it alongside `zImage ||
///   patched_dtb` with `/chosen/linux,initrd-{start,end}` (Phase 5 P1).
pub fn verify_and_load_boot_payloads(
    boot_dir: &Path,
    manifest: &BootManifest,
) -> Result<VerifiedBootPayloads, VerifyError> {
    if manifest.kexec_module.is_none() || manifest.sha256.kexec_module.is_none() {
        return Err(VerifyError::Missing {
            kind: PayloadKind::KexecModule,
            path: boot_dir.join(DEFAULT_MANIFEST_FILENAME),
        });
    }
    let mut verified = Vec::with_capacity(4);
    let mut total_bytes = 0u64;
    let mut kexec_bytes: Option<Vec<u8>> = None;
    let mut kernel_bytes: Option<Vec<u8>> = None;
    let mut dtb_bytes: Option<Vec<u8>> = None;
    let mut initramfs_bytes: Option<Vec<u8>> = None;
    let mut initramfs_path: Option<PathBuf> = None;

    for (kind, rel, expected) in manifest.payloads() {
        let base_limit = max_bytes_for_manifest_payload(kind, manifest.kexec_mode);
        // External initramfs staged inside the 64 MiB GLK2 DDR3 window cannot exceed 64 MiB.
        let limit = if kind == PayloadKind::Initramfs {
            base_limit.min(MAX_STAGED_PAYLOAD_BYTES as u64)
        } else {
            base_limit
        };
        let (file, resolved, meta_len) = open_checked_payload(boot_dir, kind, rel, limit)?;

        // Install/Two-Stage-only payloads are not loaded into `GLK2` Live-USB Try RAM:
        // stream-verify their SHA-256 & header magic in a 64 KiB heap buffer!
        if matches!(
            kind,
            PayloadKind::Stage1Bin | PayloadKind::Stage2Overlay | PayloadKind::SlotInitramfs
        ) {
            let item = stream_verify_single(file, resolved, kind, rel, expected, limit)?;
            total_bytes = total_bytes.saturating_add(item.size_bytes);
            verified.push(item);
            continue;
        }

        let (item, buf) =
            load_and_verify_single(file, resolved, meta_len, kind, rel, expected, limit)?;
        match kind {
            PayloadKind::KexecModule => kexec_bytes = Some(buf),
            PayloadKind::Kernel => kernel_bytes = Some(buf),
            PayloadKind::Dtb => dtb_bytes = Some(buf),
            PayloadKind::Initramfs => {
                initramfs_path = Some(item.resolved_path.clone());
                initramfs_bytes = Some(buf);
            }
            PayloadKind::Stage1Bin | PayloadKind::Stage2Overlay | PayloadKind::SlotInitramfs => {
                unreachable!("handled via streaming path above")
            }
        }
        total_bytes = total_bytes.saturating_add(item.size_bytes);
        verified.push(item);
    }

    let module_bytes = kexec_bytes.ok_or_else(|| VerifyError::Missing {
        kind: PayloadKind::KexecModule,
        path: boot_dir.join(DEFAULT_MANIFEST_FILENAME),
    })?;
    let kb = kernel_bytes.expect("PayloadKind::Kernel is always verified");
    let db = dtb_bytes.expect("PayloadKind::Dtb is always verified");
    let plan = plan_staged_payload_from_slices(&kb, &db)
        .map_err(|err| map_staged_preflight_error(boot_dir, manifest, err))?;

    Ok(VerifiedBootPayloads {
        report: VerificationReport {
            payloads: verified,
            total_bytes,
        },
        module_bytes,
        staged_buffers: StagedBootBuffers {
            kernel_bytes: kb,
            dtb_bytes: db,
            initramfs_bytes,
            plan,
        },
        initramfs_path,
    })
}
