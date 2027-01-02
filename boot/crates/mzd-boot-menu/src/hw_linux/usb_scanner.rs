// SPDX-License-Identifier: GPL-3.0-or-later
//! Live non-blocking removable `/dev/sd*` USB OS bundle scanner (`vfat`/`ext4` read-only mount +
//! cancellable SHA-256 verification).

use super::bundle_staging::build_usb_bundle_info_from_report;
use super::jobs::{spawn_blocking_io_job, KeepaliveWorkerToken, NonBlockingJob};
use super::linux_ffi::{mount, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY};
use super::rcu_umount::umount2_detach_best_effort;
use super::sysfs::list_removable_usb_parts;
use crate::state::UsbBundleInfo;
use mzd_boot_kexec::kexec::{
    discover_mzd_bundles_in_dir, verify_mzd_bundle_cancellable, KexecError,
};
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_USB_MZD_BUNDLES: usize = 8;

enum MountUsbOutcome {
    Mounted,
    NotBundle,
    Cancelled,
}

pub(super) enum UsbProbeOutcome {
    Verified(Vec<UsbBundleInfo>),
    NotBundle,
    Cancelled,
}

pub(super) enum UsbScanEvent {
    Inserted(Vec<UsbBundleInfo>),
    Removed,
}

struct UsbInFlight {
    dev: String,
    job: NonBlockingJob<UsbProbeOutcome>,
}

/// RAII unmount guard for a probed USB mountpoint; call `defuse()` only when handing off
/// a verified bundle mount to `LiveUsbScanner`.
struct MountedUsbGuard<'a> {
    mount_dir: &'a Path,
    armed: bool,
}

impl<'a> MountedUsbGuard<'a> {
    fn new(mount_dir: &'a Path) -> Self {
        Self {
            mount_dir,
            armed: true,
        }
    }

    fn defuse(&mut self) {
        self.armed = false;
    }
}

impl Drop for MountedUsbGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            umount2_detach_best_effort(self.mount_dir);
        }
    }
}

/// Live removable USB `/dev/sd*` scanner (read-only mount, ignores music/charging USBs).
pub(super) struct LiveUsbScanner {
    mount_dir: PathBuf,
    mounted_dev: Option<String>,
    ignored_devs: Vec<String>,
    current_bundles: Vec<UsbBundleInfo>,
    in_flight: Option<UsbInFlight>,
}

impl LiveUsbScanner {
    pub(super) fn new() -> Self {
        let mount_dir = if Path::new("/run").is_dir() {
            PathBuf::from("/run/mzd-boot/usb")
        } else {
            PathBuf::from("/tmp/mzd-boot-usb")
        };
        Self {
            mount_dir,
            mounted_dev: None,
            ignored_devs: Vec::new(),
            current_bundles: Vec::new(),
            in_flight: None,
        }
    }

    fn prepare_mount_dir(&self) -> bool {
        if let Some(parent) = self.mount_dir.parent() {
            if let Ok(meta) = fs::symlink_metadata(parent) {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return false;
                }
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&self.mount_dir) {
            return !meta.file_type().is_symlink() && meta.file_type().is_dir();
        }
        fs::create_dir_all(&self.mount_dir).is_ok()
            && fs::symlink_metadata(&self.mount_dir)
                .map(|m| !m.file_type().is_symlink() && m.is_dir())
                .unwrap_or(false)
    }

    pub(super) fn unmount_current(&mut self) {
        if self.mounted_dev.take().is_some() {
            umount2_detach_best_effort(&self.mount_dir);
        }
        self.current_bundles.clear();
    }

    pub(super) fn take_mount_dir_and_dev(&mut self) -> Option<(PathBuf, String)> {
        self.mounted_dev
            .take()
            .map(|dev| (self.mount_dir.clone(), dev))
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

    fn probe_usb_partition_blocking(
        _worker: KeepaliveWorkerToken,
        dev: &str,
        mount_dir: &Path,
        cancel: &AtomicBool,
    ) -> UsbProbeOutcome {
        match Self::mount_usb_ro_best_effort(dev, mount_dir, cancel) {
            MountUsbOutcome::Mounted => {}
            MountUsbOutcome::NotBundle => return UsbProbeOutcome::NotBundle,
            MountUsbOutcome::Cancelled => return UsbProbeOutcome::Cancelled,
        }
        let mut guard = MountedUsbGuard::new(mount_dir);
        if cancel.load(Ordering::Relaxed) {
            return UsbProbeOutcome::Cancelled;
        }
        let candidates = match discover_mzd_bundles_in_dir(mount_dir) {
            Ok(list) => list,
            Err(err) => {
                crate::diag_log::log_stderr(&format!("MZD_BOOT_USB_SCAN_ERR: dev={dev} err={err}"));
                return UsbProbeOutcome::NotBundle;
            }
        };
        if candidates.is_empty() {
            return UsbProbeOutcome::NotBundle;
        }

        let mut verified_bundles = Vec::new();
        for mzd_path in candidates.into_iter().take(MAX_USB_MZD_BUNDLES) {
            if cancel.load(Ordering::Relaxed) {
                return UsbProbeOutcome::Cancelled;
            }
            let t0 = Instant::now();
            let fname = mzd_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("bundle.mzd");
            match verify_mzd_bundle_cancellable(&mzd_path, cancel) {
                Ok(rep) => {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_USB_VERIFIED: dev={} file={} name={} ms={}",
                        dev,
                        fname,
                        rep.name,
                        t0.elapsed().as_millis()
                    ));
                    verified_bundles.push(build_usb_bundle_info_from_report(mzd_path, rep));
                }
                Err(KexecError::Cancelled) => {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_USB_VERIFY_CANCELLED: dev={} file={} ms={}",
                        dev,
                        fname,
                        t0.elapsed().as_millis()
                    ));
                    return UsbProbeOutcome::Cancelled;
                }
                Err(err) => {
                    crate::diag_log::log_stderr(&format!(
                        "MZD_BOOT_USB_VERIFY_ERR: dev={} file={} ms={} err={}",
                        dev,
                        fname,
                        t0.elapsed().as_millis(),
                        err
                    ));
                }
            }
        }
        if verified_bundles.is_empty() {
            return UsbProbeOutcome::NotBundle;
        }
        if cancel.load(Ordering::Relaxed) {
            return UsbProbeOutcome::Cancelled;
        }
        guard.defuse();
        UsbProbeOutcome::Verified(verified_bundles)
    }

    fn apply_outcome(
        &mut self,
        dev: String,
        outcome: Result<UsbProbeOutcome, String>,
    ) -> (Option<UsbScanEvent>, bool) {
        match outcome {
            Ok(UsbProbeOutcome::Verified(bundles)) => {
                self.mounted_dev = Some(dev);
                self.current_bundles = bundles.clone();
                (Some(UsbScanEvent::Inserted(bundles)), false)
            }
            Ok(UsbProbeOutcome::NotBundle) => {
                self.ignored_devs.push(dev);
                (None, true)
            }
            Ok(UsbProbeOutcome::Cancelled) => (None, false),
            Err(worker_err) => {
                eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={worker_err}");
                umount2_detach_best_effort(&self.mount_dir);
                self.ignored_devs.push(dev);
                (None, true)
            }
        }
    }

    fn refresh_parts_and_check_unplug(&mut self) -> Result<Vec<String>, UsbScanEvent> {
        // Keep `probe_empty_readers = false` on the 4 Hz VIP UI thread so we never run
        // synchronous SCSI `open()` on Mazda's permanently attached empty card reader (`sda`).
        let parts = list_removable_usb_parts(false);
        self.ignored_devs.retain(|d| parts.contains(d));
        if let Some(ref active) = self.mounted_dev {
            if !parts.contains(active) {
                self.unmount_current();
                return Err(UsbScanEvent::Removed);
            }
        }
        Ok(parts)
    }

    fn spawn_probe_job(&self, dev: &str) -> Result<NonBlockingJob<UsbProbeOutcome>, String> {
        let dev_owned = dev.to_string();
        let mount_dir_owned = self.mount_dir.clone();
        spawn_blocking_io_job("mzd-usb-io", move |worker, cancel| {
            Self::probe_usb_partition_blocking(worker, &dev_owned, &mount_dir_owned, &cancel)
        })
    }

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

    pub(super) fn poll_nonblocking(&mut self) -> (Option<UsbScanEvent>, bool) {
        let (ev, probe_next) = self.try_collect_in_flight();
        if ev.is_some() || self.in_flight.is_some() {
            return (ev, probe_next);
        }
        let parts = match self.refresh_parts_and_check_unplug() {
            Ok(p) => p,
            Err(removed) => return (Some(removed), false),
        };
        if !self.current_bundles.is_empty() || !self.prepare_mount_dir() {
            return (None, false);
        }
        if let Some(dev) = parts.into_iter().find(|d| !self.ignored_devs.contains(d)) {
            match self.spawn_probe_job(&dev) {
                Ok(job) => self.in_flight = Some(UsbInFlight { dev, job }),
                Err(e) => {
                    eprintln!("MZD_BOOT_USB_VERIFY_WORKER_ERR: dev={dev} err={e}");
                    self.ignored_devs.push(dev);
                }
            }
        }
        (None, false)
    }

    /// Synchronous keepalive-fed USB scan (used strictly pre-paint on `ConfirmInstall` settle).
    pub(super) fn poll_with_keepalive<K: FnMut()>(
        &mut self,
        mut keepalive: K,
    ) -> Option<UsbScanEvent> {
        let parts = match self.refresh_parts_and_check_unplug() {
            Ok(p) => p,
            Err(removed) => return Some(removed),
        };
        if !self.current_bundles.is_empty() || !self.prepare_mount_dir() {
            return None;
        }
        for dev in parts {
            if self.ignored_devs.contains(&dev) {
                continue;
            }
            let job = match self.spawn_probe_job(&dev) {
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

    pub(super) fn cancel_and_join_with_keepalive<K: FnMut()>(&mut self, keepalive: K) {
        if let Some(active) = self.in_flight.take() {
            let res = active
                .job
                .join_with_keepalive(true, Duration::from_millis(40), keepalive);
            if matches!(res, Ok(UsbProbeOutcome::Verified(_)) | Err(_)) {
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
            if matches!(res, Ok(UsbProbeOutcome::Verified(_)) | Err(_)) {
                umount2_detach_best_effort(&self.mount_dir);
            }
        }
        self.unmount_current();
    }
}
