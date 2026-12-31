// SPDX-License-Identifier: GPL-3.0-or-later
//! Removable-only `/dev/sd*` USB OS bundle probe for `mzdd`.
//!
//! Safety & performance invariants:
//! - Strictly scans ONLY `/sys/block/sd*` with `removable == "1"` and `size > 0` — NEVER touches
//!   internal eMMC (`mmcblk*`), SPI-NOR (`mtd*`), `loop*`, `ram*`, or non-removable disks.
//! - Fast `< 1 ms` pre-filter (`cmu-boot.toml` or `boot/cmu-boot.toml`) silently ignores music,
//!   charging, and arbitrary FAT32/ext4 USB sticks with negative caching per device identity.
//! - Delegates cryptographic SHA-256 verification to `/bin/mzd-boot verify-bundle --boot-dir <DIR> --json`
//!   (`< 30 ms` typical) and parses its JSON output with a bounded zero-`serde` RFC-8259 parser.
//! - Rejects any relative path traversal (`..`, absolute paths, NUL) fail-closed.

mod json;
mod manifest;
#[cfg(test)]
mod tests;

pub(crate) use manifest::parse_verify_bundle_json;
pub use manifest::{verify_bundle_dir, BootedOsIdentity, VerifiedUsbBundle};

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_SYS_BLOCK_DIR: &str = "/sys/block";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_MZD_BOOT_BIN: &str = "/bin/mzd-boot";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_USB_MOUNT_ROOT: &str = "/run/mzd/usb-bundle";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_USB_FAT32_LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_P3_BOOTED_FILE: &str = "/run/mzd-boot/p3-booted";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const DEFAULT_GUEST_TOML_FILE: &str = "/etc/mzd/guest.toml";

/// Candidate removable USB block partition discovered under `/sys/block/sd*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbBlockCandidate {
    /// Block device name (e.g. `"sda1"` or whole-disk `"sda"`).
    pub dev_name: String,
    /// Stable per-insertion identity key (`"<dev_name>:<major:minor>:<sectors>"`) for negative caching.
    pub device_key: String,
}

/// Returns `true` iff `name` is a strict SCSI/USB disk name (`sd[a-z]+`, never `mmcblk*`/`mtd*`).
pub fn is_usb_sd_disk_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("sd") else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_lowercase())
}

/// Returns `true` iff `part` is a partition name belonging to `disk` (e.g. `"sda1"` for `"sda"`).
pub fn is_usb_sd_partition_of(disk: &str, part: &str) -> bool {
    let Some(suffix) = part.strip_prefix(disk) else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
}

/// Validate that a bundle-relative path (e.g. `"boot/zImage"`) cannot escape its bundle directory.
pub fn is_safe_bundle_rel_path(rel: &str) -> bool {
    if rel.is_empty() || rel.bytes().any(|b| b == 0) {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    let mut saw_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => saw_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    saw_normal
}

/// Validate a lowercase/uppercase 64-hex SHA-256 digest string.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Discover ONLY removable `/sys/block/sd*` USB partitions (never `mmcblk*`, `mtd*`, `loop*`,
/// or non-removable disks). Sorted deterministically by device name.
pub fn list_removable_usb_partitions(sys_block_dir: &Path) -> Vec<UsbBlockCandidate> {
    let Ok(entries) = fs::read_dir(sys_block_dir) else {
        return Vec::new();
    };
    let mut disks: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| is_usb_sd_disk_name(name))
        .collect();
    disks.sort();

    let mut out = Vec::new();
    for disk in disks {
        let disk_dir = sys_block_dir.join(&disk);
        let removable = fs::read_to_string(disk_dir.join("removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        if !removable {
            continue;
        }
        let disk_sectors = fs::read_to_string(disk_dir.join("size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if disk_sectors == 0 {
            continue;
        }

        let mut parts: Vec<String> = fs::read_dir(&disk_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| is_usb_sd_partition_of(&disk, name))
            .collect();
        parts.sort();

        if parts.is_empty() {
            let dev_id = fs::read_to_string(disk_dir.join("dev"))
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            out.push(UsbBlockCandidate {
                device_key: format!("{disk}:{dev_id}:{disk_sectors}"),
                dev_name: disk,
            });
        } else {
            for part in parts {
                let part_dir = disk_dir.join(&part);
                let sectors = fs::read_to_string(part_dir.join("size"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if sectors == 0 {
                    continue;
                }
                let dev_id = fs::read_to_string(part_dir.join("dev"))
                    .map(|s| s.trim().to_owned())
                    .unwrap_or_default();
                out.push(UsbBlockCandidate {
                    device_key: format!("{part}:{dev_id}:{sectors}"),
                    dev_name: part,
                });
            }
        }
    }
    out
}

/// Fast `< 1 ms` pre-filter locating `cmu-boot.toml` at `<mount_dir>` or `<mount_dir>/boot`.
/// Music and non-OS USB drives fail this check immediately without spawning `mzd-boot`.
pub fn find_bundle_manifest_dir(mount_dir: &Path) -> Option<PathBuf> {
    if mount_dir.join("cmu-boot.toml").is_file() {
        return Some(mount_dir.to_path_buf());
    }
    let boot_sub = mount_dir.join("boot");
    if boot_sub.join("cmu-boot.toml").is_file() {
        return Some(boot_sub);
    }
    None
}

pub(super) fn read_regular_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(format!(
            "{} exceeds max size ({} > {max_bytes})",
            path.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    f.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!("{} grew past max size {max_bytes}", path.display()));
    }
    Ok(buf)
}

/// Returns `true` for short-lived internal mountpoints managed by `mzd-diag` or `mzd-persist`
/// that `mzdd` must never adopt as a persistent bundle mount.
pub fn is_ignored_transient_mount(mnt: &str) -> bool {
    mnt == "/mnt/liveusb" || mnt.starts_with("/mnt/liveusb/") || mnt.starts_with("/tmp/mzd-diag-")
}

/// Parse `/proc/mounts` lines into `dev_path -> mount_point` (unescaping `\040` spaces),
/// ignoring transient `/tmp/mzd-diag-*` and `/mnt/liveusb` mountpoints.
pub fn parse_proc_mounts(contents: &str) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    for line in contents.lines() {
        let mut parts = line.split_ascii_whitespace();
        let Some(dev) = parts.next() else {
            continue;
        };
        let Some(mnt) = parts.next() else {
            continue;
        };
        if dev.starts_with("/dev/sd") {
            let unescaped = unescape_mount_path(mnt);
            if is_ignored_transient_mount(&unescaped) {
                continue;
            }
            map.entry(dev.to_owned())
                .or_insert_with(|| PathBuf::from(unescaped));
        }
    }
    map
}

fn unescape_mount_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let v = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(v as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Decide whether `EvtUsbBundleReady.can_install` should be advertised:
/// true on installed Two-Stage cars (`path_a_installed == true`, where factory Mazda Connect is
/// preserved on kernel-RO `p3:/mzd-boot/factory/`) OR when an explicit Split-TOOB backup file
/// verifies cleanly.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn resolve_usb_bundle_can_install(stock_backup: &Path, path_a_installed: bool) -> bool {
    path_a_installed || mzdd_core::power::verify_stock_backup(stock_backup)
}

/// Stateful Linux removable-USB OS bundle monitor with negative caching and read-only mounts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct UsbBundleProbe {
    sys_block_dir: PathBuf,
    mount_root: PathBuf,
    lock_file: PathBuf,
    mzd_boot_bin: PathBuf,
    stock_backup: PathBuf,
    path_a_installed: bool,
    booted_os: BootedOsIdentity,
    negative_cache: HashSet<String>,
    lock_error_logged: bool,
    active: Option<ActiveUsbMount>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct ActiveUsbMount {
    dev_name: String,
    device_key: String,
    mount_point: PathBuf,
    owned_mount: bool,
    verified: VerifiedUsbBundle,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl UsbBundleProbe {
    pub fn new(stock_backup: PathBuf, path_a_installed: bool) -> Self {
        Self::with_booted_os(
            stock_backup,
            path_a_installed,
            BootedOsIdentity::load_default(),
        )
    }

    pub fn with_booted_os(
        stock_backup: PathBuf,
        path_a_installed: bool,
        booted_os: BootedOsIdentity,
    ) -> Self {
        Self {
            sys_block_dir: PathBuf::from(DEFAULT_SYS_BLOCK_DIR),
            mount_root: PathBuf::from(DEFAULT_USB_MOUNT_ROOT),
            lock_file: PathBuf::from(DEFAULT_USB_FAT32_LOCK_FILE),
            mzd_boot_bin: PathBuf::from(DEFAULT_MZD_BOOT_BIN),
            stock_backup,
            path_a_installed,
            booted_os,
            negative_cache: HashSet::new(),
            lock_error_logged: false,
            active: None,
        }
    }

    pub fn has_active_bundle(&self) -> bool {
        self.active.is_some()
    }

    /// Perform one non-blocking removable `/dev/sd*` scan. Returns `Some(change)` ONLY when the
    /// verified bundle presence/identity actually changed (`Some(bundle)` or `None` on unplug).
    pub fn poll_once(&mut self) -> Option<Option<VerifiedUsbBundle>> {
        let candidates = list_removable_usb_partitions(&self.sys_block_dir);
        let live_keys: HashSet<&str> = candidates.iter().map(|c| c.device_key.as_str()).collect();

        // Evict unplugged devices from the negative cache so re-inserting re-probes cleanly.
        self.negative_cache
            .retain(|k| live_keys.contains(k.as_str()));

        // Check whether an already-active bundle was unplugged.
        if let Some(ref cur) = self.active {
            if live_keys.contains(cur.device_key.as_str())
                && Path::new(&cur.verified.info.bundle_dir)
                    .join("cmu-boot.toml")
                    .is_file()
            {
                return None;
            }
            self.release_active_mount();
            return Some(None);
        }

        let can_install = resolve_usb_bundle_can_install(&self.stock_backup, self.path_a_installed);

        for cand in candidates {
            if self.negative_cache.contains(&cand.device_key) {
                continue;
            }
            let dev_path = format!("/dev/{}", cand.dev_name);

            #[cfg(target_os = "linux")]
            let lock_guard = match try_acquire_usb_fat32_lock(&self.lock_file) {
                TryLockResult::Acquired(guard) => {
                    self.lock_error_logged = false;
                    guard
                }
                TryLockResult::Busy => return None,
                TryLockResult::Error(e) => {
                    if !self.lock_error_logged {
                        eprintln!("mzdd: usb_probe deferring ({e})");
                        self.lock_error_logged = true;
                    }
                    return None;
                }
            };

            let existing_mounts = fs::read_to_string("/proc/mounts")
                .map(|s| parse_proc_mounts(&s))
                .unwrap_or_default();

            let (mount_point, owned_mount) = if let Some(mnt) = existing_mounts.get(&dev_path) {
                (mnt.clone(), false)
            } else {
                #[cfg(target_os = "linux")]
                {
                    let target = self.mount_root.join(&cand.dev_name);
                    match linux_mount_ro(&dev_path, &target) {
                        LinuxMountRo::Mounted => (target, true),
                        LinuxMountRo::Busy => {
                            // Transient EBUSY (e.g. device settling or superblock momentarily RW):
                            // retry on a later poll instead of permanently negative-caching.
                            drop(lock_guard);
                            continue;
                        }
                        LinuxMountRo::Failed => {
                            drop(lock_guard);
                            self.negative_cache.insert(cand.device_key);
                            continue;
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    self.negative_cache.insert(cand.device_key);
                    continue;
                }
            };

            let manifest_dir = find_bundle_manifest_dir(&mount_point);
            if manifest_dir.is_none() {
                if owned_mount {
                    #[cfg(target_os = "linux")]
                    linux_umount_clean(&mount_point);
                }
                #[cfg(target_os = "linux")]
                drop(lock_guard);
                self.negative_cache.insert(cand.device_key);
                continue;
            }

            // Release usb-fat32.lock before spawning `mzd-boot verify-bundle` so SHA-256 hashing
            // never stalls `mzd-diag` or `mzd-persist` ACC-OFF bursts.
            #[cfg(target_os = "linux")]
            drop(lock_guard);

            let verified = manifest_dir
                .and_then(|dir| verify_bundle_dir(&self.mzd_boot_bin, &dir, can_install));

            if let Some(bundle) = verified {
                if self.booted_os.matches_bundle(&bundle) {
                    eprintln!(
                        "mzdd: suppressing USB bundle prompt (matches booted OS id={} version={} rootfs_tar_sha256={})",
                        bundle.id.as_deref().unwrap_or(""),
                        bundle.info.version,
                        bundle
                            .rootfs_tar_sha256
                            .as_deref()
                            .or(bundle.initramfs_sha256.as_deref())
                            .unwrap_or(""),
                    );
                    if owned_mount {
                        #[cfg(target_os = "linux")]
                        linux_umount_clean(&mount_point);
                    }
                    self.negative_cache.insert(cand.device_key);
                    continue;
                }
                self.active = Some(ActiveUsbMount {
                    dev_name: cand.dev_name,
                    device_key: cand.device_key,
                    mount_point,
                    owned_mount,
                    verified: bundle.clone(),
                });
                return Some(Some(bundle));
            }

            if owned_mount {
                #[cfg(target_os = "linux")]
                linux_umount_clean(&mount_point);
            }
            self.negative_cache.insert(cand.device_key);
        }

        None
    }

    pub fn release_active_mount(&mut self) {
        if let Some(active) = self.active.take() {
            let _ = &active.dev_name;
            if active.owned_mount {
                #[cfg(target_os = "linux")]
                linux_umount_clean(&active.mount_point);
            }
        }
    }
}

impl Drop for UsbBundleProbe {
    fn drop(&mut self) {
        self.release_active_mount();
    }
}

#[cfg(target_os = "linux")]
struct UsbFat32TryLock {
    file: fs::File,
}

#[cfg(target_os = "linux")]
impl Drop for UsbFat32TryLock {
    fn drop(&mut self) {
        // SAFETY: Release advisory flock on owned open descriptor before close.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(target_os = "linux")]
enum TryLockResult {
    Acquired(UsbFat32TryLock),
    Busy,
    Error(String),
}

#[cfg(target_os = "linux")]
fn try_acquire_usb_fat32_lock(lock_path: &Path) -> TryLockResult {
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            match fs::symlink_metadata(parent) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
                    return TryLockResult::Error(format!(
                        "refusing non-directory or symlink lock parent {}",
                        parent.display()
                    ));
                }
                Ok(_) => {}
                Err(_) => {
                    if let Err(e) = fs::create_dir_all(parent) {
                        return TryLockResult::Error(format!("create {}: {e}", parent.display()));
                    }
                }
            }
        }
    }
    let file = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(lock_path)
    {
        Ok(f) => f,
        Err(e) => return TryLockResult::Error(format!("open {}: {e}", lock_path.display())),
    };
    match file.metadata() {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return TryLockResult::Error(format!(
                "lock path {} is not a regular file",
                lock_path.display()
            ));
        }
        Err(e) => return TryLockResult::Error(format!("stat {}: {e}", lock_path.display())),
    }
    let fd = file.as_raw_fd();
    loop {
        // SAFETY: Valid open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return TryLockResult::Acquired(UsbFat32TryLock { file });
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::EINTR => continue,
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
                return TryLockResult::Busy;
            }
            _ => {
                return TryLockResult::Error(format!(
                    "flock({}, LOCK_EX|LOCK_NB) failed: {err}",
                    lock_path.display()
                ));
            }
        }
    }
}

#[cfg(target_os = "linux")]
enum LinuxMountRo {
    Mounted,
    Busy,
    Failed,
}

#[cfg(target_os = "linux")]
fn linux_mount_ro(dev_path: &str, target: &Path) -> LinuxMountRo {
    use std::ffi::CString;

    if fs::create_dir_all(target).is_err() {
        return LinuxMountRo::Failed;
    }
    let Ok(c_src) = CString::new(dev_path) else {
        return LinuxMountRo::Failed;
    };
    let Ok(c_dst) = CString::new(target.to_string_lossy().as_bytes()) else {
        return LinuxMountRo::Failed;
    };
    let flags = libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let mut saw_busy = false;
    for fstype in ["vfat", "ext4", "ext2"] {
        let Ok(c_fs) = CString::new(fstype) else {
            continue;
        };
        let rc = unsafe {
            libc::mount(
                c_src.as_ptr(),
                c_dst.as_ptr(),
                c_fs.as_ptr(),
                flags,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            return LinuxMountRo::Mounted;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EBUSY) {
            saw_busy = true;
        }
    }
    let _ = fs::remove_dir(target);
    if saw_busy {
        LinuxMountRo::Busy
    } else {
        LinuxMountRo::Failed
    }
}

#[cfg(target_os = "linux")]
fn linux_umount_clean(target: &Path) {
    use std::ffi::CString;

    if let Ok(c_dst) = CString::new(target.to_string_lossy().as_bytes()) {
        unsafe {
            let _ = libc::umount2(c_dst.as_ptr(), libc::MNT_DETACH);
        }
    }
    let _ = fs::remove_dir(target);
}
