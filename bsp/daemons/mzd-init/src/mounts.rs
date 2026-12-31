// SPDX-License-Identifier: GPL-3.0-or-later
//! Early virtual filesystem mounts and Two-Stage `mmcblk0p4` ext4 RO->RW bind adoption.

use crate::util::{
    RUN_BOOT_DIR, RUN_INIT_DIR, RUN_MZD_DIR, boot_stage, ensure_dir, is_mounted, is_regular,
    is_symlink, linux_mount, linux_umount, mounts_has_ext4, write_atomic,
};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

pub const P4_DEV: &str = "/dev/mmcblk0p4";
pub const P4_MNT: &str = "/mnt/p3-persist";

const P4_BINDS: &[(&str, &str)] = &[
    ("bluetooth", "/var/lib/bluetooth"),
    ("carplay", "/var/lib/greenlight/carplay"),
    ("mzd", "/var/lib/mzd"),
    ("shaders", "/var/cache/mesa-shader-cache"),
];

#[cfg(target_os = "linux")]
const P4_FLAGS: u64 =
    (libc::MS_NOATIME | libc::MS_NODIRATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC)
        as u64;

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
        ("/var/lib/misc", 0o755),
        ("/var/cache/mesa-shader-cache", 0o700),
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
        #[cfg(target_os = "linux")]
        let (bf, rof) = (libc::MS_BIND as u64, (libc::MS_RDONLY as u64) | P4_FLAGS);
        #[cfg(not(target_os = "linux"))]
        let (bf, rof) = (0u64, 0u64);
        let h_str = handoff.to_string_lossy();
        if mounts_has_ext4(&raw, P4_DEV, &h_str, false)
            && linux_mount(Some(&h_str), mnt, None, bf, None).is_ok()
        {
            is_rw = mounts_has_ext4(&raw, P4_DEV, &h_str, true);
            linux_umount(&handoff);
        } else if linux_mount(Some(P4_DEV), mnt, Some("ext4"), rof, None).is_err() {
            return (false, false);
        }
    }
    if !is_regular(&mnt.join("mzd-boot/os/meta.toml")) {
        linux_umount(mnt);
        return (false, false);
    }
    let p_root = mnt.join("mzd-boot/persist");
    if P4_BINDS.iter().any(|(s, _)| !p_root.join(s).is_dir()) && !is_rw {
        is_rw = promote_p4_rw();
    }
    if is_rw {
        for s in [
            "",
            "bluetooth",
            "carplay",
            "mzd",
            "mzd/system",
            "mzd/guest",
            "shaders",
            "init",
        ] {
            let _ = ensure_dir(&p_root.join(s), 0o700, true);
        }
    }
    #[cfg(target_os = "linux")]
    let bf = libc::MS_BIND as u64;
    #[cfg(not(target_os = "linux"))]
    let bf = 0u64;
    for &(s, dst) in P4_BINDS {
        let _ = linux_mount(
            Some(&p_root.join(s).to_string_lossy()),
            Path::new(dst),
            None,
            bf,
            None,
        );
    }
    let _ = write_atomic(
        &Path::new(RUN_INIT_DIR).join("p3-persist-active"),
        format!("mnt={P4_MNT}\ndev={P4_DEV}\n").as_bytes(),
        0o644,
    );
    if is_rw {
        let _ = write_atomic(&Path::new(RUN_INIT_DIR).join("p4-rw-ready"), b"rw\n", 0o644);
    }
    boot_stage("p3_persist_mounted");
    (true, !is_rw)
}

pub fn promote_p4_rw() -> bool {
    #[cfg(target_os = "linux")]
    let (sb, bm) = (
        (libc::MS_REMOUNT as u64) | P4_FLAGS,
        (libc::MS_REMOUNT | libc::MS_BIND) as u64 | P4_FLAGS,
    );
    #[cfg(not(target_os = "linux"))]
    let (sb, bm) = (0u64, 0u64);
    let mnt = Path::new(P4_MNT);
    if linux_mount(None, mnt, None, sb, Some("commit=1")).is_err()
        && linux_mount(None, mnt, None, sb, None).is_err()
    {
        return false;
    }
    for &(_, dst) in P4_BINDS {
        let _ = linux_mount(None, Path::new(dst), None, bm, None);
    }
    let _ = write_atomic(&Path::new(RUN_INIT_DIR).join("p4-rw-ready"), b"rw\n", 0o644);
    boot_stage("p4_rw_ready");
    true
}
