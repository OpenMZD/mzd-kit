// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock 3.0.35 block/mount helpers and [`StockPathAOps`] implementation for `path-a-uninstall`.

use mzd_boot_layout::recovery::{RecoveryOperation, RecoveryStage, load_recovery_journal};
use mzd_boot_layout::{
    DiskGeometry, FSCK_RELFS_BIN, MKFS_RELFS_BIN, RELFS_BULK_RESTORE_MOUNT_OPTS,
    build_fsck_relfs_args, build_mkfs_relfs_args, validate_relfs_mount_opts,
};
#[cfg(target_os = "linux")]
use option_a2_ffx00::blkpg;
use option_a2_ffx00::path_a::{
    PathAOps, PathAProgressPhase, ProgressEmitKind, ProgressEmitThrottle,
};
use option_a2_ffx00::{OptionA2Error, WriteSafetyAuth};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
#[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
const CLI_O_NOFOLLOW: i32 = 0o100000;
#[cfg(target_os = "linux")]
#[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
const CLI_O_NOFOLLOW: i32 = 0o400000;
#[cfg(not(target_os = "linux"))]
const CLI_O_NOFOLLOW: i32 = 0x0100;

#[cfg(target_os = "linux")]
fn ensure_ext4_kernel_module_loaded() -> Result<(), OptionA2Error> {
    if let Ok(fs_txt) = fs::read_to_string("/proc/filesystems")
        && fs_txt
            .lines()
            .any(|line| line.split_whitespace().last() == Some("ext4"))
    {
        return Ok(());
    }
    // Stock 3.0.35 ships ext4 as loadable modules (`mbcache -> jbd2 -> ext4`); try `modprobe ext4`
    // first, then direct `insmod` in verified dependency order (P0-3).
    if Command::new("modprobe")
        .arg("ext4")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Ok(());
    }
    let release = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "3.0.35".to_string());
    let mods = option_a2_ffx00::pid1_helper::resolve_ext4_module_paths(Path::new("/"), &release);
    for m in &mods {
        if m.is_file() {
            let _ = Command::new("insmod").arg(m).output();
        }
    }
    if let Ok(fs_txt) = fs::read_to_string("/proc/filesystems")
        && fs_txt
            .lines()
            .any(|line| line.split_whitespace().last() == Some("ext4"))
    {
        return Ok(());
    }
    Err(OptionA2Error::Io(
        "ext4 filesystem not available in /proc/filesystems and failed to load mbcache/jbd2/ext4 modules".to_string(),
    ))
}

#[cfg(not(target_os = "linux"))]
fn ensure_ext4_kernel_module_loaded() -> Result<(), OptionA2Error> {
    Ok(())
}

fn json_escape_cli(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out
}

fn clear_dir_contents(dir: &Path) -> Result<(), OptionA2Error> {
    if !dir.exists() {
        fs::create_dir_all(dir)
            .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", dir.display())))?;
        return Ok(());
    }
    for ent in fs::read_dir(dir)
        .map_err(|e| OptionA2Error::Io(format!("read_dir {}: {e}", dir.display())))?
    {
        let ent = ent.map_err(|e| OptionA2Error::Io(format!("dir entry: {e}")))?;
        let p = ent.path();
        let meta = fs::symlink_metadata(&p)
            .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", p.display())))?;
        if meta.file_type().is_dir() {
            fs::remove_dir_all(&p)
                .map_err(|e| OptionA2Error::Io(format!("rm -rf {}: {e}", p.display())))?;
        } else {
            fs::remove_file(&p)
                .map_err(|e| OptionA2Error::Io(format!("rm {}: {e}", p.display())))?;
        }
    }
    Ok(())
}

fn run_checked_cmd(bin: &str, args: &[String], ctx: &str) -> Result<(), OptionA2Error> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| OptionA2Error::Io(format!("{ctx}: exec {bin}: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(OptionA2Error::Io(format!(
            "{ctx}: `{bin}` exited {}: {} {}",
            out.status,
            stdout.trim(),
            stderr.trim()
        )));
    }
    Ok(())
}

fn find_mkfs_ext4_bin() -> &'static str {
    for cand in ["/sbin/mkfs.ext4", "/usr/sbin/mkfs.ext4", "/sbin/mke2fs"] {
        if Path::new(cand).is_file() {
            return cand;
        }
    }
    "mkfs.ext4"
}

pub(super) fn normalize_mount_path(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() && raw.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unescape_proc_mount_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let v =
                ((bytes[i + 1] - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn resolve_mount_source_from_mounts(mounts_text: &str, dir: &Path) -> Option<PathBuf> {
    let needle = normalize_mount_path(dir);
    let mut best: Option<(usize, PathBuf)> = None;
    for line in mounts_text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(src_raw), Some(mp_raw)) = (fields.next(), fields.next()) else {
            continue;
        };
        let src = unescape_proc_mount_field(src_raw);
        let mp = normalize_mount_path(Path::new(&unescape_proc_mount_field(mp_raw)));
        let matches = mp == needle
            || (mp == "/" && needle.starts_with('/'))
            || (needle.len() > mp.len()
                && needle.starts_with(&mp)
                && needle.as_bytes()[mp.len()] == b'/');
        if matches
            && best
                .as_ref()
                .is_none_or(|(best_len, _)| mp.len() >= *best_len)
        {
            best = Some((mp.len(), PathBuf::from(src)));
        }
    }
    best.map(|(_, src)| src)
        .filter(|src| src.to_string_lossy().starts_with("/dev/"))
}

fn resolve_mount_source(dir: &Path) -> Option<PathBuf> {
    let mounts = fs::read_to_string("/proc/mounts").ok()?;
    let canon = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    resolve_mount_source_from_mounts(&mounts, &canon)
}

pub(super) fn is_path_mounted(dir: &Path) -> bool {
    let Ok(mounts) = fs::read_to_string("/proc/mounts") else {
        return false;
    };
    let needle = normalize_mount_path(dir);
    mounts.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .map(|mp| normalize_mount_path(Path::new(mp)) == needle)
            .unwrap_or(false)
    })
}

pub(super) fn uninstall_needs_p3_mount(journal_path: &Path) -> bool {
    if !journal_path.is_file() {
        return true;
    }
    matches!(
        load_recovery_journal(journal_path),
        Ok(j) if j.operation == RecoveryOperation::Uninstall
            && j.stage == RecoveryStage::UninstallBackupP1Started
    )
}

pub(super) fn mount_ext4_partition(
    dev: &Path,
    dir: &Path,
    ro: bool,
    ctx: &str,
) -> Result<(), OptionA2Error> {
    ensure_ext4_kernel_module_loaded()?;
    fs::create_dir_all(dir)
        .map_err(|err| OptionA2Error::Io(format!("mkdir {}: {err}", dir.display())))?;
    let opts = if ro {
        "ro,noatime,nodiratime,nosuid,nodev"
    } else {
        "rw,async,noatime,nodiratime,nosuid,nodev"
    };
    run_checked_cmd(
        "mount",
        &[
            "-t".to_string(),
            "ext4".to_string(),
            "-o".to_string(),
            opts.to_string(),
            dev.to_string_lossy().into_owned(),
            dir.to_string_lossy().into_owned(),
        ],
        ctx,
    )
}

pub(super) fn ensure_unmounted(dir: &Path, ctx: &str) -> Result<(), OptionA2Error> {
    if !is_path_mounted(dir) {
        return Ok(());
    }
    run_checked_cmd("umount", &[dir.to_string_lossy().into_owned()], ctx)?;
    if is_path_mounted(dir) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "{ctx}: {} remained mounted after umount (refusing destructive format)",
            dir.display()
        )));
    }
    Ok(())
}

pub(super) struct StockPathAOps {
    pub(super) scratch_dir: PathBuf,
    pub(super) mbr_dev: PathBuf,
    pub(super) p1_dev: PathBuf,
    pub(super) p1_dir: PathBuf,
    pub(super) p3_dev: PathBuf,
    pub(super) p3_dir: PathBuf,
    pub(super) ffx00_path: PathBuf,
    pub(super) boot1_path: Option<PathBuf>,
    pub(super) auth: WriteSafetyAuth,
    pub(super) progress_file: Option<PathBuf>,
    pub(super) progress_throttle: ProgressEmitThrottle,
}

impl PathAOps for StockPathAOps {
    fn disk_geometry(&self) -> DiskGeometry {
        DiskGeometry::hardware_mmc04g()
    }

    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(CLI_O_NOFOLLOW)
            .open(&self.mbr_dev)
            .map_err(|e| OptionA2Error::Io(format!("open MBR {}: {e}", self.mbr_dev.display())))?;
        let mut buf = [0u8; 512];
        f.read_exact_at(&mut buf, 0)
            .map_err(|e| OptionA2Error::Io(format!("read MBR {}: {e}", self.mbr_dev.display())))?;
        Ok(buf)
    }

    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error> {
        if !self.auth.allow_regular_file {
            let live_ffx_bytes = option_a2_ffx00::probe_ffx00_size_bytes(&self.ffx00_path)?;
            if !self.auth.human_signoff_and_backup
                || self.auth.confirmed_device_size != Some(live_ffx_bytes)
            {
                return Err(OptionA2Error::SafetyInterlock(format!(
                    "refusing live MBR write without --i-have-human-signoff-and-backup --confirm-device-size {live_ffx_bytes}"
                )));
            }
            if self.mbr_dev != Path::new("/dev/mmcblk0") {
                return Err(OptionA2Error::ForbiddenTarget(format!(
                    "live Path A MBR target must be /dev/mmcblk0 (got {})",
                    self.mbr_dev.display()
                )));
            }
            // Fail closed if p1 or p3 cannot be cleanly unmounted before mutating MBR!
            ensure_unmounted(&self.p1_dir, "pre-mbr-p1-umount")?;
            ensure_unmounted(&self.p3_dir, "pre-mbr-p3-umount")?;
        }

        let meta = fs::symlink_metadata(&self.mbr_dev)
            .map_err(|e| OptionA2Error::Io(format!("lstat MBR {}: {e}", self.mbr_dev.display())))?;
        if meta.file_type().is_symlink() {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "refusing symlinked MBR target {}",
                self.mbr_dev.display()
            )));
        }
        if !self.auth.allow_regular_file && !meta.file_type().is_block_device() {
            return Err(OptionA2Error::SafetyInterlock(format!(
                "MBR target {} is not a block device (pass --allow-regular-file for offline tests)",
                self.mbr_dev.display()
            )));
        }

        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(CLI_O_NOFOLLOW)
            .open(&self.mbr_dev)
            .map_err(|e| {
                OptionA2Error::Io(format!("open RW MBR {}: {e}", self.mbr_dev.display()))
            })?;
        f.write_all_at(mbr, 0)
            .map_err(|e| OptionA2Error::Io(format!("write MBR {}: {e}", self.mbr_dev.display())))?;
        f.sync_all()
            .map_err(|e| OptionA2Error::Io(format!("fsync MBR {}: {e}", self.mbr_dev.display())))?;
        let mut rb = [0u8; 512];
        f.read_exact_at(&mut rb, 0).map_err(|e| {
            OptionA2Error::Io(format!("readback MBR {}: {e}", self.mbr_dev.display()))
        })?;
        if rb != *mbr {
            return Err(OptionA2Error::IntegrityMismatch(
                "512-byte MBR readback mismatch after write".to_string(),
            ));
        }

        #[cfg(target_os = "linux")]
        if !self.auth.allow_regular_file {
            // Update p1 and p3 in live kernel via BLKPG without disturbing mounted mmcblk0p2!
            let _ = blkpg::sync_p1_p3_from_mbr(&f, mbr)?;
        }
        drop(f);
        Ok(())
    }

    fn p1_dir(&self) -> &Path {
        &self.p1_dir
    }

    fn p3_dir(&self) -> &Path {
        &self.p3_dir
    }

    fn format_and_mount_p1(&mut self, _new_p1_sectors: u64) -> Result<(), OptionA2Error> {
        if self.auth.allow_regular_file {
            return clear_dir_contents(&self.p1_dir);
        }
        let dev_str = self.p1_dev.to_string_lossy();
        let mkfs_args = build_mkfs_relfs_args(&dev_str)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        ensure_unmounted(&self.p1_dir, "format-p1-umount")?;
        run_checked_cmd(MKFS_RELFS_BIN, &mkfs_args, "mkfs.relfs")?;
        fs::create_dir_all(&self.p1_dir)
            .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", self.p1_dir.display())))?;
        validate_relfs_mount_opts(RELFS_BULK_RESTORE_MOUNT_OPTS)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        let mount_opts = format!("noatime,{RELFS_BULK_RESTORE_MOUNT_OPTS}");
        run_checked_cmd(
            "mount",
            &[
                "-t".to_string(),
                "relfs".to_string(),
                "-o".to_string(),
                mount_opts,
                dev_str.into_owned(),
                self.p1_dir.to_string_lossy().into_owned(),
            ],
            "mount-p1-relfs-rw",
        )
    }

    fn fsck_p1(&mut self) -> Result<(), OptionA2Error> {
        if self.auth.allow_regular_file {
            return Ok(());
        }
        let dev_str = self.p1_dev.to_string_lossy();
        let fsck_args = build_fsck_relfs_args(&dev_str, false)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        let _ = Command::new("sync").status();
        ensure_unmounted(&self.p1_dir, "fsck-p1-umount")?;
        run_checked_cmd(FSCK_RELFS_BIN, &fsck_args, "fsck.relfs")?;
        run_checked_cmd(
            "mount",
            &[
                "-t".to_string(),
                "relfs".to_string(),
                "-o".to_string(),
                "ro,noatime".to_string(),
                dev_str.into_owned(),
                self.p1_dir.to_string_lossy().into_owned(),
            ],
            "mount-p1-relfs-ro-verify",
        )
    }

    fn format_and_mount_p3(&mut self, _p3_sectors: u64) -> Result<(), OptionA2Error> {
        if self.auth.allow_regular_file {
            return clear_dir_contents(&self.p3_dir);
        }
        let p3_dev_str = self.p3_dev.to_string_lossy().into_owned();
        let mkfs_args = option_a2_ffx00::pid1_helper::build_mkfs_ext4_args(&p3_dev_str)?;
        ensure_unmounted(&self.p3_dir, "format-p3-umount")?;
        let mkfs_bin = find_mkfs_ext4_bin();
        run_checked_cmd(mkfs_bin, &mkfs_args, "mkfs.ext4")?;
        mount_ext4_partition(&self.p3_dev, &self.p3_dir, false, "mount-p3-ext4-rw")
    }

    fn ffx00_path(&self) -> &Path {
        &self.ffx00_path
    }

    fn boot1_path(&self) -> Option<&Path> {
        self.boot1_path.as_deref()
    }

    fn write_auth(&self) -> WriteSafetyAuth {
        self.auth
    }

    fn sync_scratch_media(&mut self) -> Result<(), String> {
        if self.auth.allow_regular_file {
            // Offline host/CI test mode: fsync the scratch directory directly without stalling
            // the host with a global kernel `sync()`.
            let f = fs::File::open(&self.scratch_dir)
                .map_err(|e| format!("open scratch dir {}: {e}", self.scratch_dir.display()))?;
            if let Err(e) = f.sync_all()
                && !matches!(e.raw_os_error(), Some(22) | Some(45) | Some(95))
            {
                return Err(format!(
                    "fsync scratch dir {}: {e}",
                    self.scratch_dir.display()
                ));
            }
            return Ok(());
        }
        let dev = resolve_mount_source(&self.scratch_dir);
        if dev.is_none() {
            eprintln!(
                "GL_SCRATCH_SYNC_WARN: could not resolve /dev/* block device for {} from /proc/mounts; running kernel sync() barrier only",
                self.scratch_dir.display()
            );
        }
        option_a2_ffx00::pid1_helper::sync_scratch_media_device(dev.as_deref())
    }

    fn on_progress(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        eta: Option<&str>,
        multi_minute_p1_copy: bool,
    ) {
        let (kind, mono_pct) = self.progress_throttle.classify_monotonic(
            phase,
            pct,
            eta,
            multi_minute_p1_copy,
            std::time::Instant::now(),
        );
        if matches!(kind, ProgressEmitKind::Skip) {
            return;
        }
        let eta_txt = eta.unwrap_or("");
        println!(
            "PATH_A_PROGRESS: phase={} pct={} eta={} multi_minute={}",
            phase.label(),
            mono_pct,
            eta_txt,
            usize::from(multi_minute_p1_copy)
        );
        if matches!(kind, ProgressEmitKind::FullUiAndSerial)
            && let Some(ref pfile) = self.progress_file
        {
            let tmp = pfile.with_extension(format!("tmp.{}", std::process::id()));
            let payload = format!(
                "{{\"phase\":\"{}\",\"pct\":{},\"eta\":\"{}\",\"multiMinute\":{}}}\n",
                json_escape_cli(phase.label()),
                mono_pct,
                json_escape_cli(eta_txt),
                if multi_minute_p1_copy {
                    "true"
                } else {
                    "false"
                }
            );
            if let Ok(mut f) = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
            {
                if f.write_all(payload.as_bytes()).is_ok() {
                    let _ = fs::rename(&tmp, pfile);
                } else {
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_mount_path, resolve_mount_source_from_mounts, uninstall_needs_p3_mount};
    use mzd_boot_layout::recovery::{
        RecoveryJournal, RecoveryOperation, RecoveryStage, save_recovery_journal_atomic,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn resolve_mount_source_picks_longest_dev_mount_and_unescapes_spaces() {
        let mounts = "\
/dev/root / relfs ro 0 0\n\
tmpfs /tmp tmpfs rw 0 0\n\
/dev/sdb1 /tmp/mnt/sda1 vfat rw,noatime 0 0\n\
/dev/sdc1 /tmp/mnt/My\\040USB vfat rw,noatime 0 0\n";
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/mnt/sda1")),
            Some(PathBuf::from("/dev/sdb1"))
        );
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/mnt/sda1/MZD_RECOVERY")),
            Some(PathBuf::from("/dev/sdb1"))
        );
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/mnt/My USB/MZD_RECOVERY")),
            Some(PathBuf::from("/dev/sdc1"))
        );
        // Non-/dev/ tmpfs mount must NOT be returned as a block device.
        assert_eq!(
            resolve_mount_source_from_mounts(mounts, Path::new("/tmp/some-scratch")),
            None
        );
    }

    #[test]
    fn normalize_mount_path_strips_trailing_slashes_and_preserves_root() {
        assert_eq!(
            normalize_mount_path(Path::new("/tmp/mnt/resources/")),
            "/tmp/mnt/resources"
        );
        assert_eq!(
            normalize_mount_path(Path::new("/tmp/mnt/resources///")),
            "/tmp/mnt/resources"
        );
        assert_eq!(
            normalize_mount_path(Path::new("/tmp/mnt/resources")),
            "/tmp/mnt/resources"
        );
        assert_eq!(normalize_mount_path(Path::new("/")), "/");
        assert_eq!(normalize_mount_path(Path::new("///")), "/");
    }

    #[test]
    fn uninstall_needs_p3_mount_covers_fresh_and_backup_started_resume() {
        let dir = std::env::temp_dir().join(format!("mzd-main-p3-need-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join("journal.toml");

        // Fresh uninstall (no journal yet) needs p3 mounted RO to read factory backups.
        assert!(uninstall_needs_p3_mount(&jpath));

        // Power cut during UninstallBackupP1Started still needs p3 mounted RO on resume!
        let mut j = RecoveryJournal::new(RecoveryOperation::Uninstall, "Greenlight 0.4.0");
        assert_eq!(j.stage, RecoveryStage::UninstallBackupP1Started);
        save_recovery_journal_atomic(&jpath, &j).unwrap();
        assert!(uninstall_needs_p3_mount(&jpath));

        // Once backup is verified on USB/SD, p3 is no longer needed.
        let dummy_sha = "a".repeat(64);
        j.p1_tar_sha256 = Some(dummy_sha.clone());
        j.p1_tree_sha256 = Some(dummy_sha.clone());
        j.mbr_factory_sha256 = Some(dummy_sha.clone());
        j.ffx00_sector0_sha256 = Some(dummy_sha);
        j.stage = RecoveryStage::UninstallBackupP1Verified;
        save_recovery_journal_atomic(&jpath, &j).unwrap();
        assert!(!uninstall_needs_p3_mount(&jpath));

        j.stage = RecoveryStage::UninstallSector0Restored;
        save_recovery_journal_atomic(&jpath, &j).unwrap();
        assert!(!uninstall_needs_p3_mount(&jpath));

        // Wrong operation (Install) does not request uninstall p3 mount.
        let j_inst = RecoveryJournal::new(RecoveryOperation::Install, "Greenlight 0.5.0");
        save_recovery_journal_atomic(&jpath, &j_inst).unwrap();
        assert!(!uninstall_needs_p3_mount(&jpath));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
