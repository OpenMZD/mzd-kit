// SPDX-License-Identifier: GPL-3.0-or-later
//! Crash-safe guest directory flushing and atomic runtime readiness/healthy sentinel markers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// One-shot `/init` uncontested Frame-1 gate release sentinel (`$MZD_RUN_DIR/guest-ready`).
/// Stamped strictly BEFORE `$MZD_RUN_DIR/healthy` on `CmdGuestReady` so `/init`'s
/// `wait_for_guest_first_frame` never races into `reason=healthy` (`reveal_hold_ms=0`).
pub const GUEST_READY_FILE: &str = "guest-ready";

/// Crash-safe bounded flush of a directory tree (regular non-symlink files + directory fsyncs).
fn sync_dir_tree_bounded(dir: &Path, depth: usize) -> io::Result<()> {
    const MAX_SYNC_DEPTH: usize = 4;
    if depth > MAX_SYNC_DEPTH {
        return Ok(());
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing non-directory or symlink guest dir {}",
                dir.display()
            ),
        ));
    }
    for entry in fs::read_dir(dir)? {
        let ent = entry?;
        let path = ent.path();
        let emeta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if emeta.file_type().is_symlink() {
            continue;
        }
        if emeta.file_type().is_file() {
            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
            {
                Ok(f) => f.sync_data()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        } else if emeta.file_type().is_dir() && depth < MAX_SYNC_DEPTH {
            sync_dir_tree_bounded(&path, depth + 1)?;
        }
    }
    let d = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    d.sync_all()?;
    Ok(())
}

/// Crash-safe flush of `$MZD_GUEST_DIR` (regular non-symlink files, bounded subdirs, directory
/// `fsync`, and Linux `syncfs(2)` committing the backing `mmcblk0p3` ext4 journal atomically
/// while remaining a 0-write no-op on tmpfs in Live-USB Try mode).
pub fn sync_guest_directory(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing non-directory or symlink guest dir {}",
                        dir.display()
                    ),
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
        }
        Err(e) => return Err(e),
    }
    sync_dir_tree_bounded(dir, 0)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let d = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)?;
        if unsafe { libc::syncfs(d.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Atomically create or unlink a symlink-safe regular sentinel file inside `run_dir`
/// (`O_CREAT | O_EXCL | O_NOFOLLOW` `0644` + `fsync` + `rename` + dir `fsync`).
pub(super) fn sync_runtime_sentinel(
    run_dir: &Path,
    file_name: &str,
    payload: &[u8],
    present: bool,
) -> io::Result<()> {
    let target = run_dir.join(file_name);
    if present {
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to overwrite non-regular {file_name} path {}",
                        target.display()
                    ),
                ));
            }
        }
        let tmp = run_dir.join(format!(".{file_name}.tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp);
        {
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o644)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)?;
            f.write_all(payload)?;
            f.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    } else {
        match fs::symlink_metadata(&target) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to unlink non-regular {file_name} path {}",
                            target.display()
                        ),
                    ));
                }
                if let Err(e) = fs::remove_file(&target) {
                    if e.kind() == io::ErrorKind::NotFound {
                        return Ok(());
                    }
                    return Err(e);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    if let Ok(d) = File::open(run_dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
