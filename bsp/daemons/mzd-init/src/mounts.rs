// SPDX-License-Identifier: GPL-3.0-or-later
//! Early virtual filesystem mounts, Two-Stage `mmcblk0p4` ext4 RO->RW bind adoption,
//! and tmpfs Mesa 24.0.9 shader cache staging and steady-state sync-back.

use crate::util::{
    MountFlags, RUN_BOOT_DIR, RUN_INIT_DIR, RUN_MZD_DIR, boot_stage, ensure_dir, init_log,
    is_mounted, is_regular, is_symlink, linux_mount, linux_umount, mounts_has_ext4, sync_all_fs,
    write_atomic,
};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const P4_DEV: &str = "/dev/mmcblk0p4";
pub const P4_MNT: &str = "/mnt/p3-persist";
pub const SHADER_PERSIST_DIR: &str = "/var/cache/mesa-shader-cache";
pub const SHADER_TMPFS_DIR: &str = "/tmp/mesa-shader-cache";
pub const SHADER_MAX_BYTES: u64 = 32 * 1024 * 1024;

const P4_BINDS: &[(&str, &str)] = &[
    ("bluetooth", "/var/lib/bluetooth"),
    // Preserved for existing installed cars' `p4:/mzd-boot/persist/carplay/homekit.bin` pairings
    // (`greenlight` compatibility); new Guest-neutral sidecars persist under `/var/lib/mzd/sidecars`.
    ("carplay", "/var/lib/greenlight/carplay"),
    ("mzd", "/var/lib/mzd"),
    ("shaders", SHADER_PERSIST_DIR),
];

#[cfg(target_os = "linux")]
const P4_FLAGS: MountFlags =
    libc::MS_NOATIME | libc::MS_NODIRATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
#[cfg(not(target_os = "linux"))]
const P4_FLAGS: MountFlags = 0;

#[cfg(target_os = "linux")]
const MS_BIND_F: MountFlags = libc::MS_BIND;
#[cfg(not(target_os = "linux"))]
const MS_BIND_F: MountFlags = 0;

#[cfg(target_os = "linux")]
const MS_REMOUNT_F: MountFlags = libc::MS_REMOUNT;
#[cfg(not(target_os = "linux"))]
const MS_REMOUNT_F: MountFlags = 0;

#[cfg(target_os = "linux")]
const MS_RDONLY_F: MountFlags = libc::MS_RDONLY;
#[cfg(not(target_os = "linux"))]
const MS_RDONLY_F: MountFlags = 0;

pub fn mount_early_filesystems() {
    let pm = Path::new("/proc/mounts");
    if !pm.exists() {
        let _ = linux_mount(Some("proc"), Path::new("/proc"), Some("proc"), 0, None);
    }
    for (s, t, f, d) in [
        ("sysfs", "/sys", "sysfs", None),
        ("devtmpfs", "/dev", "devtmpfs", None),
        ("tmpfs", "/run", "tmpfs", Some("size=32M,mode=0755")),
        ("tmpfs", "/tmp", "tmpfs", Some("size=128M,mode=1777")),
        ("tmpfs", "/var", "tmpfs", Some("size=64M,mode=0755")),
        ("tmpfs", "/mnt", "tmpfs", Some("size=4M,mode=0755")),
        ("none", "/sys/kernel/debug", "debugfs", None),
    ] {
        if !is_mounted(Path::new(t), pm) {
            let _ = fs::create_dir_all(t);
            let _ = linux_mount(Some(s), Path::new(t), Some(f), 0, d);
        }
    }
    for (d, m) in [
        ("/dev/pts", 0o755),
        ("/dev/shm", 0o1777),
        (RUN_MZD_DIR, 0o750),
        (RUN_INIT_DIR, 0o700),
        (RUN_BOOT_DIR, 0o755),
        ("/run/dbus", 0o755),
        ("/run/sshd", 0o755),
        ("/var/run/hostapd", 0o755),
        ("/var/lib/bluetooth", 0o700),
        ("/var/lib/greenlight/carplay", 0o700),
        ("/var/lib/mzd/system", 0o700),
        ("/var/lib/mzd/guest", 0o700),
        ("/var/lib/mzd/sidecars", 0o700),
        ("/var/lib/mzd/diag-queue", 0o700),
        ("/var/lib/misc", 0o755),
        (SHADER_PERSIST_DIR, 0o700),
        (SHADER_TMPFS_DIR, 0o700),
        ("/tmp/mzd-guest-logs", 0o755),
        (P4_MNT, 0o700),
        ("/mnt/usb", 0o755),
    ] {
        let _ = ensure_dir(Path::new(d), m, false);
    }
    for (s, t, f) in [
        ("devpts", "/dev/pts", "devpts"),
        ("tmpfs", "/dev/shm", "tmpfs"),
    ] {
        if !is_mounted(Path::new(t), pm) {
            let _ = linux_mount(Some(s), Path::new(t), Some(f), 0, None);
        }
    }
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open("/var/lib/misc/udhcpd.leases");
    if !Path::new("/var/run/dbus").exists() && !is_symlink(Path::new("/var/run/dbus")) {
        let _ = std::os::unix::fs::symlink("/run/dbus", "/var/run/dbus");
    }
}

/// Adopt Stage-1 `/run/mzd-boot/p4-root` (or mount `mmcblk0p4` RO) and bind the 4 persist dirs.
/// Returns `(p4_active, deferred_rw)`.
pub fn mount_p4_persist(live_usb: bool) -> (bool, bool) {
    if live_usb {
        let _ = write_atomic(
            &Path::new(RUN_INIT_DIR).join("live-usb-zero-write"),
            b"1\n",
            0o644,
        );
        return (false, false);
    }
    let p4_ok = fs::symlink_metadata(P4_DEV)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device());
    if !is_regular(&Path::new(RUN_BOOT_DIR).join("p3-booted")) || !p4_ok {
        return (false, false);
    }
    let (mnt, handoff) = (Path::new(P4_MNT), Path::new(RUN_BOOT_DIR).join("p4-root"));
    let raw = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut is_rw = mounts_has_ext4(&raw, P4_DEV, P4_MNT, true);
    if !mounts_has_ext4(&raw, P4_DEV, P4_MNT, false) {
        let h_str = handoff.to_string_lossy();
        if mounts_has_ext4(&raw, P4_DEV, &h_str, false)
            && linux_mount(Some(&h_str), mnt, None, MS_BIND_F, None).is_ok()
        {
            // Clear inherited per-vfsmount MNT_READONLY while leaving SB_RDONLY untouched (0 writes).
            let _ = linux_mount(None, mnt, None, MS_REMOUNT_F | MS_BIND_F | P4_FLAGS, None);
            is_rw = mounts_has_ext4(&raw, P4_DEV, &h_str, true);
            linux_umount(&handoff);
        } else if linux_mount(
            Some(P4_DEV),
            mnt,
            Some("ext4"),
            MS_RDONLY_F | P4_FLAGS,
            None,
        )
        .is_err()
        {
            return (false, false);
        }
    }
    if !is_regular(&mnt.join("mzd-boot/os/meta.toml")) {
        linux_umount(mnt);
        return (false, false);
    }
    let p_root = mnt.join("mzd-boot/persist");
    let required_dirs = [
        "",
        "bluetooth",
        "carplay",
        "mzd",
        "mzd/system",
        "mzd/guest",
        "mzd/sidecars",
        "mzd/diag-queue",
        "shaders",
        "init",
    ];
    if required_dirs.iter().any(|s| !p_root.join(s).is_dir()) && !is_rw {
        is_rw = remount_p4_superblock_rw(mnt);
    }
    if is_rw {
        for s in required_dirs {
            let _ = ensure_dir(&p_root.join(s), 0o700, true);
        }
    }
    for &(s, dst) in P4_BINDS {
        if linux_mount(
            Some(&p_root.join(s).to_string_lossy()),
            Path::new(dst),
            None,
            MS_BIND_F,
            None,
        )
        .is_err()
        {
            for &(_, prev) in P4_BINDS {
                linux_umount(Path::new(prev));
            }
            linux_umount(mnt);
            return (false, false);
        }
    }
    let _ = write_atomic(
        &Path::new(RUN_INIT_DIR).join("p3-persist-active"),
        format!(
            "mnt={P4_MNT}\npersist_dir={}\ndev={P4_DEV}\n",
            p_root.display()
        )
        .as_bytes(),
        0o644,
    );
    if is_rw && verify_p4_all_rw() {
        let _ = write_atomic(&Path::new(RUN_INIT_DIR).join("p4-rw-ready"), b"rw\n", 0o644);
        boot_stage("p3_persist_mounted");
        return (true, false);
    }
    boot_stage("p3_persist_mounted");
    (true, true)
}

fn remount_p4_superblock_rw(mnt: &Path) -> bool {
    let sb = MS_REMOUNT_F | P4_FLAGS;
    let bm = MS_REMOUNT_F | MS_BIND_F | P4_FLAGS;
    if linux_mount(None, mnt, None, sb, Some("commit=1")).is_err()
        && linux_mount(None, mnt, None, sb, None).is_err()
    {
        return false;
    }
    // Always clear per-vfsmount MNT_READONLY on adopted bind mount /mnt/p3-persist itself.
    let _ = linux_mount(None, mnt, None, bm, None);
    let raw = fs::read_to_string("/proc/mounts").unwrap_or_default();
    mounts_has_ext4(&raw, P4_DEV, P4_MNT, true)
}

fn verify_p4_all_rw() -> bool {
    let raw = fs::read_to_string("/proc/mounts").unwrap_or_default();
    mounts_has_ext4(&raw, P4_DEV, P4_MNT, true)
        && P4_BINDS
            .iter()
            .all(|&(_, dst)| mounts_has_ext4(&raw, P4_DEV, dst, true))
}

/// Promote `/mnt/p3-persist` and all 4 bind mounts to `rw`, verifying `/proc/mounts`
/// strictly before stamping `/run/mzd-init/p4-rw-ready`.
pub fn promote_p4_rw() -> bool {
    let mnt = Path::new(P4_MNT);
    if !remount_p4_superblock_rw(mnt) {
        init_log("MZD_P4_RW_PROMOTE_FAIL: superblock or /mnt/p3-persist remount failed");
        return false;
    }
    let bm = MS_REMOUNT_F | MS_BIND_F | P4_FLAGS;
    for &(_, dst) in P4_BINDS {
        if let Err(e) = linux_mount(None, Path::new(dst), None, bm, None) {
            init_log(&format!("MZD_P4_RW_PROMOTE_FAIL: bind remount {dst}: {e}"));
            return false;
        }
    }
    if !verify_p4_all_rw() {
        init_log("MZD_P4_RW_PROMOTE_FAIL: /proc/mounts did not confirm rw on all p4 mounts");
        return false;
    }
    if write_atomic(&Path::new(RUN_INIT_DIR).join("p4-rw-ready"), b"rw\n", 0o644).is_err() {
        return false;
    }
    boot_stage("p4_rw_ready");
    true
}

/// Copy persisted Mesa shader cache files RO -> RW tmpfs (capped at `max_bytes`, symlink-safe).
pub fn stage_mesa_shader_cache(src: &Path, dst: &Path, max_bytes: u64) -> Result<usize, String> {
    ensure_dir(dst, 0o700, false).map_err(|e| e.to_string())?;
    if !src.is_dir() || is_symlink(src) {
        return Ok(0);
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    collect_regular_files(src, Path::new(""), max_bytes, &mut total, &mut files)?;
    let mut copied = 0;
    for (rel, _) in files {
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".tmp") || name.contains(".tmp.") {
            continue;
        }
        let target = dst.join(&rel);
        if let Some(parent) = target.parent() {
            ensure_dir(parent, 0o700, false).map_err(|e| e.to_string())?;
        }
        fs::copy(src.join(&rel), &target).map_err(|e| e.to_string())?;
        copied += 1;
    }
    Ok(copied)
}

/// Zero-write steady-state sync-back from RW tmpfs Mesa cache -> persisted `p4` shaders dir.
pub fn sync_mesa_shader_cache(src: &Path, dst: &Path, max_bytes: u64) -> Result<usize, String> {
    if !src.is_dir() || is_symlink(src) || !dst.is_dir() || is_symlink(dst) {
        return Err("invalid shader cache paths".into());
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    collect_regular_files(src, Path::new(""), max_bytes, &mut total, &mut files)?;
    let (mut copied, mut indices) = (0usize, Vec::new());
    for (rel, sz) in files {
        let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".tmp") || name.contains(".tmp.") {
            continue;
        }
        if name == "index" {
            indices.push((rel, sz));
            continue;
        }
        let dst_file = dst.join(&rel);
        if is_regular(&dst_file) && fs::metadata(&dst_file).is_ok_and(|m| m.len() == sz) {
            continue;
        }
        copy_atomic_0600(&src.join(&rel), &dst_file)?;
        copied += 1;
    }
    let mut idx_copied = 0;
    for (rel, sz) in indices {
        let dst_idx = dst.join(&rel);
        let same = copied == 0
            && is_regular(&dst_idx)
            && fs::metadata(&dst_idx).is_ok_and(|m| m.len() == sz);
        if !same {
            copy_atomic_0600(&src.join(&rel), &dst_idx)?;
            idx_copied += 1;
        }
    }
    if copied > 0 || idx_copied > 0 {
        sync_all_fs();
    }
    Ok(copied + idx_copied)
}

fn collect_regular_files(
    root: &Path,
    rel: &Path,
    max_bytes: u64,
    total: &mut u64,
    out: &mut Vec<(PathBuf, u64)>,
) -> Result<(), String> {
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        let m = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        if m.file_type().is_symlink() {
            return Err(format!("refusing symlink {}", p.display()));
        }
        let child_rel = rel.join(p.file_name().unwrap_or_default());
        if m.file_type().is_dir() {
            collect_regular_files(root, &child_rel, max_bytes, total, out)?;
        } else if m.file_type().is_file() {
            *total = total.saturating_add(m.len());
            if *total > max_bytes {
                return Err(format!("shader cache exceeds cap {max_bytes}"));
            }
            out.push((child_rel, m.len()));
        }
    }
    Ok(())
}

fn copy_atomic_0600(src: &Path, dst: &Path) -> Result<(), String> {
    if is_symlink(dst) || dst.is_dir() {
        return Err("refusing non-regular shader dst".into());
    }
    let parent = dst.parent().ok_or_else(|| "no parent".to_owned())?;
    ensure_dir(parent, 0o700, true).map_err(|e| e.to_string())?;
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("blob");
    let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::copy(src, &tmp).map_err(|e| e.to_string())?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}
