// SPDX-License-Identifier: GPL-3.0-or-later
//! Thin Unix/Linux `p4` OTA preflight (`statvfs`, `/proc/mounts`, Live-USB guard, reclaimable
//! staged-file sizing) and `O_NOFOLLOW` `last-boot-error.txt` read/clear helpers.
//!
//! Keeps `mzd-boot-layout` and `mzd-boot-cli` strictly `#![forbid(unsafe_code)]` while
//! isolating `libc::statvfs` here.

use crate::proc_mounts::{normalize_mount_path, parse_proc_mounts};
use mzd_boot_layout::ota_preflight::{
    evaluate_stage_preflight, StagePreflightReport, DEFAULT_P4_MOUNT, MAX_LAST_BOOT_ERROR_BYTES,
    P4_STAGED_UPDATE_TMP_PREFIX,
};
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub const DEFAULT_LIVE_USB_FLAG: &str = "/run/mzd-init/live-usb-zero-write";
pub const DEFAULT_PROC_CMDLINE: &str = "/proc/cmdline";
pub const DEFAULT_PROC_MOUNTS: &str = "/proc/mounts";

/// Inputs for [`run_stage_preflight`].
#[derive(Debug, Clone)]
pub struct StagePreflightOptions {
    pub p4_mount: PathBuf,
    pub bundle_bytes: u64,
    /// When `Some`, verifies `p4_mount` is mounted `ext4` + `rw` in this `/proc/mounts`-formatted file.
    pub proc_mounts_path: Option<PathBuf>,
    pub cmdline_path: PathBuf,
    pub live_usb_flag_path: PathBuf,
}

impl StagePreflightOptions {
    /// Construct production defaults for `bundle_bytes` on `p4_mount`.
    /// On Linux targeting the default `/mnt/p3-persist`, automatically verifies `/proc/mounts`.
    pub fn new(bundle_bytes: u64, p4_mount: PathBuf) -> Self {
        let proc_mounts_path =
            if cfg!(target_os = "linux") && p4_mount == Path::new(DEFAULT_P4_MOUNT) {
                Some(PathBuf::from(DEFAULT_PROC_MOUNTS))
            } else {
                None
            };
        Self {
            p4_mount,
            bundle_bytes,
            proc_mounts_path,
            cmdline_path: PathBuf::from(DEFAULT_PROC_CMDLINE),
            live_usb_flag_path: PathBuf::from(DEFAULT_LIVE_USB_FLAG),
        }
    }
}

/// Return true if Live-USB Try mode is active via either `/run/mzd-init/live-usb-zero-write`
/// or `mzd_boot.live_usb=1` in `/proc/cmdline`.
pub fn is_live_usb_active(live_usb_flag: &Path, cmdline_path: &Path) -> bool {
    if let Ok(m) = fs::symlink_metadata(live_usb_flag) {
        if !m.file_type().is_symlink() && m.file_type().is_file() {
            return true;
        }
    }
    if let Ok(raw) = fs::read_to_string(cmdline_path) {
        if raw
            .split_ascii_whitespace()
            .any(|tok| tok == "mzd_boot.live_usb=1")
        {
            return true;
        }
    }
    false
}

/// Verify `proc_mounts_text` lists `p4_mount` as an active writable `ext4` mountpoint.
pub fn check_p4_mount_entry(proc_mounts_text: &str, p4_mount: &Path) -> Result<(), String> {
    let want = normalize_mount_path(&p4_mount.to_string_lossy());
    let entries = parse_proc_mounts(proc_mounts_text);
    let active = entries.iter().rev().find(|e| e.mountpoint == want);
    let Some(entry) = active else {
        return Err(format!("p4 mount {} is not mounted", p4_mount.display()));
    };
    if entry.fstype != "ext4" {
        return Err(format!(
            "p4 mount {} has filesystem `{}` (expected ext4)",
            p4_mount.display(),
            entry.fstype
        ));
    }
    if entry.has_option("ro") || !entry.has_option("rw") {
        return Err(format!(
            "p4 mount {} is mounted read-only",
            p4_mount.display()
        ));
    }
    Ok(())
}

/// Query available filesystem bytes for `dir` via `statvfs(2)`, refusing symlinks or non-dirs.
pub fn statvfs_available_bytes(dir: &Path) -> Result<u64, String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("lstat {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!(
            "refusing symlink or non-directory {}",
            dir.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| format!("NUL byte in path {}", dir.display()))?;
        // SAFETY: `libc::statvfs` is plain C data; zero-init and check return value before reading.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            return Err(format!("statvfs {}: {err}", dir.display()));
        }
        let block_size = if st.f_frsize > 0 {
            st.f_frsize as u64
        } else {
            st.f_bsize as u64
        };
        Ok((st.f_bavail as u64).saturating_mul(block_size))
    }
    #[cfg(not(unix))]
    {
        Err("statvfs requires Unix".to_string())
    }
}

fn check_real_dir_opt(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_dir() => Ok(true),
        Ok(_) => Err(format!(
            "refusing symlink or non-directory {}",
            path.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("lstat {}: {e}", path.display())),
    }
}

fn regular_file_len_opt(path: &Path) -> Result<u64, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file() => Ok(m.len()),
        Ok(_) => Err(format!(
            "refusing symlink or non-regular file {}",
            path.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(format!("lstat {}: {e}", path.display())),
    }
}

/// Sum bytes currently occupied on `p4` by reclaimable staged update files
/// (`mzd-boot/persist/mzd/staged-update.mzd`, `mzd-boot/persist/mzd/.staged-update.mzd.tmp.*`,
/// `mzd-boot/staged-update.mzd`, and `mzd-boot/staged-update.verifying.mzd`).
pub fn measure_reclaimable_staged_bytes(p4_mount: &Path) -> Result<u64, String> {
    if !check_real_dir_opt(p4_mount)? {
        return Ok(0);
    }
    let mzd_boot = p4_mount.join("mzd-boot");
    if !check_real_dir_opt(&mzd_boot)? {
        return Ok(0);
    }
    let mut total = 0u64;
    total = total.saturating_add(regular_file_len_opt(&mzd_boot.join("staged-update.mzd"))?);
    total = total.saturating_add(regular_file_len_opt(
        &mzd_boot.join("staged-update.verifying.mzd"),
    )?);

    let persist = mzd_boot.join("persist");
    if !check_real_dir_opt(&persist)? {
        return Ok(total);
    }
    let mzd_dir = persist.join("mzd");
    if !check_real_dir_opt(&mzd_dir)? {
        return Ok(total);
    }
    total = total.saturating_add(regular_file_len_opt(&mzd_dir.join("staged-update.mzd"))?);
    let rd = fs::read_dir(&mzd_dir).map_err(|e| format!("read_dir {}: {e}", mzd_dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("scan {}: {e}", mzd_dir.display()))?;
        let name = entry.file_name();
        if let Some(s) = name.to_str() {
            if s.starts_with(P4_STAGED_UPDATE_TMP_PREFIX) {
                total = total.saturating_add(regular_file_len_opt(&entry.path())?);
            }
        }
    }
    Ok(total)
}

fn verify_p4_os_meta_present(p4_mount: &Path) -> Result<(), String> {
    let mzd_boot = p4_mount.join("mzd-boot");
    if !check_real_dir_opt(&mzd_boot)? {
        return Err(format!(
            "p4 mount {} missing mzd-boot/ Two-Stage layout",
            p4_mount.display()
        ));
    }
    let os_dir = mzd_boot.join("os");
    if !check_real_dir_opt(&os_dir)? {
        return Err(format!(
            "p4 mount {} missing mzd-boot/os/ installation",
            p4_mount.display()
        ));
    }
    let meta = os_dir.join("meta.toml");
    match fs::symlink_metadata(&meta) {
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file() => Ok(()),
        Ok(_) => Err(format!(
            "refusing symlink or non-regular {}",
            meta.display()
        )),
        Err(_) => Err(format!(
            "p4 mount {} missing mzd-boot/os/meta.toml (Two-Stage OS not installed or p4 not mounted)",
            p4_mount.display()
        )),
    }
}

/// Execute complete Two-Stage `p4` OTA preflight: Live-USB guard, mount/layout check,
/// live `statvfs` headroom, reclaimable staged-file credit, and `4x + 32 MiB` budget math.
pub fn run_stage_preflight(opts: &StagePreflightOptions) -> StagePreflightReport {
    if is_live_usb_active(&opts.live_usb_flag_path, &opts.cmdline_path) {
        return StagePreflightReport::rejected(
            opts.bundle_bytes,
            "Live-USB Try session active; p4 OTA staging is disabled in Live-USB mode",
        );
    }
    match check_real_dir_opt(&opts.p4_mount) {
        Ok(true) => {}
        Ok(false) => {
            return StagePreflightReport::rejected(
                opts.bundle_bytes,
                format!("p4 mount {} does not exist", opts.p4_mount.display()),
            );
        }
        Err(e) => return StagePreflightReport::rejected(opts.bundle_bytes, e),
    }
    if let Some(ref pm_path) = opts.proc_mounts_path {
        let raw = match fs::read_to_string(pm_path) {
            Ok(s) => s,
            Err(e) => {
                return StagePreflightReport::rejected(
                    opts.bundle_bytes,
                    format!("read {}: {e}", pm_path.display()),
                );
            }
        };
        if let Err(reason) = check_p4_mount_entry(&raw, &opts.p4_mount) {
            return StagePreflightReport::rejected(opts.bundle_bytes, reason);
        }
    }
    if let Err(reason) = verify_p4_os_meta_present(&opts.p4_mount) {
        return StagePreflightReport::rejected(opts.bundle_bytes, reason);
    }
    let fs_avail = match statvfs_available_bytes(&opts.p4_mount) {
        Ok(b) => b,
        Err(reason) => return StagePreflightReport::rejected(opts.bundle_bytes, reason),
    };
    let reclaimable = match measure_reclaimable_staged_bytes(&opts.p4_mount) {
        Ok(b) => b,
        Err(reason) => return StagePreflightReport::rejected(opts.bundle_bytes, reason),
    };
    evaluate_stage_preflight(opts.bundle_bytes, fs_avail, reclaimable)
}

fn walk_p4_mzd_persist_dir(p4_mount: &Path) -> Result<Option<PathBuf>, String> {
    if !check_real_dir_opt(p4_mount)? {
        return Ok(None);
    }
    let mut cur = p4_mount.to_path_buf();
    for seg in ["mzd-boot", "persist", "mzd"] {
        cur = cur.join(seg);
        if !check_real_dir_opt(&cur)? {
            return Ok(None);
        }
    }
    Ok(Some(cur))
}

fn sync_dir_strict(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    let f = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dir)
            .map_err(|e| format!("open dir {}: {e}", dir.display()))?
    };
    #[cfg(not(unix))]
    let f = fs::File::open(dir).map_err(|e| format!("open dir {}: {e}", dir.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync {}: {e}", dir.display()))
}

/// Read `<p4_mount>/mzd-boot/persist/mzd/last-boot-error.txt` with `O_NOFOLLOW | O_NONBLOCK`,
/// bounded to `4 KiB` (`MAX_LAST_BOOT_ERROR_BYTES`). Returns `Ok(None)` when absent or blank,
/// and fails closed on symlinks or non-regular files.
pub fn read_last_boot_error(p4_mount: &Path) -> Result<Option<String>, String> {
    let Some(mzd_dir) = walk_p4_mzd_persist_dir(p4_mount)? else {
        return Ok(None);
    };
    let path = mzd_dir.join("last-boot-error.txt");
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("open {}: {e}", path.display())),
        }
    };
    #[cfg(not(unix))]
    let file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open {}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("refusing non-regular file {}", path.display()));
    }
    let cap = MAX_LAST_BOOT_ERROR_BYTES.min(meta.len() as usize);
    let mut buf = Vec::with_capacity(cap);
    file.take(MAX_LAST_BOOT_ERROR_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let trimmed = String::from_utf8_lossy(&buf).trim().to_string();
    Ok(if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    })
}

/// Safely unlink `<p4_mount>/mzd-boot/persist/mzd/last-boot-error.txt` after verifying every
/// ancestor and the target file are non-symlinks, then `fsync` the parent directory.
/// Returns `Ok(true)` if removed or `Ok(false)` if absent.
pub fn clear_last_boot_error(p4_mount: &Path) -> Result<bool, String> {
    let Some(mzd_dir) = walk_p4_mzd_persist_dir(p4_mount)? else {
        return Ok(false);
    };
    let path = mzd_dir.join("last-boot-error.txt");
    match fs::symlink_metadata(&path) {
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "refusing symlink or non-regular file {}",
                path.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("lstat {}: {e}", path.display())),
    }
    fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
    sync_dir_strict(&mzd_dir)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_layout::MIB;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(1);

    fn mktemp(tag: &str) -> PathBuf {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mzd-kexec-p4ota-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_p4_layout(p4: &Path) {
        fs::create_dir_all(p4.join("mzd-boot/os")).unwrap();
        fs::create_dir_all(p4.join("mzd-boot/persist/mzd")).unwrap();
        fs::write(p4.join("mzd-boot/os/meta.toml"), "name = \"TestOS\"\n").unwrap();
    }

    #[test]
    fn proc_mounts_and_live_usb_guards_fail_closed() {
        let p4 = Path::new("/mnt/p3-persist");
        assert!(
            check_p4_mount_entry("/dev/mmcblk0p4 /mnt/p3-persist ext4 rw,noatime 0 0\n", p4)
                .is_ok()
        );
        assert!(
            check_p4_mount_entry("/dev/mmcblk0p4 /mnt/p3-persist ext4 ro,noatime 0 0\n", p4)
                .unwrap_err()
                .contains("read-only")
        );
        assert!(
            check_p4_mount_entry("/dev/sda1 /mnt/p3-persist vfat rw 0 0\n", p4)
                .unwrap_err()
                .contains("expected ext4")
        );
        assert!(check_p4_mount_entry("tmpfs /run tmpfs rw 0 0\n", p4)
            .unwrap_err()
            .contains("not mounted"));

        // Stacked mounts: topmost last entry wins (RO -> RW promote).
        let stacked = "/dev/mmcblk0p4 /mnt/p3-persist ext4 ro,noatime 0 0\n\
                       /dev/mmcblk0p4 /mnt/p3-persist ext4 rw,noatime 0 0\n";
        assert!(check_p4_mount_entry(stacked, p4).is_ok());

        let td = mktemp("liveusb");
        let flag = td.join("live-usb-zero-write");
        let cmdline = td.join("cmdline");
        fs::write(&cmdline, "console=ttymxc1,115200 quiet\n").unwrap();
        assert!(!is_live_usb_active(&flag, &cmdline));

        fs::write(&cmdline, "console=ttymxc1,115200 mzd_boot.live_usb=1\n").unwrap();
        assert!(is_live_usb_active(&flag, &cmdline));

        fs::write(&cmdline, "console=ttymxc1,115200\n").unwrap();
        fs::write(&flag, "1\n").unwrap();
        assert!(is_live_usb_active(&flag, &cmdline));
        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn stage_preflight_real_statvfs_reclaimable_credit_and_guards() {
        let td = mktemp("preflight");
        let p4 = td.join("p4");
        fs::create_dir_all(&p4).unwrap();
        let no_flag = td.join("no-live-flag");
        let cmdline = td.join("cmdline");
        fs::write(&cmdline, "quiet\n").unwrap();

        // Missing mzd-boot/os/meta.toml fails closed.
        let mut opts = StagePreflightOptions {
            p4_mount: p4.clone(),
            bundle_bytes: 1024,
            proc_mounts_path: None,
            cmdline_path: cmdline.clone(),
            live_usb_flag_path: no_flag.clone(),
        };
        let miss = run_stage_preflight(&opts);
        assert!(!miss.ok);
        assert!(miss.reason.as_deref().unwrap().contains("mzd-boot"));

        // Seed valid Two-Stage p4 + reclaimable staged files.
        seed_p4_layout(&p4);
        fs::write(
            p4.join("mzd-boot/persist/mzd/staged-update.mzd"),
            vec![0u8; 4096],
        )
        .unwrap();
        fs::write(
            p4.join("mzd-boot/persist/mzd/.staged-update.mzd.tmp.99.1"),
            vec![0u8; 2048],
        )
        .unwrap();
        fs::write(p4.join("mzd-boot/staged-update.mzd"), vec![0u8; 1024]).unwrap();

        let rep = run_stage_preflight(&opts);
        assert!(rep.ok, "unexpected preflight failure: {:?}", rep.reason);
        assert_eq!(rep.reclaimable_staged_bytes, 4096 + 2048 + 1024);
        assert_eq!(rep.required_bytes, 4 * 1024 + 32 * MIB);
        assert_eq!(rep.available_bytes, rep.fs_available_bytes + 7168);

        // Live-USB flag rejects even on a valid p4 mount.
        fs::write(&no_flag, "1\n").unwrap();
        let live_rep = run_stage_preflight(&opts);
        assert!(!live_rep.ok);
        assert!(live_rep.reason.as_deref().unwrap().contains("Live-USB"));
        fs::remove_file(&no_flag).unwrap();

        // Explicit proc_mounts rejects RO mount and passes RW ext4 mount.
        let pm = td.join("proc_mounts");
        fs::write(
            &pm,
            format!("/dev/mmcblk0p4 {} ext4 ro 0 0\n", p4.display()),
        )
        .unwrap();
        opts.proc_mounts_path = Some(pm.clone());
        assert!(!run_stage_preflight(&opts).ok);

        fs::write(
            &pm,
            format!("/dev/mmcblk0p4 {} ext4 rw 0 0\n", p4.display()),
        )
        .unwrap();
        assert!(run_stage_preflight(&opts).ok);

        // Symlinked staged-update.mzd fails closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let decoy = td.join("decoy.mzd");
            fs::write(&decoy, b"x").unwrap();
            let staged = p4.join("mzd-boot/persist/mzd/staged-update.mzd");
            fs::remove_file(&staged).unwrap();
            symlink(&decoy, &staged).unwrap();
            let sym_rep = run_stage_preflight(&opts);
            assert!(!sym_rep.ok);
            assert!(sym_rep.reason.as_deref().unwrap().contains("symlink"));
        }

        let _ = fs::remove_dir_all(&td);
    }

    #[test]
    fn last_boot_error_read_clear_truncation_and_symlink_fifo_guards() {
        let td = mktemp("booterr");
        let p4 = td.join("p4");
        seed_p4_layout(&p4);

        assert_eq!(read_last_boot_error(&p4).unwrap(), None);
        assert!(!clear_last_boot_error(&p4).unwrap());

        let err_path = p4.join("mzd-boot/persist/mzd/last-boot-error.txt");
        let big = format!("error_code=E-UPD-VERIFY\ndetail={}", "Z".repeat(5000));
        fs::write(&err_path, &big).unwrap();
        let got = read_last_boot_error(&p4).unwrap().unwrap();
        assert_eq!(got.len(), MAX_LAST_BOOT_ERROR_BYTES);
        assert!(got.starts_with("error_code=E-UPD-VERIFY\n"));

        assert!(clear_last_boot_error(&p4).unwrap());
        assert_eq!(read_last_boot_error(&p4).unwrap(), None);

        // Symlinked last-boot-error.txt fails closed without touching target.
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::symlink;

            let secret = td.join("secret.txt");
            fs::write(&secret, "KEEP").unwrap();
            symlink(&secret, &err_path).unwrap();
            assert!(read_last_boot_error(&p4).is_err());
            assert!(clear_last_boot_error(&p4).is_err());
            assert_eq!(fs::read_to_string(&secret).unwrap(), "KEEP");
            fs::remove_file(&err_path).unwrap();

            // FIFO planted at last-boot-error.txt must reject immediately (O_NONBLOCK) without blocking.
            let c_fifo = CString::new(err_path.as_os_str().as_bytes()).unwrap();
            // SAFETY: Valid NUL-terminated path for mkfifo.
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            assert!(read_last_boot_error(&p4).is_err());
            assert!(clear_last_boot_error(&p4).is_err());
        }

        let _ = fs::remove_dir_all(&td);
    }
}
