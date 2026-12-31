// SPDX-License-Identifier: GPL-3.0-or-later
//! Symlink-safe fs helpers, Linux mount/reboot wrappers, boot logging, and `/proc/cmdline`.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

pub const RUN_INIT_DIR: &str = "/run/mzd-init";
pub const RUN_MZD_DIR: &str = "/run/mzd";
pub const RUN_BOOT_DIR: &str = "/run/mzd-boot";

static TMP_SEQ: AtomicU32 = AtomicU32::new(1);

#[cfg(target_os = "linux")]
pub type MountFlags = libc::c_ulong;
#[cfg(not(target_os = "linux"))]
pub type MountFlags = u64;

pub fn is_regular(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

pub fn is_symlink(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
}

fn uid_allowed(uid: u32) -> bool {
    // SAFETY: POSIX geteuid(2).
    uid == 0 || uid == unsafe { libc::geteuid() }
}

/// Returns `true` for regular executables AND single-hop BusyBox rootfs applet symlinks
/// (such as `/bin/sh -> busybox`), rejecting traversal and group/world-writable targets.
pub fn is_exec(p: &Path) -> bool {
    let Ok(m) = fs::symlink_metadata(p) else {
        return false;
    };
    if m.file_type().is_file() {
        let mode = m.permissions().mode();
        return (mode & 0o111) != 0;
    }
    if !m.file_type().is_symlink() || !uid_allowed(m.uid()) {
        return false;
    }
    let Ok(target) = fs::read_link(p) else {
        return false;
    };
    let ts = target.to_string_lossy();
    let Some(parent) = p.parent() else {
        return false;
    };
    if ts.is_empty() || ts.split('/').any(|s| s == "..") {
        return false;
    }
    let resolved = if target.is_absolute() {
        let ok = target.starts_with(parent)
            || ["/bin/", "/sbin/", "/usr/bin/", "/usr/sbin/"]
                .iter()
                .any(|pfx| target.starts_with(pfx));
        if !ok {
            return false;
        }
        target
    } else if target.components().count() == 1 {
        parent.join(target)
    } else {
        return false;
    };
    fs::symlink_metadata(&resolved).is_ok_and(|tm| {
        let mode = tm.permissions().mode();
        tm.file_type().is_file()
            && !tm.file_type().is_symlink()
            && uid_allowed(tm.uid())
            && (mode & 0o111) != 0
            && (mode & 0o022) == 0
    })
}

pub fn read_file(p: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)?;
    if !f.metadata()?.file_type().is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut buf = Vec::new();
    f.take(max_bytes as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

pub fn read_first_line(p: &Path, max_bytes: usize) -> Option<String> {
    let bytes = read_file(p, max_bytes).ok()?;
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
}

pub fn ensure_dir(p: &Path, mode: u32, skip_if_matching: bool) -> io::Result<()> {
    if let Ok(m) = fs::symlink_metadata(p) {
        if m.file_type().is_symlink() || !m.file_type().is_dir() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        if !skip_if_matching || (m.permissions().mode() & 0o7777) != mode {
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode));
        }
        return Ok(());
    }
    fs::create_dir_all(p)?;
    if is_symlink(p) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode));
    Ok(())
}

pub fn write_atomic(p: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink() || m.file_type().is_dir()) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let parent = p
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    fs::create_dir_all(parent)?;
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(mode)
        .open(&tmp)?;
    if let Err(e) = f.write_all(data) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    fs::rename(&tmp, p).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub fn write_sysctl(p: &Path, val: &str) -> bool {
    let Ok(mut f) = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)
    else {
        return false;
    };
    f.metadata().is_ok_and(|m| m.file_type().is_file())
        && f.write_all(format!("{val}\n").as_bytes()).is_ok()
}

pub fn init_log(msg: &str) {
    println!("{msg}");
    let p = Path::new("/tmp/init.log");
    if !is_symlink(p)
        && let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(p)
    {
        let _ = writeln!(f, "{msg}");
    }
}

pub fn boot_stage(stage: &str) {
    let raw = fs::read_to_string("/proc/uptime").unwrap_or_default();
    let tok = raw.split_ascii_whitespace().next().unwrap_or("0");
    let (s, frac) = tok.split_once('.').unwrap_or((tok, ""));
    let (mut frac_us, mut mult) = (0u64, 100_000u64);
    for b in frac.bytes().take(6).take_while(u8::is_ascii_digit) {
        frac_us += u64::from(b - b'0') * mult;
        mult /= 10;
    }
    let us = s
        .parse::<u64>()
        .unwrap_or(0)
        .saturating_mul(1_000_000)
        .saturating_add(frac_us);
    init_log(&format!("BOOT_STAGE {stage} {us}"));
}

pub fn run_quiet(bin: &Path, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn run_capture(bin: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn is_mounted(mountpoint: &Path, proc_mounts: &Path) -> bool {
    let s = mountpoint.to_string_lossy();
    let target = if s.len() > 1 {
        s.trim_end_matches('/')
    } else {
        &s
    };
    fs::read_to_string(proc_mounts).is_ok_and(|r| {
        r.lines()
            .any(|l| l.split_ascii_whitespace().nth(1) == Some(target))
    })
}

pub fn mounts_has_ext4(raw: &str, dev: &str, mnt: &str, require_rw: bool) -> bool {
    let target = if mnt.len() > 1 {
        mnt.trim_end_matches('/')
    } else {
        mnt
    };
    raw.lines().any(|l| {
        let mut f = l.split_ascii_whitespace();
        let (Some(d), Some(m), Some(fs), Some(o)) = (f.next(), f.next(), f.next(), f.next()) else {
            return false;
        };
        d == dev && m == target && fs == "ext4" && (!require_rw || o.split(',').any(|x| x == "rw"))
    })
}

pub fn linux_mount(
    src: Option<&str>,
    tgt: &Path,
    fs: Option<&str>,
    flags: MountFlags,
    data: Option<&str>,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let cs = src
            .map(CString::new)
            .transpose()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let ct = CString::new(tgt.to_string_lossy().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let cf = fs
            .map(CString::new)
            .transpose()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let cd = data
            .map(CString::new)
            .transpose()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: Valid NUL-terminated C strings passed to mount(2).
        let rc = unsafe {
            libc::mount(
                cs.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                ct.as_ptr(),
                cf.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                flags,
                cd.as_ref().map_or(std::ptr::null(), |s| s.as_ptr().cast()),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (src, tgt, fs, flags, data, CString::new(""));
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

pub fn linux_umount(tgt: &Path) {
    #[cfg(target_os = "linux")]
    if let Ok(ct) = CString::new(tgt.to_string_lossy().as_bytes()) {
        // SAFETY: Valid NUL-terminated path passed to umount2(2).
        unsafe {
            if libc::umount2(ct.as_ptr(), 0) != 0 {
                libc::umount2(ct.as_ptr(), libc::MNT_DETACH);
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (tgt, CString::new(""));
}

pub fn sync_all_fs() {
    // SAFETY: POSIX sync(2).
    unsafe { libc::sync() };
}

pub fn reboot_system() {
    sync_all_fs();
    #[cfg(target_os = "linux")]
    // SAFETY: Called strictly by PID 1 during shutdown.
    unsafe {
        libc::reboot(libc::RB_AUTOBOOT);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CmdlineOverride {
    #[default]
    Default,
    ForceOn,
    ForceOff,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootCmdline {
    pub live_usb: bool,
    pub camera_diagnostics: bool,
    pub tz_cmdline: Option<String>,
    pub cam_vdic: CmdlineOverride,
    pub mzdd_override: CmdlineOverride,
}

impl BootCmdline {
    pub fn from_file(path: &Path) -> Self {
        fs::read_to_string(path).map_or_else(|_| Self::default(), |s| Self::parse(&s))
    }

    pub fn parse(raw: &str) -> Self {
        let mut c = Self::default();
        for tok in raw.split_ascii_whitespace() {
            match tok {
                "mzd_boot.live_usb=1" => c.live_usb = true,
                "mzd.cam_diag=1" | "MZD_CAMERA_DIAGNOSTICS=1" => c.camera_diagnostics = true,
                "mzd.cam_vdic=1" | "MZD_CAM_VDIC=1" => c.cam_vdic = CmdlineOverride::ForceOn,
                "mzd.cam_vdic=0" | "MZD_CAM_VDIC=0" => c.cam_vdic = CmdlineOverride::ForceOff,
                "mzd.mzdd=0" | "MZD_MZDD=0" => c.mzdd_override = CmdlineOverride::ForceOff,
                "mzd.mzdd=1" | "MZD_MZDD=1" => c.mzdd_override = CmdlineOverride::ForceOn,
                _ => {
                    if let Some((k, v)) = tok.split_once('=')
                        && k == "mzd.tz"
                        && validate_posix_tz(v)
                    {
                        c.tz_cmdline = Some(v.to_owned());
                    }
                }
            }
        }
        c
    }

    pub fn should_launch_mzdd(&self, disabled_marker: &Path, guest_mzdd: bool) -> bool {
        match self.mzdd_override {
            CmdlineOverride::ForceOff => false,
            CmdlineOverride::ForceOn => true,
            CmdlineOverride::Default => !is_regular(disabled_marker) && guest_mzdd,
        }
    }
}

pub fn validate_posix_tz(tz: &str) -> bool {
    !tz.is_empty()
        && tz.len() <= 64
        && !tz.starts_with(['/', '-'])
        && !tz.contains("..")
        && tz.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b',' | b'.' | b':' | b'/' | b'-')
        })
}
