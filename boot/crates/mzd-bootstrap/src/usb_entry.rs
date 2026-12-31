// SPDX-License-Identifier: GPL-3.0-or-later
//! USB entry point (`tweaks.sh` trampoline target) and deterministic FAT32 USB stager / ZIP builder.

use crate::prompt::{self, OemPromptArgs};
use crate::resolve_root_path;
use crate::sys::{
    DirLock, UsbLog, copy_file_mode_0700, has_live_cd_payloads, is_live_usb_mount,
    is_regular_non_symlink, is_symlink, set_mode, sha256_bytes, verify_cmu_rootfs,
    verify_single_sha256sum,
};
use anyhow::{Context, Result, bail};
use clap::Args;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryStage, load_recovery_journal,
};
use std::fs::{self, File};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const TWEAKS_TRAMPOLINE: &str = include_str!("../../../usb-bootstrapper/tweaks.sh");
const KENATIA_LICENSE: &str = include_str!("../../../../LICENSES/MIT-Kenatia.txt");

/// MIT-licensed Kenatia zero-serial 74.00.324A+ `jci-autoupdate` `.up` trigger filename
/// (165 chars; strict N=1 USB partition match invoking our 6-line `tweaks.sh` trampoline).
pub const V74_UP_TRIGGER: &str = "$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}tweaks.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up";

const USB_README: &str = "mzd-boot - Universal Zero-Serial FAT32 USB Bootstrapper\n\
=======================================================\n\
\n\
Supports BOTH bone-stock 74.00.324A+ (via MIT-licensed Kenatia jci-autoupdate\n\
trigger) AND pre-59.00.502 (via tweaks.sh) Mazda Connect Gen-1 CMUs with zero\n\
serial wires and zero modifications to Stock Mazda Connect rootfs.\n\
\n\
Setup:\n\
1. Format a USB drive as FAT32 and copy ALL files in this folder to the USB root\n\
   (keep the 0-byte jci-autoupdate and $(S=...).up trigger files unmodified),\n\
   alongside your mzd-boot bundle (cmu-boot.toml + mzd-carrier + OS payloads).\n\
2. Turn ignition to ACC ON, wait for the Mazda Connect home screen, and plug in.\n\
3. Choose Try (boots live from USB without changing your car) or Install (launches\n\
   the Two-Stage installer) from the native Mazda Connect prompt.\n";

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
    /// Destination FAT32 USB directory (refuses symlinks and protected system directories).
    #[arg(long)]
    pub out_dir: Option<PathBuf>,
    /// Optional deterministic extract-to-USB-root .zip archive path.
    #[arg(long)]
    pub zip: Option<PathBuf>,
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
    if !has_live_cd_payloads(&args.usb_dir) && !has_recovery {
        log.log("USB_ENTRY_ABORT: missing_bundle_or_recovery_payloads");
        bail!(
            "USB drive is missing cmu-boot.toml + mzd-carrier (and has no active recovery journal)"
        );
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

struct StagedEntry<'a> {
    rel: &'a str,
    exec: bool,
    data: &'a [u8],
}

pub fn run_stage_usb(args: &StageUsbArgs) -> Result<()> {
    if args.out_dir.is_none() && args.zip.is_none() {
        bail!("specify --out-dir <DIR> and/or --zip <FILE.zip>");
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
    if let Some(z) = &args.zip {
        check_safe_host_path(z, "--zip")?;
        if z.is_dir() || is_symlink(z) {
            bail!(
                "refusing directory or symlink at --zip target: {}",
                z.display()
            );
        }
    }

    let bin_bytes = fs::read(&args.bin).with_context(|| format!("read {}", args.bin.display()))?;
    let bin_sha = sha256_bytes(&bin_bytes).to_hex();
    let sums_text = format!("{bin_sha}  mzd-bootstrap\n");

    let mut entries = vec![
        StagedEntry {
            rel: V74_UP_TRIGGER,
            exec: false,
            data: b"",
        },
        StagedEntry {
            rel: "LICENSE-MIT-Kenatia.txt",
            exec: false,
            data: KENATIA_LICENSE.as_bytes(),
        },
        StagedEntry {
            rel: "README.txt",
            exec: false,
            data: USB_README.as_bytes(),
        },
        StagedEntry {
            rel: "jci-autoupdate",
            exec: false,
            data: b"",
        },
        StagedEntry {
            rel: "mzd-bootstrap/SHA256SUMS",
            exec: false,
            data: sums_text.as_bytes(),
        },
        StagedEntry {
            rel: "mzd-bootstrap/mzd-bootstrap",
            exec: true,
            data: &bin_bytes,
        },
        StagedEntry {
            rel: "tweaks.sh",
            exec: true,
            data: TWEAKS_TRAMPOLINE.as_bytes(),
        },
    ];
    entries.sort_by_key(|e| e.rel);

    if let Some(stage) = &args.out_dir {
        let bs_dir = stage.join("mzd-bootstrap");
        if is_symlink(&bs_dir) {
            bail!("refusing pre-existing symlink at {}", bs_dir.display());
        }
        for e in &entries {
            let dst = stage.join(e.rel);
            if is_symlink(&dst) {
                bail!("refusing pre-existing symlink at {}", dst.display());
            }
        }
        fs::create_dir_all(&bs_dir)?;
        for e in &entries {
            let dst = stage.join(e.rel);
            fs::write(&dst, e.data)?;
            if e.exec {
                set_mode(&dst, 0o755)?;
            }
        }
    }

    if let Some(zpath) = &args.zip {
        write_deterministic_zip(&entries, zpath)?;
    }

    println!("USB_BOOTSTRAPPER_BUILT: mzd-bootstrap.sha256={bin_sha}");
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
        for e in entries {
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(9))
                .last_modified_time(fixed_dt)
                .unix_permissions(if e.exec { 0o755 } else { 0o644 });
            zw.start_file(e.rel, opts)?;
            zw.write_all(e.data)?;
        }
        zw.finish()?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        write_res?;
    }
    set_mode(&tmp, 0o644)?;
    fs::rename(&tmp, zip_out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_usb_is_deterministic_and_usb_entry_never_mutates_stock_rootfs() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let fake_bin = dir.join("arm-bin");
        fs::write(&fake_bin, b"\x7fELFfake-arm-bootstrap")?;

        let usb = dir.join("usb1");
        fs::create_dir_all(&usb)?;
        fs::write(usb.join("unrelated.txt"), b"ignore me")?;
        let zip1 = usb.join("nested.zip");
        let zip2 = dir.join("clean.zip");
        run_stage_usb(&StageUsbArgs {
            bin: fake_bin.clone(),
            out_dir: Some(usb.clone()),
            zip: Some(zip1.clone()),
        })?;
        run_stage_usb(&StageUsbArgs {
            bin: fake_bin,
            out_dir: None,
            zip: Some(zip2.clone()),
        })?;
        assert_eq!(fs::read(&zip1)?, fs::read(&zip2)?);
        assert!(check_safe_host_path(Path::new("/etc/evil"), "--out-dir").is_err());

        // Mock Stock CMU rootfs: usb-entry verifies SHA256SUMS and refuses missing bundle
        // while keeping Stock /jci/scripts/stage_1.sh 100% untouched.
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
        assert!(err.to_string().contains("cmu-boot.toml"));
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
}
