// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-file `.mzd` OS bundle (standard ZIP + `manifest.toml` schema v2) reader and verifier.

#![forbid(unsafe_code)]

use super::bundle::{
    verify_bundle_from_mzd, RetainMode, RetainedBundlePayloads, VerifiedBundleReport,
};
use super::KexecError;
use crate::manifest::{
    parse_bundle_manifest, validate_safe_rel_path, BootManifest, BUNDLE_MANIFEST_FILENAME,
    BUNDLE_README_FILENAME, MAX_MANIFEST_BYTES,
};
use crate::sha256::Sha256;
use crate::toob::{open_regular_file_ro, read_chunk_retry_eintr, StreamedArtifactHash};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use zip::read::ZipFile;
use zip::{CompressionMethod, ZipArchive};

/// Canonical 3-line human-facing README included in every `.mzd` OS bundle archive.
pub const BUNDLE_README_TEXT: &str = "This is an OpenMZD OS bundle (.mzd).\n\
Do not unzip it!\n\
Copy this .mzd file straight onto a FAT32 USB drive or upload it in the Companion app.\n";

/// Maximum number of top-level `*.mzd` files returned by [`discover_mzd_bundles_in_dir`].
pub const MAX_DISCOVERED_MZD_BUNDLES: usize = 16;

const MAX_MZD_ZIP_ENTRIES: usize = 64;
const MAX_MZD_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_README_BYTES: u64 = 4 * 1024;

/// Return `true` iff `path` has a `.mzd` filename extension (ASCII case-insensitive).
pub fn is_mzd_bundle_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("mzd"))
        .unwrap_or(false)
}

/// Discover non-symlink regular `*.mzd` bundle files directly inside `dir` (non-recursive).
///
/// Skips dot-files (`.*`, including macOS Finder AppleDouble `._*.mzd` resource forks),
/// symlinks, and non-regular entries (such as directories named `foo.mzd/`), returning up to
/// [`MAX_DISCOVERED_MZD_BUNDLES`] paths sorted deterministically by filename.
pub fn discover_mzd_bundles_in_dir(dir: &Path) -> Result<Vec<PathBuf>, KexecError> {
    let dir_meta = fs::symlink_metadata(dir)
        .map_err(|e| KexecError::Io(format!("lstat {}: {e}", dir.display())))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(KexecError::InvalidInput(format!(
            "{} must be a real directory (symlinks rejected)",
            dir.display()
        )));
    }
    let rd = fs::read_dir(dir)
        .map_err(|e| KexecError::Io(format!("read_dir {}: {e}", dir.display())))?;
    let mut found = Vec::new();
    for entry_res in rd {
        let entry = entry_res
            .map_err(|e| KexecError::Io(format!("read_dir entry in {}: {e}", dir.display())))?;
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        if name_str.starts_with('.') || !is_mzd_bundle_path(Path::new(name_str)) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            continue;
        }
        found.push(path);
    }
    found.sort();
    found.truncate(MAX_DISCOVERED_MZD_BUNDLES);
    Ok(found)
}

fn audit_zip_entries(
    archive: &mut ZipArchive<File>,
) -> Result<BTreeMap<String, usize>, KexecError> {
    let count = archive.len();
    if count == 0 || count > MAX_MZD_ZIP_ENTRIES {
        return Err(KexecError::InvalidInput(format!(
            ".mzd bundle entry count {count} outside 1..={MAX_MZD_ZIP_ENTRIES}"
        )));
    }
    let mut files = BTreeMap::new();
    for idx in 0..count {
        let entry = archive
            .by_index_raw(idx)
            .map_err(|e| KexecError::InvalidInput(format!("corrupt ZIP entry #{idx}: {e}")))?;
        let raw_name = entry.name();
        if entry.encrypted() {
            return Err(KexecError::InvalidInput(format!(
                "encrypted ZIP entry `{raw_name}` rejected"
            )));
        }
        if !matches!(
            entry.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return Err(KexecError::InvalidInput(format!(
                "unsupported compression method {:?} on ZIP entry `{raw_name}`",
                entry.compression()
            )));
        }
        if entry.is_symlink() {
            return Err(KexecError::InvalidInput(format!(
                "symlink ZIP entry `{raw_name}` rejected"
            )));
        }
        if entry.is_dir() {
            let clean = raw_name.strip_suffix('/').unwrap_or(raw_name);
            validate_safe_rel_path(clean).map_err(|r| {
                KexecError::InvalidInput(format!("unsafe ZIP dir `{raw_name}`: {r}"))
            })?;
            if entry.size() != 0
                || entry.compressed_size() != 0
                || entry.compression() != CompressionMethod::Stored
            {
                return Err(KexecError::InvalidInput(format!(
                    "non-empty or compressed ZIP dir `{raw_name}` rejected"
                )));
            }
            if !matches!(clean, "os" | "boot") {
                return Err(KexecError::InvalidInput(format!(
                    "unlisted ZIP dir `{raw_name}` rejected"
                )));
            }
            continue;
        }
        validate_safe_rel_path(raw_name)
            .map_err(|r| KexecError::InvalidInput(format!("unsafe ZIP entry `{raw_name}`: {r}")))?;
        if files.insert(raw_name.to_string(), idx).is_some() {
            return Err(KexecError::InvalidInput(format!(
                "duplicate ZIP entry `{raw_name}` in .mzd bundle"
            )));
        }
    }
    Ok(files)
}

fn validate_zip_entry_bounds(
    entry: &ZipFile<'_, File>,
    label: &str,
    max_bytes: u64,
    require_non_empty: bool,
) -> Result<u64, KexecError> {
    let expected_size = entry.size();
    let compressed_size = entry.compressed_size();
    if require_non_empty && expected_size == 0 {
        return Err(KexecError::InvalidInput(format!(
            "ZIP entry `{label}` is empty (0 bytes)"
        )));
    }
    if expected_size > max_bytes {
        return Err(KexecError::InvalidInput(format!(
            "ZIP entry `{label}` declared size {expected_size} exceeds cap {max_bytes} bytes"
        )));
    }
    match entry.compression() {
        CompressionMethod::Stored => {
            if compressed_size != expected_size {
                return Err(KexecError::InvalidInput(format!(
                    "Stored ZIP entry `{label}` compressed size {compressed_size} != size {expected_size}"
                )));
            }
        }
        CompressionMethod::Deflated => {
            let max_deflated = max_bytes
                .saturating_add(max_bytes / 1000)
                .saturating_add(64);
            if compressed_size > max_deflated {
                return Err(KexecError::InvalidInput(format!(
                    "Deflated ZIP entry `{label}` compressed size {compressed_size} exceeds cap {max_deflated} bytes"
                )));
            }
        }
        other => {
            return Err(KexecError::InvalidInput(format!(
                "unsupported compression method {other:?} on ZIP entry `{label}`"
            )));
        }
    }
    Ok(expected_size)
}

struct BoundedZipEntryReader<'a> {
    inner: io::Take<ZipFile<'a, File>>,
    label: String,
    expected_size: u64,
    read_bytes: u64,
}

impl Read for BoundedZipEntryReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            if self.read_bytes != self.expected_size {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "ZIP entry `{}` actual length {} != declared size {}",
                        self.label, self.read_bytes, self.expected_size
                    ),
                ));
            }
            return Ok(0);
        }
        self.read_bytes = self.read_bytes.saturating_add(n as u64);
        if self.read_bytes > self.expected_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ZIP entry `{}` actual length {} exceeds declared size {}",
                    self.label, self.read_bytes, self.expected_size
                ),
            ));
        }
        Ok(n)
    }
}

fn read_zip_chunks<F>(
    archive: &mut ZipArchive<File>,
    idx: usize,
    label: &str,
    max_bytes: u64,
    cancel: &AtomicBool,
    mut on_chunk: F,
) -> Result<u64, KexecError>
where
    F: FnMut(&[u8]),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    let mut entry = archive
        .by_index(idx)
        .map_err(|e| KexecError::Io(format!("open ZIP entry `{label}`: {e}")))?;
    let expected_size = validate_zip_entry_bounds(&entry, label, max_bytes, false)?;
    let mut chunk = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let Some(n) = read_chunk_retry_eintr(&mut entry, &mut chunk, cancel)
            .map_err(|e| KexecError::Io(format!("read ZIP entry `{label}`: {e}")))?
        else {
            return Err(KexecError::Cancelled);
        };
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > expected_size {
            return Err(KexecError::InvalidInput(format!(
                "ZIP entry `{label}` stream exceeded declared size {expected_size} bytes"
            )));
        }
        on_chunk(&chunk[..n]);
    }
    if total != expected_size {
        return Err(KexecError::InvalidInput(format!(
            "ZIP entry `{label}` actual length {total} != declared size {expected_size}"
        )));
    }
    Ok(total)
}

fn read_zip_utf8(
    archive: &mut ZipArchive<File>,
    idx: usize,
    label: &str,
    max_bytes: u64,
) -> Result<String, KexecError> {
    let mut raw = Vec::new();
    read_zip_chunks(
        archive,
        idx,
        label,
        max_bytes,
        &AtomicBool::new(false),
        |c| {
            raw.extend_from_slice(c);
        },
    )?;
    String::from_utf8(raw)
        .map_err(|e| KexecError::InvalidInput(format!("{label} is not valid UTF-8: {e}")))
}

/// Fail-closed reader for a single-file `.mzd` OS bundle archive (`manifest.toml` schema v2).
pub struct MzdBundleReader {
    archive: ZipArchive<File>,
    entries: BTreeMap<String, usize>,
    manifest: BootManifest,
}

impl MzdBundleReader {
    /// Open a `.mzd` bundle strictly read-only (`O_NOFOLLOW`), audit every ZIP entry, and
    /// parse its embedded `manifest.toml` (`schema = 2`).
    pub fn open(path: &Path) -> Result<Self, KexecError> {
        let (file, file_len) = open_regular_file_ro(path).map_err(|e| KexecError::Io(e.0))?;
        if file_len == 0 || file_len > MAX_MZD_BUNDLE_BYTES {
            return Err(KexecError::InvalidInput(format!(
                ".mzd bundle {} size {file_len} outside 1..={MAX_MZD_BUNDLE_BYTES}",
                path.display()
            )));
        }
        let mut archive = ZipArchive::new(file).map_err(|e| {
            KexecError::InvalidInput(format!("invalid .mzd ZIP {}: {e}", path.display()))
        })?;
        if archive.offset() != 0 {
            return Err(KexecError::InvalidInput(format!(
                ".mzd bundle {} has non-zero ZIP archive offset {} (polyglot prefix rejected)",
                path.display(),
                archive.offset()
            )));
        }
        let entries = audit_zip_entries(&mut archive)?;
        if let Some(&readme_idx) = entries.get(BUNDLE_README_FILENAME) {
            let _ = read_zip_utf8(
                &mut archive,
                readme_idx,
                BUNDLE_README_FILENAME,
                MAX_README_BYTES,
            )?;
        }
        let &manifest_idx = entries.get(BUNDLE_MANIFEST_FILENAME).ok_or_else(|| {
            KexecError::InvalidInput(format!(
                ".mzd bundle {} missing required {BUNDLE_MANIFEST_FILENAME}",
                path.display()
            ))
        })?;
        let text = read_zip_utf8(
            &mut archive,
            manifest_idx,
            BUNDLE_MANIFEST_FILENAME,
            MAX_MANIFEST_BYTES,
        )?;
        let manifest = parse_bundle_manifest(&text).map_err(|e| {
            KexecError::InvalidInput(format!("invalid {BUNDLE_MANIFEST_FILENAME}: {e}"))
        })?;
        // Fail closed if any declared [files] entry is missing or any extra ZIP entry is unlisted.
        let declared: Vec<&str> = manifest
            .payloads()
            .into_iter()
            .map(|(_, rel, _)| rel.as_str())
            .collect();
        for rel in &declared {
            if !entries.contains_key(*rel) {
                return Err(KexecError::InvalidInput(format!(
                    ".mzd bundle {} missing declared entry `{rel}`",
                    path.display()
                )));
            }
        }
        for name in entries.keys() {
            if name != BUNDLE_MANIFEST_FILENAME
                && name != BUNDLE_README_FILENAME
                && !declared.contains(&name.as_str())
            {
                return Err(KexecError::InvalidInput(format!(
                    "unlisted ZIP entry `{name}` is not covered by {BUNDLE_MANIFEST_FILENAME} [files]"
                )));
            }
        }
        Ok(Self {
            archive,
            entries,
            manifest,
        })
    }

    pub fn manifest(&self) -> &BootManifest {
        &self.manifest
    }

    pub fn entry_names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    fn lookup_index(&self, rel: &str) -> Result<usize, KexecError> {
        self.entries.get(rel).copied().ok_or_else(|| {
            KexecError::InvalidInput(format!(".mzd bundle missing declared entry `{rel}`"))
        })
    }

    /// Open a declared entry as a bounded streaming [`Read`] without buffering its entire payload
    /// in RAM (e.g. streaming `os/initramfs.cpio.zst` straight into the CPIO extractor).
    ///
    /// Enforces declared size `1..=max_bytes`, Stored/Deflated compressed-size bounds, and a
    /// `.take(expected_size + 1)` + exact-length read guard against forged ZIP headers/bombs.
    pub fn with_entry_reader<T, E, F>(&mut self, rel: &str, max_bytes: u64, f: F) -> Result<T, E>
    where
        E: From<KexecError>,
        F: FnOnce(&mut dyn Read, u64) -> Result<T, E>,
    {
        let idx = self.lookup_index(rel)?;
        let entry = self
            .archive
            .by_index(idx)
            .map_err(|e| KexecError::Io(format!("open ZIP entry `{rel}`: {e}")))?;
        let expected_size = validate_zip_entry_bounds(&entry, rel, max_bytes, true)?;
        let mut bounded = BoundedZipEntryReader {
            inner: entry.take(expected_size.saturating_add(1)),
            label: rel.to_string(),
            expected_size,
            read_bytes: 0,
        };
        f(&mut bounded, expected_size)
    }

    pub fn read_entry_bounded(
        &mut self,
        rel: &str,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, KexecError> {
        let idx = self.lookup_index(rel)?;
        let mut out = Vec::new();
        read_zip_chunks(&mut self.archive, idx, rel, max_bytes, cancel, |c| {
            out.extend_from_slice(c);
        })?;
        Ok(out)
    }

    pub fn stream_hash_entry_bounded(
        &mut self,
        rel: &str,
        max_bytes: u64,
        cancel: &AtomicBool,
    ) -> Result<StreamedArtifactHash, KexecError> {
        let idx = self.lookup_index(rel)?;
        let mut hasher = Sha256::new();
        let mut prefix = [0u8; 16];
        let mut prefix_len = 0usize;
        let total = read_zip_chunks(&mut self.archive, idx, rel, max_bytes, cancel, |c| {
            if prefix_len < prefix.len() {
                let take = (prefix.len() - prefix_len).min(c.len());
                prefix[prefix_len..prefix_len + take].copy_from_slice(&c[..take]);
                prefix_len += take;
            }
            hasher.update(c);
        })?;
        let bytes = usize::try_from(total)
            .map_err(|_| KexecError::InvalidInput(format!("ZIP entry `{rel}` exceeds usize")))?;
        Ok(StreamedArtifactHash {
            bytes,
            digest: hasher.finalize(),
            prefix,
            prefix_len,
        })
    }

    /// Verify every declared payload in this already-open `.mzd` archive (zero TOCTOU reopen).
    pub fn verify_cancellable(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<VerifiedBundleReport, KexecError> {
        self.verify_and_retain(false, false, cancel)
            .map(|(rep, _)| rep)
    }

    /// Verify every declared payload in a single pass and optionally retain the exact
    /// SHA-256-verified buffers needed by host inspection (`mzd-pack verify`).
    pub fn verify_and_retain(
        &mut self,
        retain_strict_extras: bool,
        retain_initramfs: bool,
        cancel: &AtomicBool,
    ) -> Result<(VerifiedBundleReport, RetainedBundlePayloads), KexecError> {
        verify_bundle_from_mzd(
            self,
            RetainMode::Pack {
                strict_extras: retain_strict_extras,
                initramfs: retain_initramfs,
            },
            cancel,
        )
    }

    /// Verify every declared payload in a single pass and retain the exact SHA-256-verified
    /// boot buffers (`kexec_module`, `kernel`, `dtb`, and optionally `initramfs`) needed for live
    /// kexec or Stock carrier chainloading.
    pub fn verify_and_retain_boot_payloads(
        &mut self,
        retain_initramfs: bool,
        cancel: &AtomicBool,
    ) -> Result<(VerifiedBundleReport, RetainedBundlePayloads), KexecError> {
        verify_bundle_from_mzd(
            self,
            RetainMode::BootPayloads {
                initramfs: retain_initramfs,
            },
            cancel,
        )
    }
}

/// Fast `< 1 ms` manifest peek for a `.mzd` OS bundle (audits ZIP entries + parses `manifest.toml`).
pub fn read_mzd_bundle_manifest(path: &Path) -> Result<BootManifest, KexecError> {
    Ok(MzdBundleReader::open(path)?.manifest)
}

/// Strictly read-only, fail-closed verifier for a single-file `.mzd` OS bundle archive.
pub fn verify_mzd_bundle(path: &Path) -> Result<VerifiedBundleReport, KexecError> {
    verify_mzd_bundle_cancellable(path, &AtomicBool::new(false))
}

/// Cancellable variant of [`verify_mzd_bundle`] polling `cancel` every 64 KiB.
pub fn verify_mzd_bundle_cancellable(
    path: &Path,
    cancel: &AtomicBool,
) -> Result<VerifiedBundleReport, KexecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(KexecError::Cancelled);
    }
    MzdBundleReader::open(path)?.verify_cancellable(cancel)
}
