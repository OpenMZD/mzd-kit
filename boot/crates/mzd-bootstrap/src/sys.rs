// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock Linux 3.0.35 hardware safety guards (FMVSS 111 Reverse, 11.0 V battery floor),
//! SHA-256 verification, `/proc/mounts` queries, atomic directory locks, and USB logging.

use anyhow::{Context, Result, bail};
use mzd_boot_kexec::toob::{
    BootloaderPreflightReport, read_regular_bounded, read_virtual_file_bounded,
    verify_bootloader_preflight_ro,
};
use mzd_boot_layout::MIN_SAFE_BATTERY_MV;
use mzd_boot_layout::sha256::{Digest, Sha256};
use mzd_carrier::platform::{parse_gpio_value, resolve_gpio_active_low};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Minimum safe 12 V automotive rail in microvolts (`11.0 V`, single SSOT from `mzd-boot-layout`).
pub const MIN_SAFE_BATTERY_UV: u64 = MIN_SAFE_BATTERY_MV as u64 * 1_000;
pub const MAX_SUMS_BYTES: u64 = 64 * 1024;

pub fn ignore_sighup() {
    #[cfg(unix)]
    // SAFETY: Setting `SIGHUP` disposition to `SIG_IGN` is POSIX-defined and async-signal-safe.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

pub fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

pub fn is_dir_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

pub fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

pub fn sha256_bytes(bytes: &[u8]) -> Digest {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize()
}

pub fn sha256_file(path: &Path) -> Result<Digest> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

/// Fail-closed single-entry SHA256SUMS verification against a staged file on disk.
pub fn verify_single_sha256sum(
    sums_path: &Path,
    expected_name: &str,
    staged_file: &Path,
) -> Result<String> {
    if !is_regular_non_symlink(sums_path) {
        bail!("missing or symlinked SHA256SUMS: {}", sums_path.display());
    }
    let raw = read_regular_bounded(sums_path, MAX_SUMS_BYTES)
        .map_err(|e| anyhow::anyhow!("read SHA256SUMS: {e}"))?;
    let text = std::str::from_utf8(&raw).context("SHA256SUMS is not valid UTF-8")?;

    let mut expected_hex: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(hash), Some(fname), None) = (parts.next(), parts.next(), parts.next()) else {
            bail!("malformed SHA256SUMS line");
        };
        if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            bail!("malformed SHA256SUMS digest for '{fname}'");
        }
        if fname != expected_name {
            bail!("unexpected SHA256SUMS entry '{fname}' (expected only '{expected_name}')");
        }
        if expected_hex.replace(hash.to_string()).is_some() {
            bail!("duplicate SHA256SUMS entry for '{expected_name}'");
        }
    }
    let expected =
        expected_hex.with_context(|| format!("SHA256SUMS missing entry for '{expected_name}'"))?;
    let actual = sha256_file(staged_file)?.to_hex();
    if actual != expected {
        bail!("SHA-256 mismatch for {expected_name} (expected={expected} got={actual})");
    }
    Ok(actual)
}

/// Copy `src` to a freshly created `0700` file at `dst` without following symlinks.
pub fn copy_file_mode_0700(src: &Path, dst: &Path) -> Result<()> {
    if is_symlink(dst) || dst.is_dir() {
        bail!("refusing symlink or dir at {}", dst.display());
    }
    let _ = fs::remove_file(dst);
    let mut reader = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o700);
    let mut writer = opts
        .open(dst)
        .with_context(|| format!("create {}", dst.display()))?;
    io::copy(&mut reader, &mut writer).with_context(|| format!("copy to {}", dst.display()))?;
    writer.flush()?;
    Ok(())
}

/// FMVSS 111 Reverse check (`true` = Reverse engaged or fail-closed, `false` = clear).
pub fn is_reverse_engaged(override_path: Option<&Path>, root: &Path, fail_closed: bool) -> bool {
    let candidates: Vec<(PathBuf, bool)> = match override_path {
        Some(p) => vec![(p.to_path_buf(), true)],
        None => vec![
            (root.join("sys/class/gpio/Reverse/value"), true),
            (root.join("sys/devices/virtual/gpio/Reverse/value"), true),
            (root.join("sys/class/gpio/gpio43/value"), false),
        ],
    };
    for (path, default_active_low) in candidates {
        let Ok(raw) = read_virtual_file_bounded(&path, 16) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&raw) else {
            return true;
        };
        let Ok(active_low) = resolve_gpio_active_low(&path, default_active_low, None) else {
            return true;
        };
        return parse_gpio_value(text, active_low).unwrap_or(true);
    }
    fail_closed
}

/// Automotive 12 V rail floor (`>= 11.0 V` / `11_000_000 uV`).
pub fn check_battery_voltage(override_path: Option<&Path>, root: &Path) -> Result<()> {
    let volt_file = override_path.map(Path::to_path_buf).or_else(|| {
        let mut entries: Vec<PathBuf> = fs::read_dir(root.join("sys/class/power_supply"))
            .ok()?
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        entries
            .into_iter()
            .map(|p| p.join("voltage_now"))
            .find(|c| is_regular_non_symlink(c))
    });
    let Some(path) = volt_file else {
        return Ok(());
    };
    let raw = read_virtual_file_bounded(&path, 32)
        .map_err(|e| anyhow::anyhow!("read battery voltage {}: {e}", path.display()))?;
    let uv: u64 = std::str::from_utf8(&raw)
        .context("non-UTF-8 battery voltage")?
        .trim()
        .parse()
        .context("invalid battery voltage microvolts")?;
    if uv < MIN_SAFE_BATTERY_UV {
        bail!("battery voltage {uv} uV below {MIN_SAFE_BATTERY_UV} uV floor");
    }
    Ok(())
}

/// Hardcoded Stock Linux `3.0.35` kernel symbol addresses required by `oc_kexec_jump.ko`
/// (verified verbatim in `bsp/mazda-gen1/kexec/oc_kexec_jump.c` and Stock `74.00.324A` `vmlinux`).
/// `printk` is `0x8035_0534` on all `74.x` regions (NA/EU/4A/JP) and `0x8035_020c` on `70.00.367A`;
/// the remaining 8 symbols are bit-identical across `70.00.367A` and all `74.x` regions.
const OC_KEXEC_PRINTK_ADDRS: [u32; 2] = [0x8035_0534, 0x8035_020c];
const OC_KEXEC_REQUIRED_KSYMS: [(&str, u32); 8] = [
    ("__arm_ioremap", 0x8004_f3e4),
    ("__iounmap", 0x8004_f174),
    ("__copy_from_user", 0x801a_df10),
    ("smp_send_stop", 0x8004_c3a4),
    ("setup_mm_for_reboot", 0x8004_f0d8),
    ("v7_flush_kern_cache_all", 0x8005_09cc),
    ("l2x0_flush_all", 0x8005_1374),
    ("l2x0_disable", 0x8005_1324),
];

/// Fail-closed pre-`insmod oc_kexec_jump.ko` Stock kernel ABI gate: streams `<root>/proc/kallsyms`
/// (heap-allocated 8 KiB reader, safe within Stock `3.0.35`'s `128 KiB` `RLIMIT_STACK`) and
/// requires an exact match for all 9 `oc_kexec_jump.c` kernel text symbol addresses.
pub fn verify_stock_kernel_compatible(root: &Path) -> Result<()> {
    let kallsyms_path = root.join("proc/kallsyms");
    if is_symlink(&kallsyms_path) {
        bail!("refusing symlink {}", kallsyms_path.display());
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let file = opts
        .open(&kallsyms_path)
        .with_context(|| format!("open {} for Stock kernel ABI gate", kallsyms_path.display()))?;

    let mut reader = BufReader::with_capacity(8 * 1024, file);
    let mut line = String::with_capacity(128);
    let mut printk_ok = false;
    let mut matched_mask: u16 = 0;
    let all_required_mask: u16 = (1u16 << OC_KEXEC_REQUIRED_KSYMS.len()) - 1;

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .with_context(|| format!("read {}", kallsyms_path.display()))?;
        if n == 0 {
            break;
        }
        let mut parts = line.split_whitespace();
        let (Some(addr_hex), Some(sym_type), Some(sym_name), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if sym_type != "T" && sym_type != "t" {
            continue;
        }
        if sym_name == "printk" {
            let addr = u32::from_str_radix(addr_hex, 16)
                .with_context(|| format!("invalid printk address `{addr_hex}` in kallsyms"))?;
            if !OC_KEXEC_PRINTK_ADDRS.contains(&addr) {
                bail!(
                    "incompatible Stock kernel: printk=0x{addr:08x} (expected 0x{:08x} or 0x{:08x})",
                    OC_KEXEC_PRINTK_ADDRS[0],
                    OC_KEXEC_PRINTK_ADDRS[1]
                );
            }
            printk_ok = true;
        } else if let Some((idx, &(_, expected))) = OC_KEXEC_REQUIRED_KSYMS
            .iter()
            .enumerate()
            .find(|(_, (name, _))| *name == sym_name)
        {
            let addr = u32::from_str_radix(addr_hex, 16)
                .with_context(|| format!("invalid {sym_name} address `{addr_hex}` in kallsyms"))?;
            if addr != expected {
                bail!(
                    "incompatible Stock kernel: {sym_name}=0x{addr:08x} (expected 0x{expected:08x})"
                );
            }
            matched_mask |= 1u16 << idx;
        }
        if printk_ok && matched_mask == all_required_mask {
            return Ok(());
        }
    }

    if !printk_ok {
        bail!("incompatible Stock kernel: missing printk in /proc/kallsyms");
    }
    let missing: Vec<&str> = OC_KEXEC_REQUIRED_KSYMS
        .iter()
        .enumerate()
        .filter(|(idx, _)| (matched_mask & (1u16 << idx)) == 0)
        .map(|(_, (name, _))| *name)
        .collect();
    bail!(
        "incompatible Stock kernel: missing required symbols in /proc/kallsyms: {}",
        missing.join(", ")
    );
}

/// Single canonical read-only SPI-NOR bootloader allowlist check (`mtd0..mtd3`) under `root`.
pub fn verify_live_bootloader_allowlist(root: &Path) -> Result<BootloaderPreflightReport> {
    let report = verify_bootloader_preflight_ro(
        &root.join("dev/mtd0"),
        &root.join("dev/mtd1"),
        &root.join("dev/mtd2"),
        &root.join("dev/mtd3"),
    )
    .map_err(|e| anyhow::anyhow!("SPI-NOR mtd0..mtd3 preflight read failed: {e}"))?;
    if !report.all_allowlisted() {
        let detail = report
            .mismatch_summary()
            .unwrap_or_else(|| "unrecognized SPI-NOR bootloader".to_string());
        bail!("SPI-NOR bootloader allowlist rejected: {detail}");
    }
    Ok(report)
}

/// Read-only check verifying Stock Mazda Connect CMU rootfs markers and firmware version.
pub fn verify_cmu_rootfs(root: &Path) -> Result<String> {
    let stage1 = root.join("jci/scripts/stage_1.sh");
    if !is_regular_non_symlink(&stage1) {
        bail!(
            "not a Mazda Connect CMU rootfs (missing {})",
            stage1.display()
        );
    }
    let ver_ini = root.join("jci/version.ini");
    if !is_regular_non_symlink(&ver_ini) {
        bail!("missing {} (refusing unknown host)", ver_ini.display());
    }
    for line in fs::read_to_string(&ver_ini).unwrap_or_default().lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if matches!(k.trim(), "JCI_SW_VER" | "JCI_SWI_VERSION") {
            let cleaned: String = v
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '"')
                .collect();
            if !cleaned.is_empty() {
                return Ok(cleaned);
            }
        }
    }
    Ok("unknown".to_string())
}

pub fn mount_has_opt(proc_mounts: &Path, target: &str, opt: &str) -> bool {
    let Ok(text) = fs::read_to_string(proc_mounts) else {
        return false;
    };
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let (_, mp, _, opts) = (cols.next()?, cols.next()?, cols.next()?, cols.next()?);
            (mp == target).then_some(opts)
        })
        .next_back()
        .is_some_and(|opts| opts.split(',').any(|o| o == opt))
}

fn remount(target: &Path, rw: bool) -> Result<()> {
    let mode = if rw { "remount,rw" } else { "remount,ro" };
    let status = Command::new("mount")
        .args(["-o", mode])
        .arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("mount -o {mode} {}", target.display()))?;
    if !status.success() {
        bail!("mount -o {mode} {} failed ({status})", target.display());
    }
    Ok(())
}

/// Temporarily remount a read-only FAT32 USB mount RW for log flush or carrier quiesce
/// (never touches Stock `/` rootfs).
pub fn remount_usb_rw_if_ro(
    usb_dir: &Path,
    live_cmu: bool,
    no_remount: bool,
) -> Result<RemountRoGuard> {
    if live_cmu
        && !no_remount
        && is_live_usb_mount(usb_dir)
        && usb_dir
            .to_str()
            .is_some_and(|s| mount_has_opt(Path::new("/proc/mounts"), s, "ro"))
    {
        return RemountRoGuard::remount_rw(usb_dir.to_path_buf());
    }
    Ok(RemountRoGuard::noop())
}

pub fn ensure_data_persist_rw(proc_mounts: &Path, mp: &Path) {
    if mp
        .to_str()
        .is_some_and(|s| mount_has_opt(proc_mounts, s, "ro"))
    {
        let _ = remount(mp, true);
    }
}

pub fn sync_fs() {
    #[cfg(unix)]
    // SAFETY: POSIX `sync(2)` takes no arguments and always succeeds.
    unsafe {
        libc::sync();
    }
}

pub fn is_live_usb_mount(dir: &Path) -> bool {
    matches!(
        dir.to_str(),
        Some("/tmp/mnt/sda1" | "/tmp/mnt/sdb1" | "/tmp/mnt/sdc1" | "/tmp/mnt/sdd1")
    )
}

pub fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: `kill(pid, 0)` only checks process existence without delivering a signal.
        if unsafe { libc::kill(pid, 0) } != 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return false;
        }
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && stat
                .rsplit_once(')')
                .is_some_and(|(_, tail)| tail.trim_start().starts_with('Z'))
        {
            return false;
        }
        true
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Atomic directory lock guard (works on Stock Linux 3.0.35 without `flock`).
pub struct DirLock {
    path: PathBuf,
    owned: bool,
}

impl DirLock {
    pub fn try_acquire(path: &Path, reclaim_dead_pid: bool) -> Option<Self> {
        if is_symlink(path) {
            return None;
        }
        if fs::create_dir(path).is_ok() {
            return Some(Self::adopt(path.to_path_buf()));
        }
        if reclaim_dead_pid {
            let pid_file = path.join("pid");
            if is_regular_non_symlink(&pid_file)
                && fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .is_some_and(|old_pid| !is_pid_alive(old_pid))
            {
                let _ = fs::remove_file(&pid_file);
                let _ = fs::remove_dir(path);
                if fs::create_dir(path).is_ok() {
                    return Some(Self::adopt(path.to_path_buf()));
                }
            }
        }
        None
    }

    pub fn adopt(path: PathBuf) -> Self {
        let lock = Self { path, owned: true };
        let _ = fs::write(lock.path.join("pid"), format!("{}\n", std::process::id()));
        lock
    }

    pub fn release_ownership(&mut self) {
        self.owned = false;
    }

    /// Record the spawned child's PID in `lock/pid` before dropping ownership so a concurrent
    /// caller never sees the exiting parent's dead PID and reclaims an active detached lock.
    pub fn handoff_to_pid(&mut self, child_pid: u32) {
        let _ = fs::write(self.path.join("pid"), format!("{child_pid}\n"));
        self.owned = false;
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        if self.owned {
            let _ = fs::remove_file(self.path.join("pid"));
            let _ = fs::remove_dir(&self.path);
        }
    }
}

/// RAII remount-RO guard for FAT32 USB mounts.
pub struct RemountRoGuard {
    target: Option<PathBuf>,
}

impl RemountRoGuard {
    pub fn remount_rw(target: PathBuf) -> Result<Self> {
        remount(&target, true)?;
        Ok(Self {
            target: Some(target),
        })
    }

    pub fn noop() -> Self {
        Self { target: None }
    }
}

impl Drop for RemountRoGuard {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            sync_fs();
            let _ = remount(&target, false);
        }
    }
}

/// Buffered RAM log that flushes cleanly onto FAT32 USB (handling `ro` remount on Stock 74.00.324A+).
pub struct UsbLog {
    usb_dir: PathBuf,
    live_cmu: bool,
    no_remount: bool,
    mirror_path: Option<PathBuf>,
    lines: Vec<String>,
}

impl UsbLog {
    pub fn new(
        usb_dir: PathBuf,
        live_cmu: bool,
        no_remount: bool,
        mirror_path: Option<PathBuf>,
    ) -> Self {
        if let Some(m) = &mirror_path
            && !is_symlink(m)
            && !m.is_dir()
        {
            let _ = File::create(m);
        }
        Self {
            usb_dir,
            live_cmu,
            no_remount,
            mirror_path,
            lines: Vec::new(),
        }
    }

    pub fn log(&mut self, msg: impl AsRef<str>) {
        let s = msg.as_ref();
        println!("{s}");
        self.lines.push(s.to_string());
        if let Some(m) = &self.mirror_path
            && !is_symlink(m)
            && !m.is_dir()
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(m)
        {
            let _ = writeln!(f, "{s}");
        }
    }

    pub fn flush(&mut self) {
        if self.lines.is_empty() || !is_dir_non_symlink(&self.usb_dir) {
            return;
        }
        let log_file = self.usb_dir.join("mzd-bootstrap-install.log");
        if is_symlink(&log_file) || log_file.is_dir() {
            return;
        }
        let _guard = remount_usb_rw_if_ro(&self.usb_dir, self.live_cmu, self.no_remount).ok();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_file) {
            for line in &self.lines {
                let _ = writeln!(f, "{line}");
            }
            let _ = f.flush();
        }
        if self.live_cmu {
            sync_fs();
        }
        self.lines.clear();
    }
}

impl Drop for UsbLog {
    fn drop(&mut self) {
        self.flush();
    }
}

pub fn set_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {mode:o} {}", path.display()))?;
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Cryptographically random 32-hex lowercase CSRF token from `/dev/urandom`.
pub fn random_token_32hex() -> Result<String> {
    let mut buf = [0u8; 16];
    File::open("/dev/urandom")
        .context("open /dev/urandom")?
        .read_exact(&mut buf)
        .context("read /dev/urandom")?;
    let mut out = String::with_capacity(32);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_gpio_polarity_and_fail_closed() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-rev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rev_dir = dir.join("sys/class/gpio/Reverse");
        fs::create_dir_all(&rev_dir)?;
        fs::write(rev_dir.join("active_low"), "1\n")?;
        fs::write(rev_dir.join("value"), "1\n")?;
        assert!(!is_reverse_engaged(None, &dir, true));
        fs::write(rev_dir.join("value"), "0\n")?;
        assert!(is_reverse_engaged(None, &dir, true));
        fs::write(rev_dir.join("value"), "corrupt\n")?;
        assert!(is_reverse_engaged(None, &dir, false));

        let empty = dir.join("empty");
        fs::create_dir_all(&empty)?;
        assert!(is_reverse_engaged(None, &empty, true));
        assert!(!is_reverse_engaged(None, &empty, false));
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn battery_voltage_floor_and_dirlock_handoff() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-volt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ps = dir.join("sys/class/power_supply/bat0");
        fs::create_dir_all(&ps)?;
        fs::write(ps.join("voltage_now"), "10999999\n")?;
        assert!(check_battery_voltage(None, &dir).is_err());
        fs::write(ps.join("voltage_now"), "11000000\n")?;
        assert!(check_battery_voltage(None, &dir).is_ok());

        let lock_path = dir.join("handoff.lock");
        let mut lock = DirLock::try_acquire(&lock_path, true).context("acquire lock")?;
        let my_pid = std::process::id();
        lock.handoff_to_pid(my_pid);
        drop(lock);
        assert!(lock_path.is_dir());
        assert_eq!(
            fs::read_to_string(lock_path.join("pid"))?.trim(),
            my_pid.to_string()
        );
        assert!(DirLock::try_acquire(&lock_path, true).is_none());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn stock_kernel_kallsyms_gate_accepts_74x_and_70_367a_and_rejects_older_under_128kib_stack()
    -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-ksym-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proc"))?;
        fs::create_dir_all(dir.join("dev"))?;

        let make_kallsyms = |printk_hex: &str, l2_disable_hex: &str| -> String {
            format!(
                "80008000 T stext\n\
                 8004c3a4 T smp_send_stop\n\
                 8004f0d8 T setup_mm_for_reboot\n\
                 8004f174 T __iounmap\n\
                 8004f3e4 T __arm_ioremap\n\
                 800509cc T v7_flush_kern_cache_all\n\
                 {l2_disable_hex} t l2x0_disable\n\
                 80051374 t l2x0_flush_all\n\
                 801adf10 T __copy_from_user\n\
                 {printk_hex} T printk\n"
            )
        };

        // 74.x (NA/EU/4A bit-identical vmlinux) -> PASS under 128 KiB Stock stack.
        fs::write(
            dir.join("proc/kallsyms"),
            make_kallsyms("80350534", "80051324"),
        )?;
        let root_74 = dir.clone();
        std::thread::Builder::new()
            .name("bs-ksym-128k".to_string())
            .stack_size(128 * 1024)
            .spawn(move || verify_stock_kernel_compatible(&root_74))
            .expect("spawn 128 KiB thread")
            .join()
            .expect("128 KiB thread panicked")?;

        // 70.00.367A EU (printk @ 0x8035020c) -> PASS.
        fs::write(
            dir.join("proc/kallsyms"),
            make_kallsyms("8035020c", "80051324"),
        )?;
        verify_stock_kernel_compatible(&dir)?;

        // Older v55 / v59 / early v70 (shifted printk or shifted l2x0_disable) -> FAIL CLOSED.
        fs::write(
            dir.join("proc/kallsyms"),
            make_kallsyms("8034a100", "80051324"),
        )?;
        assert!(verify_stock_kernel_compatible(&dir).is_err());

        fs::write(
            dir.join("proc/kallsyms"),
            make_kallsyms("80350534", "80051200"),
        )?;
        assert!(verify_stock_kernel_compatible(&dir).is_err());

        // kptr_restrict zeroed addresses or missing /proc/kallsyms -> FAIL CLOSED.
        fs::write(
            dir.join("proc/kallsyms"),
            make_kallsyms("00000000", "00000000"),
        )?;
        assert!(verify_stock_kernel_compatible(&dir).is_err());

        fs::remove_file(dir.join("proc/kallsyms"))?;
        assert!(verify_stock_kernel_compatible(&dir).is_err());

        // Unrecognized SPI-NOR mtd0..mtd3 fails closed cleanly inside 128 KiB stack.
        fs::write(dir.join("dev/mtd0"), vec![0xaa; 64 * 1024])?;
        fs::write(dir.join("dev/mtd1"), [0xffu8; 4])?;
        fs::write(dir.join("dev/mtd2"), vec![0xbb; 128 * 1024])?;
        fs::write(dir.join("dev/mtd3"), vec![0xcc; 128 * 1024])?;
        let root_mtd = dir.clone();
        let mtd_res = std::thread::Builder::new()
            .name("bs-mtd-128k".to_string())
            .stack_size(128 * 1024)
            .spawn(move || verify_live_bootloader_allowlist(&root_mtd))
            .expect("spawn 128 KiB thread")
            .join()
            .expect("128 KiB thread panicked");
        assert!(mtd_res.is_err());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
