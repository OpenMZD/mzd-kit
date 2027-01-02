// SPDX-License-Identifier: GPL-3.0-or-later
//! USB entry point (`tweaks.sh` trampoline target) and universal FAT32 USB stager / `-usb.zip`
//! builder (`stage-usb --bundle <FILE.mzd> --out <OUT.zip>`).

use crate::prompt::{self, OemPromptArgs};
use crate::resolve_root_path;
use crate::sys::{
    DirLock, UsbLog, copy_file_mode_0700, is_live_usb_mount, is_regular_non_symlink, is_symlink,
    set_mode, sha256_bytes, verify_cmu_rootfs, verify_single_sha256sum,
};
use anyhow::{Context, Result, bail};
use clap::Args;
use mzd_boot_kexec::kexec::{discover_mzd_bundles_in_dir, is_mzd_bundle_path, verify_mzd_bundle};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryStage, load_recovery_journal,
};
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const TWEAKS_TRAMPOLINE: &str = include_str!("../assets/tweaks.sh");
const KENATIA_LICENSE: &str = include_str!("../assets/MIT-Kenatia.txt");

/// MIT-licensed Kenatia zero-serial 74.00.324A+ `jci-autoupdate` `.up` trigger filename
/// (165 chars; strict N=1 USB partition match invoking our 6-line `tweaks.sh` trampoline).
pub const V74_UP_TRIGGER: &str = "$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}tweaks.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up";

const INSTALL_GUIDE: &str = "\
How to Install or Try on Your Mazda
===================================

1. Format a USB drive as FAT32.
2. Copy ALL files and folders from this folder directly to the top level of the
   USB drive. Do not unzip the .mzd file, and keep the small trigger files intact.
3. Turn ignition to ACC ON (or start your car), wait for the Mazda screen to
   finish loading, and plug the USB drive into a USB port.
4. Follow the on-screen prompt:
   - Try Once: test the OS from USB without changing your car.
   - Install: install it onto your car (you can always switch back to Mazda
     Connect or Restore to Stock from the Boot Menu).

This USB drive works on both unmodified Mazda Connect cars and cars that
already have the Bootloader installed.
";

const PROTECTED_PREFIXES: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/etc",
    "/private/etc",
    "/System",
    "/Library",
    "/jci",
    "/dev",
    "/proc",
    "/sys",
    "/tmp/mnt/data_persist",
    "/private/tmp/mnt/data_persist",
];

#[derive(Args)]
pub struct UsbEntryArgs {
    #[arg(long)]
    pub usb_dir: PathBuf,
    #[arg(long)]
    pub self_bin: Option<PathBuf>,
    #[arg(long, default_value = "/")]
    pub root: PathBuf,
    #[arg(long)]
    pub no_remount: bool,
    #[arg(long)]
    pub no_reboot: bool,
    #[arg(long)]
    pub foreground: bool,
}

#[derive(Args)]
pub struct StageUsbArgs {
    /// Static ARMv7 musl mzd-bootstrap binary to stage inside mzd-bootstrap/mzd-bootstrap.
    #[arg(long)]
    pub bin: PathBuf,
    /// Verified single-file `.mzd` OS bundle to embed uncompressed (Stored) at USB root.
    #[arg(long)]
    pub bundle: Option<PathBuf>,
    /// Destination FAT32 USB directory (refuses symlinks and protected system directories).
    #[arg(long)]
    pub out_dir: Option<PathBuf>,
    /// Destination universal extract-to-USB-root `-usb.zip` archive path.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Plant an empty `MZD_DRIVE_DIAG` sentinel file at USB root to enable drive diagnostics.
    #[arg(long)]
    pub diag: bool,
}

struct TrampolineCleanupGuard(Option<PathBuf>);
impl Drop for TrampolineCleanupGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take()
            && p.to_str()
                .is_some_and(|s| s.starts_with("/tmp/mzd-bootstrap."))
        {
            let _ = fs::remove_file(p);
        }
    }
}

pub fn run_usb_entry(args: &UsbEntryArgs) -> Result<()> {
    let _self_guard = TrampolineCleanupGuard(args.self_bin.clone());
    let live_cmu = args.root == Path::new("/");
    let lock_path = if live_cmu {
        PathBuf::from("/tmp/.mzd-usb-bootstrap.lock")
    } else {
        let tmp_dir = resolve_root_path(&args.root, "tmp");
        let _ = fs::create_dir_all(&tmp_dir);
        tmp_dir.join(".mzd-usb-bootstrap.lock")
    };
    let Some(mut lock) = DirLock::try_acquire(&lock_path, true) else {
        return Ok(());
    };

    let mut log = UsbLog::new(args.usb_dir.clone(), live_cmu, args.no_remount, None);
    log.log("=== mzd-boot Zero-Serial USB Bootstrapper ===");

    if live_cmu {
        #[cfg(unix)]
        // SAFETY: `getuid()` has no preconditions and always succeeds.
        if unsafe { libc::getuid() } != 0 {
            bail!("ABORT: requires root UID 0 on live CMU");
        }
        if !is_live_usb_mount(&args.usb_dir) {
            bail!(
                "ABORT: refusing USB path outside /tmp/mnt/sd[a-d]1 ({})",
                args.usb_dir.display()
            );
        }
    }

    let fw = verify_cmu_rootfs(&args.root)?;
    log.log(format!("DETECTED_FIRMWARE: {fw}"));

    let self_exe = match &args.self_bin {
        Some(p) => p.clone(),
        None => std::env::current_exe().context("resolve current_exe")?,
    };
    verify_single_sha256sum(
        &args.usb_dir.join("mzd-bootstrap/SHA256SUMS"),
        "mzd-bootstrap",
        &self_exe,
    )?;
    log.log("SHA256_VERIFY: PASS");

    let has_recovery = {
        let j = args
            .usb_dir
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        is_regular_non_symlink(&j)
            && load_recovery_journal(&j).is_ok_and(|rj| rj.stage != RecoveryStage::Completed)
    };
    let has_mzd_bundle = discover_mzd_bundles_in_dir(&args.usb_dir).is_ok_and(|b| !b.is_empty());
    if !has_mzd_bundle && !has_recovery {
        log.log("USB_ENTRY_ABORT: missing_mzd_bundle_or_recovery");
        bail!("USB drive has no .mzd OS bundle (and no active recovery journal)");
    }

    let dbus_ready = if live_cmu {
        is_regular_non_symlink(Path::new("/usr/bin/dbus-send"))
    } else {
        resolve_root_path(&args.root, "tmp/dbus_hmi_socket").exists()
    };
    if !dbus_ready {
        log.log("USB_ENTRY_ABORT: opera_dbus_unavailable");
        bail!("Stock Opera D-Bus interface unavailable; cannot launch OEM prompt");
    }

    launch_oem_prompt(args, live_cmu, &self_exe, &lock_path, &mut lock, &mut log)
}

fn launch_oem_prompt(
    args: &UsbEntryArgs,
    live_cmu: bool,
    self_exe: &Path,
    lock_path: &Path,
    lock: &mut DirLock,
    log: &mut UsbLog,
) -> Result<()> {
    let work_dir = PathBuf::from(format!("/tmp/mzd-oem-work.{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir)?;
    set_mode(&work_dir, 0o700)?;

    let staged_bin = work_dir.join("mzd-bootstrap");
    if let Err(err) = copy_file_mode_0700(self_exe, &staged_bin) {
        let _ = fs::remove_dir_all(&work_dir);
        return Err(err);
    }

    if args.foreground {
        log.log("OEM_PROMPT_LAUNCH: mode=foreground");
        log.flush();
        lock.release_ownership();
        return prompt::run(&OemPromptArgs {
            usb_dir: args.usb_dir.clone(),
            root: args.root.clone(),
            work_dir: Some(work_dir),
            lock_dir: Some(lock_path.to_path_buf()),
            port: 15567,
            timeout_s: 120,
            no_remount: args.no_remount,
            no_reboot: args.no_reboot,
        });
    }

    log.log("OEM_PROMPT_LAUNCH: mode=detached_setsid");
    log.flush();
    let mut cmd = Command::new(&staged_bin);
    cmd.args(["oem-prompt", "--usb-dir"])
        .arg(&args.usb_dir)
        .arg("--work-dir")
        .arg(&work_dir)
        .arg("--lock-dir")
        .arg(lock_path)
        .stdin(Stdio::null());
    if !live_cmu {
        cmd.arg("--root").arg(&args.root);
    }
    if args.no_remount {
        cmd.arg("--no-remount");
    }
    if args.no_reboot {
        cmd.arg("--no-reboot");
    }
    if let Ok(out_f) = File::create(work_dir.join("detached.out"))
        && let Ok(out_f2) = out_f.try_clone()
    {
        cmd.stdout(Stdio::from(out_f)).stderr(Stdio::from(out_f2));
    }
    #[cfg(unix)]
    // SAFETY: `setsid()` is async-signal-safe before `exec`.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    match cmd.spawn() {
        Ok(child) => {
            lock.handoff_to_pid(child.id());
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&work_dir);
            Err(err).context("spawn detached oem-prompt")
        }
    }
}

enum StagedSource<'a> {
    Bytes(&'a [u8]),
    FilePath(&'a Path),
}

struct StagedEntry<'a> {
    rel: String,
    exec: bool,
    stored: bool,
    source: StagedSource<'a>,
}

fn validate_stage_bundle(bundle: Option<&Path>) -> Result<Option<(String, &Path)>> {
    let Some(bpath) = bundle else {
        return Ok(None);
    };
    if !is_regular_non_symlink(bpath) {
        bail!(
            "--bundle must be a regular non-symlink .mzd file: {}",
            bpath.display()
        );
    }
    let fname = bpath
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && !s.contains('/')
                && !s.contains('\\')
                && is_mzd_bundle_path(Path::new(s))
        })
        .with_context(|| format!("invalid .mzd bundle filename: {}", bpath.display()))?;
    verify_mzd_bundle(bpath)
        .map_err(|e| anyhow::anyhow!("--bundle {} verification failed: {e}", bpath.display()))?;
    Ok(Some((fname.to_string(), bpath)))
}

fn write_staged_dir(stage: &Path, entries: &[StagedEntry<'_>]) -> Result<()> {
    let bs_dir = stage.join("mzd-bootstrap");
    if is_symlink(&bs_dir) {
        bail!("refusing pre-existing symlink at {}", bs_dir.display());
    }
    for e in entries {
        let dst = stage.join(&e.rel);
        if is_symlink(&dst) {
            bail!("refusing pre-existing symlink at {}", dst.display());
        }
    }
    fs::create_dir_all(&bs_dir)?;
    let mut buf = vec![0u8; 64 * 1024];
    for e in entries {
        let dst = stage.join(&e.rel);
        match e.source {
            StagedSource::Bytes(data) => fs::write(&dst, data)?,
            StagedSource::FilePath(src) => stream_copy_file(src, &dst, &mut buf)?,
        }
        if e.exec {
            set_mode(&dst, 0o755)?;
        }
    }
    Ok(())
}

pub fn run_stage_usb(args: &StageUsbArgs) -> Result<()> {
    if args.out_dir.is_none() && args.out.is_none() {
        bail!("specify --out <FILE-usb.zip> and/or --out-dir <DIR>");
    }
    if !is_regular_non_symlink(&args.bin) {
        bail!(
            "--bin must be a regular non-symlink file: {}",
            args.bin.display()
        );
    }
    if let Some(d) = &args.out_dir {
        check_safe_host_path(d, "--out-dir")?;
    }
    if let Some(z) = &args.out {
        check_safe_host_path(z, "--out")?;
        if z.is_dir() || is_symlink(z) {
            bail!(
                "refusing directory or symlink at --out target: {}",
                z.display()
            );
        }
    }

    let verified_bundle = validate_stage_bundle(args.bundle.as_deref())?;
    let bin_bytes = fs::read(&args.bin).with_context(|| format!("read {}", args.bin.display()))?;
    let bin_sha = sha256_bytes(&bin_bytes).to_hex();
    let sums_text = format!("{bin_sha}  mzd-bootstrap\n");

    let mut entries = vec![
        StagedEntry {
            rel: V74_UP_TRIGGER.to_string(),
            exec: false,
            stored: false,
            source: StagedSource::Bytes(b""),
        },
        StagedEntry {
            rel: "INSTALL.txt".to_string(),
            exec: false,
            stored: false,
            source: StagedSource::Bytes(INSTALL_GUIDE.as_bytes()),
        },
        StagedEntry {
            rel: "LICENSE-MIT-Kenatia.txt".to_string(),
            exec: false,
            stored: false,
            source: StagedSource::Bytes(KENATIA_LICENSE.as_bytes()),
        },
        StagedEntry {
            rel: "jci-autoupdate".to_string(),
            exec: false,
            stored: false,
            source: StagedSource::Bytes(b""),
        },
        StagedEntry {
            rel: "mzd-bootstrap/SHA256SUMS".to_string(),
            exec: false,
            stored: false,
            source: StagedSource::Bytes(sums_text.as_bytes()),
        },
        StagedEntry {
            rel: "mzd-bootstrap/mzd-bootstrap".to_string(),
            exec: true,
            stored: false,
            source: StagedSource::Bytes(&bin_bytes),
        },
        StagedEntry {
            rel: "tweaks.sh".to_string(),
            exec: true,
            stored: false,
            source: StagedSource::Bytes(TWEAKS_TRAMPOLINE.as_bytes()),
        },
    ];
    if let Some((fname, bpath)) = verified_bundle {
        entries.push(StagedEntry {
            rel: fname,
            exec: false,
            stored: true,
            source: StagedSource::FilePath(bpath),
        });
    }
    if args.diag {
        entries.push(StagedEntry {
            rel: "MZD_DRIVE_DIAG".to_string(),
            exec: false,
            stored: false,
            source: StagedSource::Bytes(b""),
        });
    }
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));

    if let Some(stage) = &args.out_dir {
        write_staged_dir(stage, &entries)?;
    }
    if let Some(zpath) = &args.out {
        write_deterministic_zip(&entries, zpath)?;
    }

    println!("USB_BOOTSTRAPPER_BUILT: mzd-bootstrap.sha256={bin_sha}");
    Ok(())
}

fn same_existing_file(src: &Path, dst: &Path) -> bool {
    let (Ok(sm), Ok(dm)) = (fs::symlink_metadata(src), fs::symlink_metadata(dst)) else {
        return false;
    };
    if sm.file_type().is_symlink() || dm.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        sm.dev() == dm.dev() && sm.ino() == dm.ino()
    }
    #[cfg(not(unix))]
    {
        fs::canonicalize(src)
            .ok()
            .zip(fs::canonicalize(dst).ok())
            .is_some_and(|(a, b)| a == b)
    }
}

fn stream_copy_file(src: &Path, dst: &Path, buf: &mut [u8]) -> Result<()> {
    if same_existing_file(src, dst) {
        return Ok(());
    }
    let mut tmp_os = dst.as_os_str().to_os_string();
    tmp_os.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    if is_symlink(&tmp) {
        bail!("refusing pre-existing symlink at {}", tmp.display());
    }
    let _ = fs::remove_file(&tmp);
    let copy_res = (|| -> Result<()> {
        let mut reader = File::open(src).with_context(|| format!("open {}", src.display()))?;
        let mut writer = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        loop {
            let n = reader.read(buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
        writer.flush()?;
        drop(writer);
        set_mode(&tmp, 0o644)?;
        fs::rename(&tmp, dst)
            .with_context(|| format!("rename {} -> {}", tmp.display(), dst.display()))?;
        Ok(())
    })();
    if copy_res.is_err() {
        let _ = fs::remove_file(&tmp);
        copy_res?;
    }
    Ok(())
}

fn check_safe_host_path(path: &Path, flag: &str) -> Result<()> {
    if is_symlink(path) {
        bail!("refusing symlink {flag}: {}", path.display());
    }
    for anc in path.ancestors() {
        let s = anc.to_string_lossy();
        if s != "/" && s != "." && s != "/tmp" && s != "/var" && is_symlink(anc) {
            bail!("refusing symlink path component ({s}) for {flag}");
        }
    }
    let deepest = path
        .ancestors()
        .find(|a| a.exists())
        .and_then(|a| fs::canonicalize(a).ok())
        .unwrap_or_else(|| path.to_path_buf());
    for check in [path, deepest.as_path()] {
        let s = check.to_string_lossy();
        if s == "/"
            || PROTECTED_PREFIXES
                .iter()
                .any(|p| s == *p || s.starts_with(&format!("{p}/")))
        {
            bail!("refusing protected system path {flag}: {}", path.display());
        }
    }
    Ok(())
}

fn write_deterministic_zip(entries: &[StagedEntry<'_>], zip_out: &Path) -> Result<()> {
    if let Some(parent) = zip_out.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_os = zip_out.as_os_str().to_os_string();
    tmp_os.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    let fixed_dt = DateTime::from_date_and_time(2026, 1, 1, 0, 0, 0)
        .map_err(|e| anyhow::anyhow!("fixed zip datetime: {e}"))?;

    let write_res = (|| -> Result<()> {
        let mut zw = ZipWriter::new(File::create(&tmp)?);
        let dir_opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(fixed_dt)
            .unix_permissions(0o755);
        zw.add_directory("mzd-bootstrap/", dir_opts)?;
        let mut buf = vec![0u8; 64 * 1024];
        for e in entries {
            let mut opts = SimpleFileOptions::default()
                .compression_method(if e.stored {
                    CompressionMethod::Stored
                } else {
                    CompressionMethod::Deflated
                })
                .last_modified_time(fixed_dt)
                .unix_permissions(if e.exec { 0o755 } else { 0o644 });
            if !e.stored {
                opts = opts.compression_level(Some(9));
            }
            zw.start_file(&e.rel, opts)?;
            match e.source {
                StagedSource::Bytes(data) => zw.write_all(data)?,
                StagedSource::FilePath(src) => {
                    let mut f =
                        File::open(src).with_context(|| format!("open {}", src.display()))?;
                    loop {
                        let n = f.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        zw.write_all(&buf[..n])?;
                    }
                }
            }
        }
        zw.finish()?;
        set_mode(&tmp, 0o644)?;
        fs::rename(&tmp, zip_out)
            .with_context(|| format!("rename {} -> {}", tmp.display(), zip_out.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        write_res?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mzd_boot_kexec::kexec::BUNDLE_README_TEXT;
    use mzd_boot_kexec::sha256::Sha256;

    fn build_valid_test_mzd(path: &Path) -> Result<()> {
        let mut zimage = vec![0xA5u8; 4096];
        zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
        let mut dtb = vec![0u8; 64];
        dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
        dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
        dtb[8..12].copy_from_slice(&40u32.to_be_bytes());
        dtb[12..16].copy_from_slice(&56u32.to_be_bytes());
        dtb[16..20].copy_from_slice(&40u32.to_be_bytes());
        dtb[20..24].copy_from_slice(&17u32.to_be_bytes());
        dtb[24..28].copy_from_slice(&16u32.to_be_bytes());
        dtb[36..40].copy_from_slice(&16u32.to_be_bytes());
        dtb[40..44].copy_from_slice(&1u32.to_be_bytes());
        dtb[48..52].copy_from_slice(&2u32.to_be_bytes());
        dtb[52..56].copy_from_slice(&9u32.to_be_bytes());
        let manifest = format!(
            "schema = 2\nid = \"demo\"\nname = \"Demo OS\"\nversion = \"1.0.0\"\nboard = \"mazda-gen1-imx6q\"\n\n[files]\n\"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n",
            Sha256::hash_bytes(&zimage).to_hex(),
            Sha256::hash_bytes(&dtb).to_hex(),
        );
        let mut zw = ZipWriter::new(File::create(path)?);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zw.start_file("README.txt", stored)?;
        zw.write_all(BUNDLE_README_TEXT.as_bytes())?;
        zw.start_file("manifest.toml", stored)?;
        zw.write_all(manifest.as_bytes())?;
        zw.start_file("os/zImage", stored)?;
        zw.write_all(&zimage)?;
        zw.start_file("os/board.dtb", stored)?;
        zw.write_all(&dtb)?;
        zw.finish()?;
        Ok(())
    }

    #[test]
    fn stage_usb_universal_zip_embeds_stored_mzd_and_usb_entry_never_mutates_stock_rootfs()
    -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let fake_bin = dir.join("arm-bin");
        fs::write(&fake_bin, b"\x7fELFfake-arm-bootstrap")?;

        let mzd = dir.join("demo-1.0.0.mzd");
        build_valid_test_mzd(&mzd)?;

        let usb = dir.join("usb1");
        fs::create_dir_all(&usb)?;
        fs::write(usb.join("unrelated.txt"), b"ignore me")?;
        let zip1 = dir.join("demo-usb-1.zip");
        let zip2 = dir.join("demo-usb-2.zip");
        run_stage_usb(&StageUsbArgs {
            bin: fake_bin.clone(),
            bundle: Some(mzd.clone()),
            out_dir: Some(usb.clone()),
            out: Some(zip1.clone()),
            diag: false,
        })?;
        run_stage_usb(&StageUsbArgs {
            bin: fake_bin.clone(),
            bundle: Some(mzd.clone()),
            out_dir: None,
            out: Some(zip2.clone()),
            diag: false,
        })?;
        assert_eq!(fs::read(&zip1)?, fs::read(&zip2)?);
        assert!(usb.join("INSTALL.txt").is_file());
        assert!(!usb.join("README.txt").exists());
        assert!(!usb.join("MZD_DRIVE_DIAG").exists());
        assert!(usb.join("demo-1.0.0.mzd").is_file());

        // Re-running `stage-usb --bundle <dir>/os.mzd --out-dir <dir>` MUST NOT self-truncate!
        let expected_mzd_bytes = fs::read(&mzd)?;
        run_stage_usb(&StageUsbArgs {
            bin: fake_bin.clone(),
            bundle: Some(usb.join("demo-1.0.0.mzd")),
            out_dir: Some(usb.clone()),
            out: None,
            diag: false,
        })?;
        assert_eq!(fs::read(usb.join("demo-1.0.0.mzd"))?, expected_mzd_bytes);

        // Verify ZIP contains INSTALL.txt, Stock triggers, mzd-bootstrap/, and Stored .mzd.
        let mut za = zip::ZipArchive::new(File::open(&zip1)?)?;
        let mzd_entry = za.by_name("demo-1.0.0.mzd")?;
        assert_eq!(mzd_entry.compression(), CompressionMethod::Stored);
        assert_eq!(mzd_entry.size(), fs::metadata(&mzd)?.len());
        drop(mzd_entry);
        let install_entry = za.by_name("INSTALL.txt")?;
        assert_eq!(install_entry.compression(), CompressionMethod::Deflated);
        drop(install_entry);
        assert!(za.by_name("mzd-bootstrap/mzd-bootstrap").is_ok());
        assert!(za.by_name("tweaks.sh").is_ok());
        assert!(za.by_name("jci-autoupdate").is_ok());
        assert!(za.by_name(V74_UP_TRIGGER).is_ok());
        assert!(za.by_name("MZD_DRIVE_DIAG").is_err());

        // Corrupt .mzd must fail stage-usb closed before writing --out.
        let bad_mzd = dir.join("bad.mzd");
        fs::write(&bad_mzd, b"not-a-zip")?;
        let bad_out = dir.join("bad-usb.zip");
        assert!(
            run_stage_usb(&StageUsbArgs {
                bin: fake_bin,
                bundle: Some(bad_mzd),
                out_dir: None,
                out: Some(bad_out.clone()),
                diag: false,
            })
            .is_err()
        );
        assert!(!bad_out.exists());
        assert!(check_safe_host_path(Path::new("/etc/evil"), "--out-dir").is_err());

        // Mock Stock CMU rootfs: usb-entry verifies SHA256SUMS and refuses missing .mzd bundle
        // while keeping Stock /jci/scripts/stage_1.sh 100% untouched.
        fs::remove_file(usb.join("demo-1.0.0.mzd"))?;
        let cmu = dir.join("mock-cmu");
        fs::create_dir_all(cmu.join("jci/scripts"))?;
        let orig = "#!/bin/sh\necho factory-stage1\n";
        fs::write(cmu.join("jci/scripts/stage_1.sh"), orig)?;
        fs::write(cmu.join("jci/version.ini"), "JCI_SW_VER=\"74.00.324A\"\n")?;

        let staged_bin = usb.join("mzd-bootstrap/mzd-bootstrap");
        let err = run_usb_entry(&UsbEntryArgs {
            usb_dir: usb.clone(),
            self_bin: Some(staged_bin.clone()),
            root: cmu.clone(),
            no_remount: true,
            no_reboot: true,
            foreground: true,
        })
        .unwrap_err();
        assert!(err.to_string().contains(".mzd"));
        assert!(staged_bin.exists());
        assert_eq!(
            fs::read_to_string(cmu.join("jci/scripts/stage_1.sh"))?,
            orig
        );
        assert!(!cmu.join("jci/scripts/mzd-bootstrap").exists());
        assert!(usb.join("mzd-bootstrap-install.log").exists());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn stage_usb_diag_flag_plants_empty_sentinel_deterministically() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-diag-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let fake_bin = dir.join("arm-bin");
        fs::write(&fake_bin, b"\x7fELFfake-arm-bootstrap")?;

        let usb = dir.join("usb-diag");
        fs::create_dir_all(&usb)?;
        let zip1 = dir.join("diag-1.zip");
        let zip2 = dir.join("diag-2.zip");
        run_stage_usb(&StageUsbArgs {
            bin: fake_bin.clone(),
            bundle: None,
            out_dir: Some(usb.clone()),
            out: Some(zip1.clone()),
            diag: true,
        })?;
        run_stage_usb(&StageUsbArgs {
            bin: fake_bin.clone(),
            bundle: None,
            out_dir: None,
            out: Some(zip2.clone()),
            diag: true,
        })?;
        assert_eq!(fs::read(&zip1)?, fs::read(&zip2)?);

        let sentinel = usb.join("MZD_DRIVE_DIAG");
        assert!(is_regular_non_symlink(&sentinel));
        assert_eq!(fs::read(&sentinel)?, b"");

        let mut za = zip::ZipArchive::new(File::open(&zip1)?)?;
        let mut entry = za.by_name("MZD_DRIVE_DIAG")?;
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        assert!(buf.is_empty());

        #[cfg(unix)]
        {
            let sym_usb = dir.join("usb-diag-sym");
            fs::create_dir_all(&sym_usb)?;
            let decoy = dir.join("decoy");
            fs::write(&decoy, b"keep")?;
            std::os::unix::fs::symlink(&decoy, sym_usb.join("MZD_DRIVE_DIAG"))?;
            assert!(
                run_stage_usb(&StageUsbArgs {
                    bin: fake_bin,
                    bundle: None,
                    out_dir: Some(sym_usb),
                    out: None,
                    diag: true,
                })
                .is_err()
            );
            assert_eq!(fs::read(&decoy)?, b"keep");
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
