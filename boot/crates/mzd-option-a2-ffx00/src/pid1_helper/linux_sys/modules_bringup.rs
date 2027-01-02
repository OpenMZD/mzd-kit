// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-phase Stock `3.0.35` kernel module bring-up and RAII read-only Stock rootfs guard
//! (`/dev/ffx01p1` on `/newroot`).

use super::{
    MS_NOATIME, MS_RDONLY, VipKeepaliveGuard, insmod_file, is_fs_registered, is_mountpoint_active,
    mount_fs, umount_path, wait_block_dev, wait_char_dev,
};
use crate::OptionA2Error;
use crate::pid1_helper::{
    USB_STORAGE_OPTIONAL_MODULE_REL_PATHS, VFAT_OPTIONAL_MODULE_REL_PATHS, VIP_SPI_DEV,
    parse_elf_pt_interp, resolve_ext4_module_paths, resolve_mmc_module_paths,
    resolve_modules_dep_chain, resolve_relfs_module_paths, resolve_spidev_module_path,
    resolve_under_root,
};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Requirements driving two-phase Stock module bring-up and VIP keepalive enforcement.
#[derive(Debug, Clone, Copy)]
pub(in crate::pid1_helper) struct StockModulePlan {
    pub(in crate::pid1_helper) need_mmc: bool,
    pub(in crate::pid1_helper) need_storage: bool,
    pub(in crate::pid1_helper) need_vip: bool,
}

fn try_insmod_optional_set(rootfs_root: &Path, release: &str, rels: &[&str]) {
    let mods_root = rootfs_root.join("lib/modules");
    for rel in rels {
        for cand_dir in [mods_root.join(release), mods_root.join("3.0.35")] {
            let p = cand_dir.join(rel);
            if let Ok(m) = std::fs::symlink_metadata(&p)
                && m.file_type().is_file()
            {
                match insmod_file(&p) {
                    Ok(()) => println!("GL_FLASH_HELPER_INSMOD_OK: {}", p.display()),
                    Err(e) => eprintln!("GL_FLASH_HELPER_INSMOD_WARN: {}: {e}", p.display()),
                }
                break;
            }
        }
    }
}

fn is_kernel_module_loaded(mod_name: &str) -> bool {
    let Ok(txt) = std::fs::read_to_string("/proc/modules") else {
        return false;
    };
    let norm = mod_name.replace('-', "_");
    txt.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|n| n.replace('-', "_") == norm)
    })
}

fn start_vip_keepalive(
    spidev_res: Result<(), String>,
    need_vip: bool,
) -> Result<Option<VipKeepaliveGuard>, String> {
    match spidev_res.and_then(|()| VipKeepaliveGuard::start()) {
        Ok(g) => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "GL_FLASH_HELPER_VIP_STARTED: dev={VIP_SPI_DEV} required={need_vip}"
            ));
            Ok(Some(g))
        }
        Err(e) if need_vip => Err(format!(
            "VIP SPI keepalive required for long flash (>20s WDT): {e}"
        )),
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "GL_FLASH_HELPER_VIP_WARN: {e} (proceeding with fast 512 B Sector-0 revert)"
            ));
            Ok(None)
        }
    }
}

fn load_spidev_module(newroot: &Path, release: &str, spi_ready: bool) -> Result<(), String> {
    if spi_ready {
        return Ok(());
    }
    let ko = resolve_spidev_module_path(newroot, release).ok_or_else(|| {
        format!("spidev.ko not found under /newroot/lib/modules/{{{release},3.0.35,*}}")
    })?;
    insmod_file(&ko).map_err(|e| format!("insmod {}: {e}", ko.display()))?;
    println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display());
    if wait_char_dev(
        Path::new(VIP_SPI_DEV),
        "/sys/class/spidev/spidev1.0/dev",
        20,
        Duration::from_millis(100),
    ) {
        Ok(())
    } else {
        Err(format!(
            "{VIP_SPI_DEV} did not appear within 2 s after spidev.ko"
        ))
    }
}

fn load_storage_modules_phase_b(
    newroot: &Path,
    release: &str,
    plan: StockModulePlan,
) -> Result<(), String> {
    // Load Stock 3.0.35 eMMC stack (`mmc_core -> sdhci -> sdhci-platform -> mmc_block`)
    // whenever Path A or eMMC `boot1` (`MZF1` anchor / scrub) needs `/dev/mmcblk0*`.
    if plan.need_mmc {
        let mmc_mods = resolve_mmc_module_paths(newroot, release);
        for ko in &mmc_mods {
            match insmod_file(ko) {
                Ok(()) => println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display()),
                Err(e) => {
                    if plan.need_storage {
                        return Err(format!("insmod mmc dep {}: {e}", ko.display()));
                    }
                    eprintln!("GL_FLASH_HELPER_INSMOD_WARN: {}: {e}", ko.display());
                }
            }
        }
    }

    if !plan.need_storage {
        return Ok(());
    }

    // P0-3: Stock 3.0.35 ships ext4 as loadable modules (`mbcache -> jbd2 -> ext4`).
    if !is_fs_registered("ext4") {
        let ext4_mods = resolve_ext4_module_paths(newroot, release);
        for ko in &ext4_mods {
            insmod_file(ko).map_err(|e| format!("insmod ext4 dep {}: {e}", ko.display()))?;
            println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display());
        }
        if !is_fs_registered("ext4") {
            return Err("ext4 still absent from /proc/filesystems after insmod".to_string());
        }
    }
    if !is_fs_registered("vfat") {
        try_insmod_optional_set(newroot, release, &VFAT_OPTIONAL_MODULE_REL_PATHS);
    }

    // Stock 3.0.35 compiles ehci/usbcore/scsi/sd_mod/vfat built-in, while
    // usb-storage.ko is a loadable module on RO /dev/ffx01p1. Prefer exact
    // modules.dep dependency chain resolution, falling back to canonical paths.
    let usb_chain = resolve_modules_dep_chain(newroot, release, "usb-storage.ko");
    if !usb_chain.is_empty() {
        for ko in &usb_chain {
            match insmod_file(ko) {
                Ok(()) => println!("GL_FLASH_HELPER_INSMOD_OK: {}", ko.display()),
                Err(e) => eprintln!("GL_FLASH_HELPER_INSMOD_WARN: {}: {e}", ko.display()),
            }
        }
    } else {
        try_insmod_optional_set(newroot, release, &USB_STORAGE_OPTIONAL_MODULE_REL_PATHS);
    }
    Ok(())
}

/// Result of two-phase Stock module bring-up (active VIP keepalive guard + optional Stock
/// region probed during the single RO `/newroot` mount window).
pub(in crate::pid1_helper) struct StockBringupResult {
    pub(in crate::pid1_helper) vip_guard: Option<VipKeepaliveGuard>,
    pub(in crate::pid1_helper) detected_region: Option<mzd_boot_layout::RegionProfile>,
}

/// Two-phase Stock module bring-up via strictly read-only `/dev/ffx01p1` relfs mount
/// (`MS_RDONLY | MS_NOATIME`):
/// 1. **Phase A (fast VIP bring-up):** Load `spidev.ko`, wait for `/dev/spidev1.0`, and
///    IMMEDIATELY start [`VipKeepaliveGuard`] so Renesas VIP SPI `0x0030` + `DO_WDI` is
///    already feeding the 20 s hardware watchdog BEFORE any slow eMMC/USB driver probes.
/// 2. **Phase B (storage modules + Stock region probe under live VIP protection):** Load eMMC
///    (`mmc_core -> sdhci -> sdhci-platform -> mmc_block`) and Path A (`mbcache -> jbd2 -> ext4`,
///    optional `vfat`, `usb-storage`) modules and read `/newroot/jci/version.ini` once while
///    `/newroot` is already mounted RO, then unconditionally unmount `/newroot` via
///    [`RoStockRootGuard`] BEFORE returning (guaranteeing `/newroot` is NEVER mounted during
///    `/dev/ffx00` writes!).
pub(in crate::pid1_helper) fn load_stock_modules_and_start_vip(
    release: &str,
    plan: StockModulePlan,
) -> Result<StockBringupResult, (Option<VipKeepaliveGuard>, String)> {
    let spi_ready = std::fs::symlink_metadata(Path::new(VIP_SPI_DEV))
        .map(|m| m.file_type().is_char_device())
        .unwrap_or(false);
    let mmc_ready = !plan.need_mmc || Path::new("/sys/block/mmcblk0/dev").exists();
    let storage_ready = !plan.need_storage
        || (is_fs_registered("ext4")
            && (is_kernel_module_loaded("usb_storage")
                || Path::new("/sys/module/usb_storage").exists()));

    if spi_ready && mmc_ready && storage_ready {
        return start_vip_keepalive(Ok(()), plan.need_vip)
            .map(|vip_guard| StockBringupResult {
                vip_guard,
                detected_region: None,
            })
            .map_err(|e| (None, e));
    }

    if !is_fs_registered("relfs") {
        let relfs_mods = resolve_relfs_module_paths(Path::new("/lib/modules"), release);
        for mpath in &relfs_mods {
            insmod_file(mpath).map_err(|e| (None, format!("insmod {}: {e}", mpath.display())))?;
            println!("GL_FLASH_HELPER_INSMOD_OK: {}", mpath.display());
        }
    }

    if !wait_block_dev(
        Path::new("/dev/ffx01p1"),
        "/sys/block/ffx01/ffx01p1/dev",
        30,
        Duration::from_millis(100),
    ) {
        return Err((None, "/dev/ffx01p1 did not appear within 3 s".to_string()));
    }

    let newroot = Path::new("/newroot");
    if let Ok(m) = std::fs::symlink_metadata(newroot)
        && m.file_type().is_symlink()
    {
        return Err((None, "refusing symlink /newroot".to_string()));
    }

    // RAII read-only mount (`MS_RDONLY | MS_NOATIME`): guarantees `/newroot` is ALWAYS
    // unmounted on every exit path before any `/dev/ffx00` write or reboot!
    let ro_root = RoStockRootGuard::mount().map_err(|e| (None, e.to_string()))?;

    // --- Phase A: load spidev.ko FIRST and start VIP SPI + DO_WDI immediately! ---
    let spidev_res = load_spidev_module(newroot, release, spi_ready);
    let vip_guard = match start_vip_keepalive(spidev_res, plan.need_vip) {
        Ok(g) => g,
        Err(e) => {
            drop(ro_root);
            return Err((None, e));
        }
    };

    // --- Phase B: load eMMC & Path A storage modules + read Stock region while VIP is active ---
    let storage_res = load_storage_modules_phase_b(newroot, release, plan);
    let detected_region = read_stock_region_profile_from_mounted_newroot();

    // ALWAYS unmount /newroot immediately before returning or writing to /dev/ffx00!
    drop(ro_root);
    if let Err(e) = storage_res {
        return Err((vip_guard, e));
    }
    Ok(StockBringupResult {
        vip_guard,
        detected_region: Some(detected_region),
    })
}

/// RAII guard mounting `/dev/ffx01p1` strictly read-only on `/newroot` ONLY for the duration
/// of a Stock userspace tool invocation (`mkfs.relfs`, `fsck.relfs`, `mkfs.ext4`), guaranteeing
/// `/newroot` is NEVER mounted during any `/dev/ffx00` NAND write!
pub(super) struct RoStockRootGuard;

impl RoStockRootGuard {
    pub(super) fn mount() -> Result<Self, OptionA2Error> {
        let newroot = Path::new("/newroot");
        let _ = std::fs::create_dir_all(newroot);
        if !is_mountpoint_active("/newroot") {
            mount_fs(
                "/dev/ffx01p1",
                "/newroot",
                "relfs",
                MS_RDONLY | MS_NOATIME,
                "",
            )
            .map_err(OptionA2Error::Io)?;
        }
        Ok(Self)
    }

    pub(super) fn run_tool(
        &self,
        tool_candidates: &[&str],
        args: &[String],
        ctx: &str,
    ) -> Result<(), OptionA2Error> {
        let mut found: Option<PathBuf> = None;
        for rel in tool_candidates {
            if let Some(p) = resolve_under_root(Path::new("/newroot"), rel) {
                found = Some(p);
                break;
            }
        }
        let tool_path = found.ok_or_else(|| {
            OptionA2Error::Io(format!(
                "{ctx}: tool not found under RO /newroot ({tool_candidates:?})"
            ))
        })?;

        // Read first 4 KiB to detect dynamic ELF PT_INTERP and invoke via Stock's own ld.so.
        let mut hdr_buf = vec![0u8; 4096];
        let n = File::open(&tool_path)
            .and_then(|mut f| f.read(&mut hdr_buf))
            .map_err(|e| OptionA2Error::Io(format!("{ctx}: read {}: {e}", tool_path.display())))?;
        hdr_buf.truncate(n);

        let mut cmd = if let Some(interp) = parse_elf_pt_interp(&hdr_buf) {
            let ld_path = resolve_under_root(Path::new("/newroot"), &interp).ok_or_else(|| {
                OptionA2Error::Io(format!(
                    "{ctx}: dynamic linker `{interp}` not found under RO /newroot"
                ))
            })?;
            let mut c = Command::new(&ld_path);
            c.arg("--library-path")
                .arg("/newroot/lib:/newroot/usr/lib:/newroot/lib/arm-linux-gnueabihf:/newroot/usr/lib/arm-linux-gnueabihf")
                .arg(&tool_path);
            c
        } else {
            Command::new(&tool_path)
        };
        // Honor Stock's own `/etc/mke2fs.conf` when running `mkfs.ext4` without chroot so
        // `mke2fs 1.42.6` formats Stock-3.0.35-compatible ext4 features (journal + extents).
        if let Some(mke2fs_conf) = resolve_under_root(Path::new("/newroot"), "/etc/mke2fs.conf") {
            cmd.env("MKE2FS_CONFIG", mke2fs_conf);
        }
        cmd.args(args);
        let out = cmd
            .output()
            .map_err(|e| OptionA2Error::Io(format!("{ctx}: exec {}: {e}", tool_path.display())))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Err(OptionA2Error::Io(format!(
                "{ctx}: `{}` exited {}: {} {}",
                tool_path.display(),
                out.status,
                stdout.trim(),
                stderr.trim()
            )));
        }
        Ok(())
    }
}

fn read_stock_region_profile_from_mounted_newroot() -> mzd_boot_layout::RegionProfile {
    use mzd_boot_layout::RegionProfile;
    let fallback_mib = RegionProfile::Eu.min_p1_mib();
    let bytes = match mzd_boot_kexec::toob::read_regular_bounded(
        Path::new("/newroot/jci/version.ini"),
        64 * 1024,
    ) {
        Ok(b) => b,
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STOCK_REGION_FALLBACK_WARN: read /newroot/jci/version.ini failed ({e}); defaulting to EU floor ({fallback_mib} MiB)"
            ));
            return RegionProfile::Eu;
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(t) => t,
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STOCK_REGION_FALLBACK_WARN: /newroot/jci/version.ini invalid UTF-8 ({e}); defaulting to EU floor ({fallback_mib} MiB)"
            ));
            return RegionProfile::Eu;
        }
    };
    match RegionProfile::try_from_version_ini(text) {
        Ok(region) => region,
        Err(raw) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STOCK_REGION_FALLBACK_WARN: unrecognized/missing JCI_SW_FLAVOR ({raw:?}); defaulting to EU floor ({fallback_mib} MiB)"
            ));
            RegionProfile::Eu
        }
    }
}

/// Standalone fallback (used ONLY on Stage 2 self-reexec where `load_stock_modules_and_start_vip`
/// short-circuited without mounting `/newroot`): mounts `/dev/ffx01p1` strictly RO via
/// [`RoStockRootGuard`], parses `/newroot/jci/version.ini` (logging loudly on fallback), and
/// unconditionally unmounts `/newroot` before returning.
pub(crate) fn read_stock_region_profile_ro() -> mzd_boot_layout::RegionProfile {
    let _ro_root = match RoStockRootGuard::mount() {
        Ok(g) => g,
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_STOCK_REGION_FALLBACK_WARN: mount RO /newroot failed ({e}); defaulting to EU floor ({} MiB)",
                mzd_boot_layout::RegionProfile::Eu.min_p1_mib()
            ));
            return mzd_boot_layout::RegionProfile::Eu;
        }
    };
    read_stock_region_profile_from_mounted_newroot()
}

impl Drop for RoStockRootGuard {
    fn drop(&mut self) {
        umount_path("/newroot");
    }
}
