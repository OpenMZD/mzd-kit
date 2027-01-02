// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-credential raw BSP diagnostic tar archiver (`mzd-diag --bundle-raw <out.tar>`).
//!
//! Emits a raw, unredacted-except-no-credentials POSIX tar archive containing strictly
//! allowlisted `/tmp` platform & declarative sidecar logs, bounded `dmesg` ring buffer,
//! reachable `mzdctl` snapshots, and previous ACC-OFF `last-shutdown` tail. Never touches
//! Wi-Fi PSKs, SSH private keys, HAP pairing keys, or `/var/lib/greenlight/` secrets.

use crate::collector::{ALLOWLIST_LOGS, SHUTDOWN_TAIL_BASE_ALLOWLIST};
use crate::probes::{
    DEFAULT_STAGE_DIR, RAM_STAGE_FILES, discover_sidecar_log_files,
    read_file_tail_bounded_nofollow, read_kernel_dmesg_tail,
};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_SERVICES_DIR: &str = "/etc/mzd/services.d";
pub const DEFAULT_LAST_SHUTDOWN_DIR: &str = "/mnt/p3-persist/diag-tail/last-shutdown";
pub const DEFAULT_MZDCTL_BIN: &str = "/usr/bin/mzdctl";
pub const DEFAULT_RAW_BUNDLE_MAX_FILE_BYTES: usize = 512 * 1024;

const LIVE_CMD_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CRASH_FILES: usize = 16;
const EXTRA_RAW_LOG_FILES: &[&str] = &["camera-pipe.log", "bt-addr.log"];
const FORBIDDEN_SIDECAR_SUBSTRS: &[&str] = &[
    "key",
    "psk",
    "token",
    "secret",
    "password",
    "passphrase",
    "homekit",
    "shadow",
    "passwd",
];

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configurable source roots and per-file bounds for `mzd-diag --bundle-raw`.
#[derive(Debug, Clone)]
pub struct RawBundleConfig {
    pub tmp_dir: PathBuf,
    pub services_dir: PathBuf,
    pub last_shutdown_dir: PathBuf,
    pub max_file_bytes: usize,
    pub mzdctl_bin: PathBuf,
    pub dmesg_file: Option<PathBuf>,
    pub include_live: bool,
}

impl Default for RawBundleConfig {
    fn default() -> Self {
        Self {
            tmp_dir: PathBuf::from(DEFAULT_STAGE_DIR),
            services_dir: PathBuf::from(DEFAULT_SERVICES_DIR),
            last_shutdown_dir: PathBuf::from(DEFAULT_LAST_SHUTDOWN_DIR),
            max_file_bytes: DEFAULT_RAW_BUNDLE_MAX_FILE_BYTES,
            mzdctl_bin: PathBuf::from(DEFAULT_MZDCTL_BIN),
            dmesg_file: None,
            include_live: true,
        }
    }
}

/// Summary of entries written into the raw BSP tar bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawBundleReport {
    pub entries: Vec<String>,
    pub total_bytes: u64,
}

struct TempTarGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempTarGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct TarCollector {
    builder: tar::Builder<File>,
    seen: HashSet<String>,
    entries: Vec<String>,
    total_bytes: u64,
}

impl TarCollector {
    fn new(file: File) -> Self {
        Self {
            builder: tar::Builder::new(file),
            seen: HashSet::new(),
            entries: Vec::new(),
            total_bytes: 0,
        }
    }

    fn append_bytes(&mut self, tar_path: &str, data: &[u8], mtime: u64) -> Result<(), String> {
        if data.is_empty() || !self.seen.insert(tar_path.to_owned()) {
            return Ok(());
        }
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(tar::EntryType::Regular);
        hdr.set_mode(0o644);
        hdr.set_uid(0);
        hdr.set_gid(0);
        hdr.set_mtime(mtime);
        hdr.set_size(data.len() as u64);
        hdr.set_cksum();
        self.builder
            .append_data(&mut hdr, tar_path, data)
            .map_err(|e| format!("append tar entry `{tar_path}`: {e}"))?;
        self.entries.push(tar_path.to_owned());
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        Ok(())
    }

    fn append_regular_tail(
        &mut self,
        src: &Path,
        tar_path: &str,
        max_bytes: usize,
    ) -> Result<(), String> {
        if self.seen.contains(tar_path) {
            return Ok(());
        }
        let Ok((bytes, mtime)) = read_file_tail_bounded_nofollow(src, max_bytes) else {
            return Ok(());
        };
        self.append_bytes(tar_path, &bytes, mtime)
    }

    fn finish(self) -> Result<(File, RawBundleReport), String> {
        let mut file = self
            .builder
            .into_inner()
            .map_err(|e| format!("finish tar archive: {e}"))?;
        file.flush()
            .map_err(|e| format!("flush tar archive: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("fsync tar archive: {e}"))?;
        Ok((
            file,
            RawBundleReport {
                entries: self.entries,
                total_bytes: self.total_bytes,
            },
        ))
    }
}

fn is_real_dir_nofollow(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
}

fn is_safe_crash_filename(name: &str) -> bool {
    name.starts_with("crash-")
        && name.ends_with(".txt")
        && name.len() <= 96
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_safe_sidecar_log_name(src: &Path) -> Option<String> {
    let raw = src.to_str()?;
    let rel = raw.strip_prefix("/tmp/")?;
    if rel.is_empty()
        || rel.len() > 96
        || rel.contains('/')
        || rel.contains('\\')
        || matches!(rel, "." | "..")
        || !rel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    let lower = rel.to_ascii_lowercase();
    if FORBIDDEN_SIDECAR_SUBSTRS.iter().any(|s| lower.contains(s)) {
        return None;
    }
    Some(rel.to_owned())
}

fn open_temp_tar(out_tar: &Path) -> Result<(PathBuf, File), String> {
    let Some(parent) = out_tar.parent() else {
        return Err(format!("output path has no parent: {}", out_tar.display()));
    };
    let parent_dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    match fs::symlink_metadata(parent_dir) {
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "refusing symlink or non-directory output parent: {}",
                parent_dir.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(parent_dir)
                .map_err(|ce| format!("mkdir {}: {ce}", parent_dir.display()))?;
        }
        Err(e) => return Err(format!("lstat {}: {e}", parent_dir.display())),
    }
    if let Ok(m) = fs::symlink_metadata(out_tar)
        && (m.file_type().is_symlink() || m.file_type().is_dir())
    {
        return Err(format!(
            "refusing symlink or directory output path: {}",
            out_tar.display()
        ));
    }
    let base = out_tar
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("invalid output filename: {}", out_tar.display()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent_dir.join(format!(".{base}.tmp.{}.{seq}", std::process::id()));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|e| format!("create temp tar {}: {e}", tmp_path.display()))?;
    Ok((tmp_path, file))
}

fn collect_tmp_logs(
    tar: &mut TarCollector,
    tmp_dir: &Path,
    sidecar_names: &[String],
    max_file_bytes: usize,
) -> Result<(), String> {
    if !is_real_dir_nofollow(tmp_dir) {
        return Ok(());
    }
    let fixed_logs = ALLOWLIST_LOGS
        .iter()
        .map(|&(_, name)| name)
        .chain(EXTRA_RAW_LOG_FILES.iter().copied());
    for name in fixed_logs {
        tar.append_regular_tail(&tmp_dir.join(name), &format!("logs/{name}"), max_file_bytes)?;
        if name.ends_with(".log") {
            let prev = format!("{name}.prev");
            tar.append_regular_tail(
                &tmp_dir.join(&prev),
                &format!("logs/{prev}"),
                max_file_bytes,
            )?;
        }
    }
    for name in sidecar_names {
        tar.append_regular_tail(&tmp_dir.join(name), &format!("logs/{name}"), max_file_bytes)?;
        if name.ends_with(".log") {
            let prev = format!("{name}.prev");
            tar.append_regular_tail(
                &tmp_dir.join(&prev),
                &format!("logs/{prev}"),
                max_file_bytes,
            )?;
        }
    }
    for &name in RAM_STAGE_FILES {
        if name == "dmesg.txt" {
            continue;
        }
        tar.append_regular_tail(&tmp_dir.join(name), &format!("logs/{name}"), max_file_bytes)?;
    }
    if let Ok(rd) = fs::read_dir(tmp_dir) {
        let mut crashes: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| is_safe_crash_filename(n))
            .collect();
        crashes.sort();
        crashes.truncate(MAX_CRASH_FILES);
        for name in crashes {
            tar.append_regular_tail(
                &tmp_dir.join(&name),
                &format!("logs/{name}"),
                max_file_bytes,
            )?;
        }
    }
    Ok(())
}

fn collect_last_shutdown(
    tar: &mut TarCollector,
    shutdown_dir: &Path,
    sidecar_names: &[String],
    max_file_bytes: usize,
) -> Result<(), String> {
    if !is_real_dir_nofollow(shutdown_dir) {
        return Ok(());
    }
    for &name in SHUTDOWN_TAIL_BASE_ALLOWLIST {
        tar.append_regular_tail(
            &shutdown_dir.join(name),
            &format!("prev-shutdown/{name}"),
            max_file_bytes,
        )?;
    }
    for name in sidecar_names {
        tar.append_regular_tail(
            &shutdown_dir.join(name),
            &format!("prev-shutdown/{name}"),
            max_file_bytes,
        )?;
    }
    Ok(())
}

struct ChildKillGuard(Option<Child>);
impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Execute `prog args` with a strict wall-clock timeout and stdout byte cap, killing and
/// reaping the child if it exceeds `timeout`.
pub fn run_bounded_snapshot_cmd(
    prog: &Path,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(max_bytes as u64).read_to_end(&mut buf);
        buf
    });
    let mut guard = ChildKillGuard(Some(child));
    let start = Instant::now();
    let status = loop {
        let c = guard.0.as_mut()?;
        match c.try_wait() {
            Ok(Some(st)) => {
                let _ = guard.0.take();
                break Some(st);
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };
    drop(guard);
    let buf = reader.join().unwrap_or_default();
    let ok = status.is_some_and(|st| st.success());
    (ok && !buf.is_empty()).then_some(buf)
}

fn collect_live_snapshots(
    tar: &mut TarCollector,
    cfg: &RawBundleConfig,
    now_secs: u64,
) -> Result<(), String> {
    if let Some(ref dmesg_path) = cfg.dmesg_file {
        let (bytes, mtime) = read_file_tail_bounded_nofollow(dmesg_path, cfg.max_file_bytes)
            .map_err(|e| format!("read --dmesg-file {}: {e}", dmesg_path.display()))?;
        tar.append_bytes("snapshots/dmesg.txt", &bytes, mtime)?;
    } else if cfg.include_live
        && let Some(bytes) = read_kernel_dmesg_tail(cfg.max_file_bytes)
    {
        tar.append_bytes("snapshots/dmesg.txt", &bytes, now_secs)?;
    } else if is_real_dir_nofollow(&cfg.tmp_dir) {
        tar.append_regular_tail(
            &cfg.tmp_dir.join("dmesg.txt"),
            "snapshots/dmesg.txt",
            cfg.max_file_bytes,
        )?;
    }

    if cfg.include_live && cfg.mzdctl_bin.is_file() {
        for &(tar_path, args) in &[
            ("snapshots/mzdctl-diag.txt", &["diag"][..]),
            ("snapshots/mzdctl-status.txt", &["status"][..]),
            ("snapshots/mzdctl-bt-info.txt", &["bt", "info"][..]),
        ] {
            if let Some(out) = run_bounded_snapshot_cmd(
                &cfg.mzdctl_bin,
                args,
                LIVE_CMD_TIMEOUT,
                cfg.max_file_bytes,
            ) {
                tar.append_bytes(tar_path, &out, now_secs)?;
            }
        }
    }
    Ok(())
}

/// Emit a raw, zero-credential BSP diagnostic tar archive atomically at `out_tar`.
pub fn write_raw_bundle(out_tar: &Path, cfg: &RawBundleConfig) -> Result<RawBundleReport, String> {
    if cfg.max_file_bytes == 0 {
        return Err("max_file_bytes must be > 0".to_owned());
    }
    let (tmp_path, tmp_file) = open_temp_tar(out_tar)?;
    let mut guard = TempTarGuard {
        path: tmp_path.clone(),
        armed: true,
    };

    let sidecar_names: Vec<String> = discover_sidecar_log_files(&cfg.services_dir)
        .into_iter()
        .filter_map(|(src, _)| is_safe_sidecar_log_name(&src))
        .collect();
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let mut tar = TarCollector::new(tmp_file);
    collect_tmp_logs(&mut tar, &cfg.tmp_dir, &sidecar_names, cfg.max_file_bytes)?;
    collect_last_shutdown(
        &mut tar,
        &cfg.last_shutdown_dir,
        &sidecar_names,
        cfg.max_file_bytes,
    )?;
    collect_live_snapshots(&mut tar, cfg, now_secs)?;

    let (file, report) = tar.finish()?;
    drop(file);
    fs::rename(&tmp_path, out_tar).map_err(|e| {
        format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            out_tar.display()
        )
    })?;
    guard.armed = false;
    Ok(report)
}
