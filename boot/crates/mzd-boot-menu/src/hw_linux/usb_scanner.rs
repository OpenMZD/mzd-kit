// SPDX-License-Identifier: GPL-3.0-or-later
//! Live non-blocking removable `/dev/sd*` USB OS bundle scanner (`vfat`/`ext4` read-only mount +
//! cancellable SHA-256 verification).

use super::bundle_staging::{load_optional_install_tips, stage_usb_stock_toob_fallback_blocking};
use super::jobs::{spawn_blocking_io_job, KeepaliveWorkerToken, NonBlockingJob};
use super::linux_ffi::{mount, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY};
use super::rcu_umount::umount2_detach_best_effort;
use super::sysfs::{ensure_dev_node_from_sysfs, SysfsDevKind};
use crate::state::{TwoStageBundleInfo, UsbBundleInfo};
use mzd_boot_kexec::kexec::{verify_os_bundle_cancellable, KexecError, VerifiedBundleReport};
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

enum MountUsbOutcome {
    Mounted,
    NotBundle,
    Cancelled,
}

pub(super) enum UsbProbeOutcome {
    Verified {
        info: Box<UsbBundleInfo>,
        recovered_stock_toob: Option<PathBuf>,
    },
    NotBundle,
    Cancelled,
}

pub(super) enum UsbScanEvent {
    Inserted {
        info: Box<UsbBundleInfo>,
        recovered_stock_toob: Option<PathBuf>,
    },
    Removed,
}

struct UsbInFlight {
    dev: String,
    job: NonBlockingJob<UsbProbeOutcome>,
}

/// Live removable USB `/dev/sd*` scanner (read-only mount, ignores music/charging USBs).
/// Runs slow USB 2.0 `mount()` + SHA-256 `verify_os_bundle_cancellable()` + optional stock
/// TOOB staging asynchronously on a cancellable background worker so the Commander UI loop
/// experiences **0 ms** scroll/input stall.
pub(super) struct LiveUsbScanner {
    mount_dir: PathBuf,
    mounted_dev: Option<String>,
    ignored_devs: Vec<String>,
    current_bundle: Option<UsbBundleInfo>,
    in_flight: Option<UsbInFlight>,
}

impl LiveUsbScanner {
    pub(super) fn new() -> Self {
        // Prefer root-owned `/run/mzd-boot/usb` (fall back to `/tmp/mzd-boot-usb` only if
        // `/run` is absent/non-writable); `prepare_mount_dir()` verifies symlink-free before mount.
        let mount_dir = if Path::new("/run").is_dir() {
            PathBuf::from("/run/mzd-boot/usb")
        } else {
            PathBuf::from("/tmp/mzd-boot-usb")
        };
        Self {
            mount_dir,
            mounted_dev: None,
            ignored_devs: Vec::new(),
            current_bundle: None,
            in_flight: None,
        }
    }

    fn prepare_mount_dir(&self) -> bool {
        if let Some(parent) = self.mount_dir.parent() {
            if let Ok(meta) = fs::symlink_metadata(parent) {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return false;
                }
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&self.mount_dir) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return false;
            }
            return true;
        }
        if fs::create_dir_all(&self.mount_dir).is_err() {
            return false;
        }
        fs::symlink_metadata(&self.mount_dir)
            .map(|m| !m.file_type().is_symlink() && m.is_dir())
            .unwrap_or(false)
    }

    fn list_removable_usb_parts() -> Vec<String> {
        let mut parts = Vec::new();
        let Ok(rd) = fs::read_dir("/sys/block") else {
            return parts;
        };
        let mut disks: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("sd") && n.len() <= 4)
            .collect();
        disks.sort();
        for disk in disks {
            let rem_path = format!("/sys/block/{disk}/removable");
            if !fs::read_to_string(&rem_path)
                .map(|s| s.trim() == "1")
                .unwrap_or(false)
            {
                continue;
            }
            // Skip empty card-reader slots (e.g., `Generic Ultra HS-COMBO` with size == 0)
            // so we never materialize or cache-ignore empty slots on CONFIG_DEVTMPFS=n.
            let size_sectors = fs::read_to_string(format!("/sys/block/{disk}/size"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok());
            if size_sectors == Some(0) {
                continue;
            }
            let mut found_part = false;
            for p in 1..=4u8 {
                let cand = format!("/dev/{disk}{p}");
                let sysfs_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
                match ensure_dev_node_from_sysfs(
                    Path::new(&cand),
                    Path::new(&sysfs_dev),
                    SysfsDevKind::Block,
                ) {
                    Ok(true) => {
                        parts.push(cand);
                        found_part = true;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("MZD_BOOT_USB_DEV_ERR: {cand}: {e}");
                    }
                }
            }
            if !found_part {
                let whole = format!("/dev/{disk}");
                let sysfs_dev = format!("/sys/block/{disk}/dev");
                match ensure_dev_node_from_sysfs(
                    Path::new(&whole),
                    Path::new(&sysfs_dev),
                    SysfsDevKind::Block,
                ) {
                    Ok(true) => parts.push(whole),
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("MZD_BOOT_USB_DEV_ERR: {whole}: {e}");
                    }
                }
            }
        }
        parts
    }

    pub(super) fn unmount_current(&mut self) {
        if self.mounted_dev.take().is_some() {
            umount2_detach_best_effort(&self.mount_dir);
        }
        self.current_bundle = None;
    }

    /// Transfer ownership of the active USB mountpoint and block device out of this scanner
    /// so `Drop` does not unmount it before the caller executes `TryUsb` / `InstallUsb`.
    pub(super) fn take_mount_dir_and_dev(&mut self) -> Option<(PathBuf, String)> {
        self.mounted_dev
            .take()
            .map(|dev| (self.mount_dir.clone(), dev))
    }

    #[cfg(test)]
    pub(super) fn for_test_with_mounted(mount_dir: PathBuf, dev: &str) -> Self {
        Self {
            mount_dir,
            mounted_dev: Some(dev.to_string()),
            ignored_devs: Vec::new(),
            current_bundle: None,
            in_flight: None,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub(super) fn mounted_dev(&self) -> Option<&str> {
        self.mounted_dev.as_deref()
    }

    pub(super) fn mount_dir(&self) -> &Path {
        &self.mount_dir
    }

    fn mount_usb_ro_best_effort(
        dev: &str,
        mount_dir: &Path,
        cancel: &AtomicBool,
    ) -> MountUsbOutcome {
        if cancel.load(Ordering::Relaxed) {
            return MountUsbOutcome::Cancelled;
        }
        let Ok(csrc) = CString::new(dev.as_bytes()) else {
            eprintln!("MZD_BOOT_USB_MOUNT_SKIP: dev={dev} (invalid device path)");
            return MountUsbOutcome::NotBundle;
        };
        let Ok(ctgt) = CString::new(mount_dir.to_string_lossy().as_bytes()) else {
            eprintln!("MZD_BOOT_USB_MOUNT_SKIP: dev={dev} (invalid mount dir)");
            return MountUsbOutcome::NotBundle;
        };
        let mut mount_errs = Vec::new();
        for fstype in ["vfat", "ext4"] {
            if cancel.load(Ordering::Relaxed) {
                return MountUsbOutcome::Cancelled;
            }
            let Ok(cfs) = CString::new(fstype) else {
                continue;
            };
            // SAFETY: Valid NUL-terminated strings; strictly read-only mount flags.
            let rc = unsafe {
                mount(
                    csrc.as_ptr(),
                    ctgt.as_ptr(),
                    cfs.as_ptr(),
                    MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                    ptr::null(),
                )
            };
            if rc == 0 {
                return MountUsbOutcome::Mounted;
            }
            mount_errs.push(format!("{fstype}={}", std::io::Error::last_os_error()));
        }
        crate::diag_log::log_stderr(&format!(
            "MZD_BOOT_USB_MOUNT_SKIP: dev={dev} ({})",
            mount_errs.join(", ")
        ));
        MountUsbOutcome::NotBundle
    }

    fn build_usb_bundle_info(dir: PathBuf, rep: VerifiedBundleReport) -> UsbBundleInfo {
        let two_stage = match (
            rep.stage1_bin_path,
            rep.stage1_bin_sha256,
            rep.stage1_version,
            rep.stage2_overlay_path,
            rep.stage2_overlay_sha256,
        ) {
            (Some(s1_rel), Some(s1_sha), Some(s1_ver), Some(s2_rel), Some(s2_sha)) => {
                Some(TwoStageBundleInfo {
                    stage1_bin_path: dir.join(s1_rel),
                    stage1_bin_sha256: s1_sha,
                    stage1_version: s1_ver,
                    stage2_overlay_path: dir.join(s2_rel),
                    stage2_overlay_sha256: s2_sha,
                    slot_initramfs_path: rep.slot_initramfs_path.map(|p| dir.join(p)),
                    slot_initramfs_sha256: rep.slot_initramfs_sha256,
                })
            }
            _ => None,
        };
        let install_tips = load_optional_install_tips(&dir);
        UsbBundleInfo {
            kernel_path: dir.join(&rep.kernel_path),
            dtb_path: dir.join(&rep.dtb_path),
            initramfs_path: rep.initramfs_path.map(|p| dir.join(p)),
            bundle_dir: dir,
            id: rep.id,
            name: rep.name,
            version: rep.version,
            kernel_sha256: rep.kernel_sha256.to_string(),
            dtb_sha256: rep.dtb_sha256.to_string(),
            initramfs_sha256: rep.initramfs_sha256.map(|d| d.to_string()),
            two_stage,
            rootfs_tar_sha256: rep.rootfs_tar_sha256.map(|d| d.to_string()),
            cmdline: rep.cmdline,
            bundled_mzd_boot_sha256: rep.mzd_boot_payload_sha256,
            bundled_mzd_boot_version: rep.mzd_boot_version,
            install_tips,
        }
    }

    fn probe_usb_partition_blocking(
        worker: KeepaliveWorkerToken,
        dev: &str,
        mount_dir: &Path,
        stock_toob_fallback_dst: Option<&Path>,
        cancel: &AtomicBool,
    ) -> UsbProbeOutcome {
        match Self::mount_usb_ro_best_effort(dev, mount_dir, cancel) {
            MountUsbOutcome::Mounted => {}
            MountUsbOutcome::NotBundle => return UsbProbeOutcome::NotBundle,
            MountUsbOutcome::Cancelled => return UsbProbeOutcome::Cancelled,
        }
        if cancel.load(Ordering::Relaxed) {
            umount2_detach_best_effort(mount_dir);
            return UsbProbeOutcome::Cancelled;
        }
        let cand_root = mount_dir.to_path_buf();
        let cand_sub = mount_dir.join("boot");
        let t0 = Instant::now();
        let verified = verify_os_bundle_cancellable(&cand_root, cancel)
            .map(|r| (cand_root, r))
            .or_else(|root_err| {
                if matches!(root_err, KexecError::Cancelled) {
                    return Err(root_err);
                }
                if cand_sub.join("cmu-boot.toml").is_file() {
                    verify_os_bundle_cancellable(&cand_sub, cancel).map(|r| (cand_sub, r))
                } else {
                    Err(root_err)
                }
            });
        let elapsed_ms = t0.elapsed().as_millis();
        match verified {
            Ok((dir, rep)) => {
                if cancel.load(Ordering::Relaxed) {
                    umount2_detach_best_effort(mount_dir);
                    return UsbProbeOutcome::Cancelled;
                }
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_USB_VERIFIED: dev={} name={} ms={}",
                    dev, rep.name, elapsed_ms
                ));
                let recovered_stock_toob = stock_toob_fallback_dst
                    .and_then(|dst| stage_usb_stock_toob_fallback_blocking(worker, &dir, dst));
                if cancel.load(Ordering::Relaxed) {
                    umount2_detach_best_effort(mount_dir);
                    return UsbProbeOutcome::Cancelled;
                }
                UsbProbeOutcome::Verified {
                    info: Box::new(Self::build_usb_bundle_info(dir, rep)),
                    recovered_stock_toob,
                }
            }
            Err(KexecError::Cancelled) => {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_USB_VERIFY_CANCELLED: dev={} ms={}",
                    dev, elapsed_ms
                ));
                umount2_detach_best_effort(mount_dir);
                UsbProbeOutcome::Cancelled
            }
            Err(err) => {
                crate::diag_log::log_stderr(&format!(
                    "MZD_BOOT_USB_VERIFY_ERR: dev={} ms={} err={}",
                    dev, elapsed_ms, err
                ));
                // Not a valid OS USB stick (e.g. music/charging) -> immediately unmount!
                umount2_detach_best_effort(mount_dir);
                UsbProbeOutcome::NotBundle
            }
        }
    }

    fn apply_outcome(
        &mut self,
        dev: String,
        outcome: Result<UsbProbeOutcome, String>,
    ) -> (Option<UsbScanEvent>, bool) {
        match outcome {
            Ok(UsbProbeOutcome::Verified {
                info,
                recovered_stock_toob,
            }) => {
                self.mounted_dev = Some(dev);
                self.current_bundle = Some((*info).clone());
                (
                    Some(UsbScanEvent::Inserted {
                        info,
                        recovered_stock_toob,
                    }),
                    false,
                )
            }
            Ok(UsbProbeOutcome::NotBundle) => {
                self.ignored_devs.push(dev);
                (None, true)
            }
            Ok(UsbProbeOutcome::Cancelled) => (None, false),
            Err(worker_err) => {
                eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={worker_err}");
                // Clean up RCU-safely if worker panicked post-mount.
                umount2_detach_best_effort(&self.mount_dir);
                self.ignored_devs.push(dev);
                (None, true)
            }
        }
    }

    /// Strictly non-blocking check on an in-flight USB worker (`0` blocking waits, `0` sysfs
    /// reads). Returns `(event, probe_next_immediately)`.
    pub(super) fn try_collect_in_flight(&mut self) -> (Option<UsbScanEvent>, bool) {
        let Some(mut active) = self.in_flight.take() else {
            return (None, false);
        };
        match active.job.try_take() {
            None => {
                self.in_flight = Some(active);
                (None, false)
            }
            Some(outcome) => self.apply_outcome(active.dev, outcome),
        }
    }

    /// Non-blocking scan step: collects any completed job, detects unplug of an active USB
    /// mount, and (when `allow_spawn` is true and idle) spawns at most ONE background probe
    /// job before returning immediately with **0 ms** UI stall.
    pub(super) fn poll_nonblocking(
        &mut self,
        stock_toob_fallback_dst: Option<&Path>,
        allow_spawn: bool,
    ) -> (Option<UsbScanEvent>, bool) {
        let (ev, probe_next) = self.try_collect_in_flight();
        if ev.is_some() || self.in_flight.is_some() {
            return (ev, probe_next);
        }

        let parts = Self::list_removable_usb_parts();
        self.ignored_devs.retain(|d| parts.contains(d));

        if let Some(ref active) = self.mounted_dev {
            if !parts.contains(active) {
                self.unmount_current();
                return (Some(UsbScanEvent::Removed), false);
            }
        }
        if self.current_bundle.is_some() || !allow_spawn {
            return (None, false);
        }
        if !self.prepare_mount_dir() {
            return (None, false);
        }

        for dev in parts {
            if self.ignored_devs.contains(&dev) {
                continue;
            }
            let dev_owned = dev.clone();
            let mount_dir_owned = self.mount_dir.clone();
            let fallback_owned = stock_toob_fallback_dst.map(Path::to_path_buf);
            match spawn_blocking_io_job("mzd-usb-io", move |worker, cancel| {
                Self::probe_usb_partition_blocking(
                    worker,
                    &dev_owned,
                    &mount_dir_owned,
                    fallback_owned.as_deref(),
                    &cancel,
                )
            }) {
                Ok(job) => {
                    self.in_flight = Some(UsbInFlight { dev, job });
                }
                Err(e) => {
                    eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={e}");
                    self.ignored_devs.push(dev);
                }
            }
            break;
        }
        (None, false)
    }

    /// Synchronous keepalive-fed USB scan (used strictly pre-paint on `ConfirmInstall`
    /// direct-entry settle and `check_early_boot_trigger_linux`, never inside the live UI
    /// event loop).
    pub(super) fn poll_with_keepalive<K: FnMut()>(
        &mut self,
        stock_toob_fallback_dst: Option<&Path>,
        mut keepalive: K,
    ) -> Option<UsbScanEvent> {
        let parts = Self::list_removable_usb_parts();
        self.ignored_devs.retain(|d| parts.contains(d));

        if let Some(ref active) = self.mounted_dev {
            if !parts.contains(active) {
                self.unmount_current();
                return Some(UsbScanEvent::Removed);
            }
        }
        if self.current_bundle.is_some() {
            return None;
        }
        if !self.prepare_mount_dir() {
            return None;
        }

        for dev in parts {
            if self.ignored_devs.contains(&dev) {
                continue;
            }
            let dev_owned = dev.clone();
            let mount_dir_owned = self.mount_dir.clone();
            let fallback_owned = stock_toob_fallback_dst.map(Path::to_path_buf);
            let job = match spawn_blocking_io_job("mzd-usb-io", move |worker, cancel| {
                Self::probe_usb_partition_blocking(
                    worker,
                    &dev_owned,
                    &mount_dir_owned,
                    fallback_owned.as_deref(),
                    &cancel,
                )
            }) {
                Ok(job) => job,
                Err(worker_err) => {
                    eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={worker_err}");
                    self.ignored_devs.push(dev);
                    continue;
                }
            };
            let outcome = job.join_with_keepalive(false, Duration::from_millis(40), &mut keepalive);
            let (ev, _) = self.apply_outcome(dev, outcome);
            if ev.is_some() {
                return ev;
            }
        }
        None
    }

    /// Cooperatively cancel any in-flight USB probe worker, feed keepalive while joining, and
    /// unmount cleanly if the cancelled worker completed just before noticing cancellation.
    pub(super) fn cancel_and_join_with_keepalive<K: FnMut()>(&mut self, keepalive: K) {
        if let Some(active) = self.in_flight.take() {
            let res = active
                .job
                .join_with_keepalive(true, Duration::from_millis(40), keepalive);
            if matches!(res, Ok(UsbProbeOutcome::Verified { .. }) | Err(_)) {
                umount2_detach_best_effort(&self.mount_dir);
            }
        }
    }
}

impl Drop for LiveUsbScanner {
    fn drop(&mut self) {
        if let Some(active) = self.in_flight.take() {
            let res = active
                .job
                .join_with_keepalive(true, Duration::from_millis(10), || {});
            if matches!(res, Ok(UsbProbeOutcome::Verified { .. }) | Err(_)) {
                umount2_detach_best_effort(&self.mount_dir);
            }
        }
        self.unmount_current();
    }
}
