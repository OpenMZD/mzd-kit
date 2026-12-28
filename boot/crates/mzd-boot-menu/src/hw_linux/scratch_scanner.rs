// SPDX-License-Identifier: GPL-3.0-or-later
//! Live non-blocking removable USB/SD scratch media scanner for Option 2A Uninstall
//! (`>= 3 GiB` free + write-test, gated strictly to `Screen::ConfirmUninstall`).

use super::jobs::{spawn_blocking_io_job, KeepaliveWorkerToken, NonBlockingJob};
use super::linux_ffi::{
    mount, statvfs_free_bytes, EBUSY_ERRNO, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY, MS_REMOUNT,
    O_CLOEXEC, O_NOFOLLOW,
};
use super::rcu_umount::umount2_detach_best_effort;
use super::sysfs::{
    classify_removable_scratch_kind, ensure_dev_node_from_sysfs, sniff_unsupported_fs_magic,
    SysfsDevKind, UnsupportedFsKind,
};
use crate::state::{MenuInput, ScratchIssue, ScratchMedia};
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeScratchResult {
    Ready,
    InsufficientSpace,
    UnsupportedFs(UnsupportedFsKind),
    WriteProtected,
    NotSuitable,
    Busy,
}

fn sniff_dev_unsupported_fs(dev: &str) -> Option<UnsupportedFsKind> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_CLOEXEC)
        .open(dev)
        .ok()?;
    let mut buf = [0u8; 512];
    f.read_exact(&mut buf).ok()?;
    sniff_unsupported_fs_magic(&buf)
}

pub(super) fn probe_dir_rw_min_bytes(dir: &Path, min_free_bytes: u64) -> bool {
    let enough_space = statvfs_free_bytes(dir)
        .map(|b| b >= min_free_bytes)
        .unwrap_or(false);
    if !enough_space {
        return false;
    }
    let probe = dir.join(format!(".mzd-boot-probe.{}", std::process::id()));
    let _ = fs::remove_file(&probe);
    let w_ok = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .and_then(|mut f| {
            f.write_all(&[0xA5u8; 512])?;
            f.sync_all()
        })
        .is_ok();
    let _ = fs::remove_file(&probe);
    w_ok
}

struct ScratchInFlight {
    dev: String,
    kind: ScratchMedia,
    is_active_usb: bool,
    job: NonBlockingJob<ProbeScratchResult>,
}

/// Live removable USB/SD scratch scanner for Option 2A Uninstall (`>= 3 GiB` free + write-test,
/// detecting RO/exFAT/NTFS/low-space SD cards explicitly so the driver gets clear guidance and
/// coordinating cleanly with `LiveUsbScanner`'s RO mount so an inserted OS USB stick never hits `-EBUSY`).
/// Strictly non-blocking (`try_recv()`) and gated strictly to `Screen::ConfirmUninstall`.
pub(super) struct LiveScratchScanner {
    mount_dir: PathBuf,
    pub(super) ready_dev: Option<(String, ScratchMedia)>,
    pub(super) rejected_devs: Vec<(String, Option<ScratchIssue>)>,
    pub(super) busy_backoff: Vec<(String, Instant)>,
    pub(super) last_issue: Option<ScratchIssue>,
    in_flight: Option<ScratchInFlight>,
}

impl LiveScratchScanner {
    const MIN_FREE_BYTES: u64 = 3 * 1024 * 1024 * 1024;
    const BUSY_BACKOFF: Duration = Duration::from_secs(2);

    pub(super) fn new() -> Self {
        let mount_dir = if Path::new("/run").is_dir() {
            PathBuf::from("/run/mzd-boot/scratch")
        } else {
            PathBuf::from("/tmp/mzd-boot-scratch")
        };
        Self {
            mount_dir,
            ready_dev: None,
            rejected_devs: Vec::new(),
            busy_backoff: Vec::new(),
            last_issue: None,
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
            return !meta.file_type().is_symlink() && meta.is_dir();
        }
        if fs::create_dir_all(&self.mount_dir).is_err() {
            return false;
        }
        fs::symlink_metadata(&self.mount_dir)
            .map(|m| !m.file_type().is_symlink() && m.is_dir())
            .unwrap_or(false)
    }

    fn list_removable_parts() -> Vec<(String, ScratchMedia, bool)> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir("/sys/block") else {
            return out;
        };
        let mut disks: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("sd") && n.len() <= 4)
            .collect();
        disks.sort();
        for disk in disks {
            let rem = fs::read_to_string(format!("/sys/block/{disk}/removable"))
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            if !rem {
                continue;
            }
            // Skip empty card-reader slots (e.g. `Generic Ultra HS-COMBO` with no SD inserted -> size == 0).
            let size_sectors = fs::read_to_string(format!("/sys/block/{disk}/size"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            if size_sectors == 0 {
                continue;
            }
            let ro = fs::read_to_string(format!("/sys/block/{disk}/ro"))
                .map(|s| s.trim() == "1")
                .unwrap_or(true);
            let vendor =
                fs::read_to_string(format!("/sys/block/{disk}/device/vendor")).unwrap_or_default();
            let model =
                fs::read_to_string(format!("/sys/block/{disk}/device/model")).unwrap_or_default();
            let kind = classify_removable_scratch_kind(&vendor, &model);
            let mut found = false;
            for p in 1..=4u8 {
                let cand = format!("/dev/{disk}{p}");
                let sysfs_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
                match ensure_dev_node_from_sysfs(
                    Path::new(&cand),
                    Path::new(&sysfs_dev),
                    SysfsDevKind::Block,
                ) {
                    Ok(true) => {
                        out.push((cand, kind, ro));
                        found = true;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("MZD_BOOT_SCRATCH_DEV_ERR: {cand}: {e}");
                    }
                }
            }
            if !found {
                let whole = format!("/dev/{disk}");
                let sysfs_dev = format!("/sys/block/{disk}/dev");
                match ensure_dev_node_from_sysfs(
                    Path::new(&whole),
                    Path::new(&sysfs_dev),
                    SysfsDevKind::Block,
                ) {
                    Ok(true) => out.push((whole, kind, ro)),
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("MZD_BOOT_SCRATCH_DEV_ERR: {whole}: {e}");
                    }
                }
            }
        }
        out
    }

    /// Probe an already-RO-mounted OS USB mountpoint cleanly without triggering `-EBUSY`:
    /// checks `statvfs` free space while RO first, then performs a brief `MS_REMOUNT` rw ->
    /// 512 B create+write+fsync+unlink -> unconditional `MS_REMOUNT | MS_RDONLY`.
    fn probe_already_mounted_ro_3gib(existing_mount: &Path) -> ProbeScratchResult {
        let enough_space = statvfs_free_bytes(existing_mount)
            .map(|b| b >= Self::MIN_FREE_BYTES)
            .unwrap_or(false);
        if !enough_space {
            return ProbeScratchResult::InsufficientSpace;
        }
        let Ok(ctgt) = CString::new(existing_mount.to_string_lossy().as_bytes()) else {
            return ProbeScratchResult::NotSuitable;
        };
        // SAFETY: Valid NUL-terminated mountpoint; strictly brief MS_REMOUNT rw for 512 B probe.
        let rw_rc = unsafe {
            mount(
                ptr::null(),
                ctgt.as_ptr(),
                ptr::null(),
                MS_REMOUNT | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                ptr::null(),
            )
        };
        if rw_rc != 0 {
            return ProbeScratchResult::WriteProtected;
        }
        let ok = probe_dir_rw_min_bytes(existing_mount, Self::MIN_FREE_BYTES);
        // Always restore strictly read-only mount immediately!
        // SAFETY: Valid NUL-terminated mountpoint.
        unsafe {
            let _ = mount(
                ptr::null(),
                ctgt.as_ptr(),
                ptr::null(),
                MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC,
                ptr::null(),
            );
        }
        if ok {
            ProbeScratchResult::Ready
        } else {
            ProbeScratchResult::WriteProtected
        }
    }

    fn probe_rw_3gib_at(
        _worker: KeepaliveWorkerToken,
        mount_dir: &Path,
        dev: &str,
        active_usb_mount: Option<(&str, &Path)>,
    ) -> ProbeScratchResult {
        if let Some((usb_dev, usb_dir)) = active_usb_mount {
            if usb_dev == dev {
                return Self::probe_already_mounted_ro_3gib(usb_dir);
            }
        }
        let Ok(csrc) = CString::new(dev.as_bytes()) else {
            return ProbeScratchResult::NotSuitable;
        };
        let Ok(ctgt) = CString::new(mount_dir.to_string_lossy().as_bytes()) else {
            return ProbeScratchResult::NotSuitable;
        };
        let mut mounted = false;
        let mut saw_ebusy = false;
        for fstype in ["vfat", "ext4"] {
            let Ok(cfs) = CString::new(fstype) else {
                continue;
            };
            // SAFETY: Valid NUL-terminated strings; brief RW mount strictly for statvfs + probe.
            let rc = unsafe {
                mount(
                    csrc.as_ptr(),
                    ctgt.as_ptr(),
                    cfs.as_ptr(),
                    MS_NOSUID | MS_NODEV | MS_NOEXEC,
                    ptr::null(),
                )
            };
            if rc == 0 {
                mounted = true;
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() == Some(EBUSY_ERRNO) {
                saw_ebusy = true;
            }
        }
        if !mounted {
            if saw_ebusy {
                return ProbeScratchResult::Busy;
            }
            if let Some(fs_kind) = sniff_dev_unsupported_fs(dev) {
                return ProbeScratchResult::UnsupportedFs(fs_kind);
            }
            return ProbeScratchResult::NotSuitable;
        }

        let enough_space = statvfs_free_bytes(mount_dir)
            .map(|b| b >= Self::MIN_FREE_BYTES)
            .unwrap_or(false);
        let res = if !enough_space {
            ProbeScratchResult::InsufficientSpace
        } else if probe_dir_rw_min_bytes(mount_dir, Self::MIN_FREE_BYTES) {
            ProbeScratchResult::Ready
        } else {
            ProbeScratchResult::WriteProtected
        };

        // Always unmount immediately so user files stay completely safe!
        umount2_detach_best_effort(mount_dir);
        res
    }

    pub(super) fn is_busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub(super) fn active_dev(&self) -> Option<&str> {
        self.ready_dev.as_ref().map(|(d, _)| d.as_str())
    }

    fn emit_updated_issue(&mut self, out: &mut Vec<MenuInput>) {
        let next_issue = self.rejected_devs.iter().filter_map(|(_, iss)| *iss).next();
        if next_issue != self.last_issue {
            self.last_issue = next_issue;
            out.push(MenuInput::ScratchIssueChanged(next_issue));
        }
    }

    fn apply_probe_result(
        &mut self,
        dev: String,
        kind: ScratchMedia,
        is_active_usb: bool,
        outcome: Result<ProbeScratchResult, String>,
        out: &mut Vec<MenuInput>,
    ) -> bool {
        let probe_res = match outcome {
            Ok(res) => res,
            Err(worker_err) => {
                eprintln!("MZD_BOOT_SCRATCH_PROBE_WORKER_ERR: dev={dev} err={worker_err}");
                if !is_active_usb {
                    umount2_detach_best_effort(&self.mount_dir);
                }
                ProbeScratchResult::NotSuitable
            }
        };
        match probe_res {
            ProbeScratchResult::Ready => {
                self.ready_dev = Some((dev, kind));
                self.last_issue = None;
                out.push(MenuInput::ScratchMediaChanged(Some(kind)));
                false
            }
            ProbeScratchResult::UnsupportedFs(fs_kind) => {
                let issue = (kind == ScratchMedia::SdCard).then_some(match fs_kind {
                    UnsupportedFsKind::Exfat => ScratchIssue::ExfatSd,
                    UnsupportedFsKind::Ntfs => ScratchIssue::NtfsSd,
                    UnsupportedFsKind::Unformatted => ScratchIssue::UnformattedSd,
                });
                self.rejected_devs.push((dev, issue));
                self.emit_updated_issue(out);
                true
            }
            ProbeScratchResult::InsufficientSpace => {
                let issue =
                    (kind == ScratchMedia::SdCard).then_some(ScratchIssue::InsufficientSpaceSd);
                self.rejected_devs.push((dev, issue));
                self.emit_updated_issue(out);
                true
            }
            ProbeScratchResult::WriteProtected => {
                let issue = (kind == ScratchMedia::SdCard).then_some(ScratchIssue::ReadOnlySd);
                self.rejected_devs.push((dev, issue));
                self.emit_updated_issue(out);
                true
            }
            ProbeScratchResult::NotSuitable => {
                self.rejected_devs.push((dev, None));
                self.emit_updated_issue(out);
                true
            }
            ProbeScratchResult::Busy => {
                // Never permanently blacklist a transiently busy device; back off 2 s.
                let until = Instant::now() + Self::BUSY_BACKOFF;
                self.busy_backoff.retain(|(d, _)| d != &dev);
                self.busy_backoff.push((dev, until));
                true
            }
        }
    }

    /// Strictly non-blocking check on an in-flight scratch probe worker (`0` blocking waits).
    /// Returns `true` if a non-Ready result arrived so the next candidate can start promptly.
    pub(super) fn try_collect_in_flight(&mut self, out: &mut Vec<MenuInput>) -> bool {
        let Some(mut active) = self.in_flight.take() else {
            return false;
        };
        match active.job.try_take() {
            None => {
                self.in_flight = Some(active);
                false
            }
            Some(outcome) => {
                self.apply_probe_result(active.dev, active.kind, active.is_active_usb, outcome, out)
            }
        }
    }

    /// Strictly non-blocking scratch probe step (spawns at most ONE background worker and
    /// returns immediately with **0 ms** UI stall).
    pub(super) fn poll_nonblocking(
        &mut self,
        active_usb_mount: Option<(&str, &Path)>,
        out: &mut Vec<MenuInput>,
    ) {
        let _ = self.try_collect_in_flight(out);
        if self.in_flight.is_some() {
            return;
        }

        let now = Instant::now();
        let parts = Self::list_removable_parts();
        self.rejected_devs
            .retain(|(d, _)| parts.iter().any(|(p, _, _)| p == d));
        self.busy_backoff
            .retain(|(d, until)| *until > now && parts.iter().any(|(p, _, _)| p == d));

        if let Some((ref active_dev, _)) = self.ready_dev {
            if !parts.iter().any(|(p, _, ro)| p == active_dev && !ro) {
                self.ready_dev = None;
                out.push(MenuInput::ScratchMediaChanged(None));
            } else {
                return;
            }
        }

        for (dev, kind, ro) in &parts {
            if self.rejected_devs.iter().any(|(d, _)| d == dev)
                || self.busy_backoff.iter().any(|(d, _)| d == dev)
            {
                continue;
            }
            if *ro {
                let issue = (*kind == ScratchMedia::SdCard).then_some(ScratchIssue::ReadOnlySd);
                self.rejected_devs.push((dev.clone(), issue));
                continue;
            }
            let is_active_usb = active_usb_mount
                .map(|(usb_dev, _)| usb_dev == dev.as_str())
                .unwrap_or(false);
            if !is_active_usb && !self.prepare_mount_dir() {
                self.rejected_devs.push((dev.clone(), None));
                continue;
            }
            let mount_dir_owned = self.mount_dir.clone();
            let dev_owned = dev.clone();
            let active_usb_owned = active_usb_mount.map(|(d, p)| (d.to_string(), p.to_path_buf()));
            match spawn_blocking_io_job("mzd-scratch-io", move |worker, _cancel| {
                let active_ref = active_usb_owned
                    .as_ref()
                    .map(|(d, p)| (d.as_str(), p.as_path()));
                Self::probe_rw_3gib_at(worker, &mount_dir_owned, &dev_owned, active_ref)
            }) {
                Ok(job) => {
                    self.in_flight = Some(ScratchInFlight {
                        dev: dev.clone(),
                        kind: *kind,
                        is_active_usb,
                        job,
                    });
                    break;
                }
                Err(e) => {
                    eprintln!("MZD_BOOT_SCRATCH_PROBE_WORKER_ERR: dev={dev} err={e}");
                    self.rejected_devs.push((dev.clone(), None));
                }
            }
        }

        // Pick the highest-priority SD card issue (if any) so ConfirmUninstall can explain why.
        self.emit_updated_issue(out);
    }

    fn clear_cached_state(&mut self) {
        self.ready_dev = None;
        self.rejected_devs.clear();
        self.busy_backoff.clear();
        self.last_issue = None;
    }

    pub(super) fn reset_on_leave_confirm_uninstall<K: FnMut()>(&mut self, keepalive: K) {
        self.cancel_and_join_with_keepalive(keepalive);
        self.clear_cached_state();
    }

    pub(super) fn cancel_and_join_with_keepalive<K: FnMut()>(&mut self, keepalive: K) {
        if let Some(active) = self.in_flight.take() {
            let res = active
                .job
                .join_with_keepalive(true, Duration::from_millis(40), keepalive);
            if res.is_err() && !active.is_active_usb {
                umount2_detach_best_effort(&self.mount_dir);
            }
        }
    }
}

impl Drop for LiveScratchScanner {
    fn drop(&mut self) {
        if let Some(active) = self.in_flight.take() {
            let res = active
                .job
                .join_with_keepalive(true, Duration::from_millis(10), || {});
            if res.is_err() && !active.is_active_usb {
                umount2_detach_best_effort(&self.mount_dir);
            }
        }
    }
}
