// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic `O_NOFOLLOW` tmpfs unpacking for validated `GLV1` RAM vault bundles.

use super::{
    VaultBundle, VaultEntryKind, VaultHandoffError, validate_and_normalize_bt_mac, validate_entry,
    validate_vault_rel_path, zeroize_bytes,
};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Destination root paths used by [`unpack_bundle_to_roots`].
#[derive(Debug, Clone)]
pub struct VaultUnpackPaths {
    pub run_dir: PathBuf,
    pub bluez_dir: PathBuf,
    pub carplay_dir: PathBuf,
}

impl Default for VaultUnpackPaths {
    fn default() -> Self {
        Self {
            run_dir: PathBuf::from("/run/mzd-init"),
            bluez_dir: PathBuf::from("/var/lib/bluetooth"),
            carplay_dir: PathBuf::from("/var/lib/greenlight/carplay"),
        }
    }
}

/// Summary emitted after unpacking a validated `GLV1` bundle into tmpfs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VaultUnpackSummary {
    pub entries: usize,
    pub wifi_psk: bool,
    pub bluez_files: usize,
    pub carplay_files: usize,
    pub timezone: bool,
    pub last_bt_mac: bool,
}

/// Unpack a validated [`VaultBundle`] atomically into runtime tmpfs directories and create the
/// `/run/greenlight/vault-unpacked` readiness marker.
pub fn unpack_bundle_to_roots(
    bundle: &VaultBundle,
    roots: &VaultUnpackPaths,
) -> Result<VaultUnpackSummary, VaultHandoffError> {
    let mut summary = VaultUnpackSummary::default();

    for entry in &bundle.entries {
        validate_entry(entry)?;
        match entry.kind {
            VaultEntryKind::WiFiPsk => {
                ensure_dir_nofollow(&roots.run_dir, 0o755)?;
                let mut content = entry.data.clone();
                content.push(b'\n');
                let res = atomic_write_nofollow(&roots.run_dir.join("wifi-psk"), &content, 0o600);
                zeroize_bytes(&mut content);
                res?;
                summary.wifi_psk = true;
            }
            VaultEntryKind::BluezFile => {
                validate_vault_rel_path(&entry.rel_path)?;
                let mode = u32::from((entry.mode & 0o600) | 0o400);
                write_relative_secret_file(
                    &roots.bluez_dir,
                    &entry.rel_path,
                    &entry.data,
                    mode,
                    0o700,
                )?;
                summary.bluez_files += 1;
            }
            VaultEntryKind::CarPlayHomeKitFile => {
                validate_vault_rel_path(&entry.rel_path)?;
                let mode = u32::from((entry.mode & 0o600) | 0o400);
                write_relative_secret_file(
                    &roots.carplay_dir,
                    &entry.rel_path,
                    &entry.data,
                    mode,
                    0o700,
                )?;
                summary.carplay_files += 1;
            }
            VaultEntryKind::Timezone => {
                ensure_dir_nofollow(&roots.run_dir, 0o755)?;
                let mut content = entry.data.clone();
                content.push(b'\n');
                atomic_write_nofollow(&roots.run_dir.join("timezone"), &content, 0o644)?;
                summary.timezone = true;
            }
            VaultEntryKind::LastBtMac => {
                let norm = validate_and_normalize_bt_mac(
                    std::str::from_utf8(&entry.data).unwrap_or_default(),
                )?;
                let mut line = norm.into_bytes();
                line.push(b'\n');
                ensure_dir_nofollow(&roots.run_dir, 0o755)?;
                atomic_write_nofollow(&roots.run_dir.join("last-bt-mac"), &line, 0o644)?;
                ensure_dir_nofollow(&roots.carplay_dir, 0o700)?;
                atomic_write_nofollow(&roots.carplay_dir.join("bt-last.txt"), &line, 0o644)?;
                summary.last_bt_mac = true;
            }
        }
        summary.entries += 1;
    }

    ensure_dir_nofollow(&roots.run_dir, 0o755)?;
    let marker = format!(
        "entries={} wifi_psk={} bluez_files={} carplay_files={} timezone={} last_bt_mac={}\n",
        summary.entries,
        usize::from(summary.wifi_psk),
        summary.bluez_files,
        summary.carplay_files,
        usize::from(summary.timezone),
        usize::from(summary.last_bt_mac),
    );
    atomic_write_nofollow(
        &roots.run_dir.join("vault-unpacked"),
        marker.as_bytes(),
        0o644,
    )?;
    Ok(summary)
}

fn ensure_dir_nofollow(dir: &Path, mode: u32) -> Result<(), VaultHandoffError> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(VaultHandoffError::Io(format!(
                "refusing symlinked directory {}",
                dir.display()
            )));
        }
        if !meta.file_type().is_dir() {
            return Err(VaultHandoffError::Io(format!(
                "{} exists and is not a directory",
                dir.display()
            )));
        }
        return Ok(());
    }
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        ensure_dir_nofollow(parent, 0o755)?;
    }
    DirBuilder::new()
        .mode(mode)
        .create(dir)
        .map_err(|e| VaultHandoffError::Io(format!("mkdir {}: {e}", dir.display())))?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
    Ok(())
}

fn write_relative_secret_file(
    base_dir: &Path,
    rel: &str,
    data: &[u8],
    file_mode: u32,
    dir_mode: u32,
) -> Result<(), VaultHandoffError> {
    ensure_dir_nofollow(base_dir, dir_mode)?;
    let segments: Vec<&str> = rel.split('/').collect();
    let mut cur = base_dir.to_path_buf();
    for seg in &segments[..segments.len() - 1] {
        cur.push(seg);
        ensure_dir_nofollow(&cur, dir_mode)?;
    }
    cur.push(segments[segments.len() - 1]);
    atomic_write_nofollow(&cur, data, file_mode)
}

/// Atomically write `data` to `dest` via sibling temp file (`O_CREAT | O_EXCL | O_NOFOLLOW`) +
/// `chmod` + `fsync` + `rename` (refusing pre-existing symlink destinations).
pub fn atomic_write_nofollow(dest: &Path, data: &[u8], mode: u32) -> Result<(), VaultHandoffError> {
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_symlink()
    {
        return Err(VaultHandoffError::Io(format!(
            "refusing to overwrite symlink {}",
            dest.display()
        )));
    }
    let parent = dest.parent().ok_or_else(|| {
        VaultHandoffError::Io(format!("{} has no parent directory", dest.display()))
    })?;
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| VaultHandoffError::Io(format!("invalid filename {}", dest.display())))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{name}.glv.{}.{seq}.tmp", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|e| VaultHandoffError::Io(format!("create temp {}: {e}", tmp_path.display())))?;

    let write_res = (|| -> io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(VaultHandoffError::Io(format!(
            "write temp {}: {e}",
            tmp_path.display()
        )));
    }
    let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode));
    drop(file);

    if let Err(e) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(VaultHandoffError::Io(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            dest.display()
        )));
    }
    if let Ok(dir_f) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)
    {
        let _ = unsafe { libc::fsync(dir_f.as_raw_fd()) };
    }
    Ok(())
}
