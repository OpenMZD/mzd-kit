// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux PID-1 [`PathAOps`] backend (`Pid1PathAOps`) operating on `/dev/mmcblk0*`,
//! RelFS/ext4 Stock userspace tools under RO `/newroot`, `/dev/ffx00`, and `/dev/fb0`.

use super::modules_bringup::RoStockRootGuard;
use super::{
    MS_NOATIME, MS_RDONLY, is_mountpoint_active, mount_fs, sync, umount_strict, wait_block_dev,
};
use crate::blkpg;
use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind};
use crate::path_a::{PathAOps, PathAProgressPhase, ProgressEmitKind, ProgressEmitThrottle};
use crate::pid1_helper::{build_mkfs_ext4_args, sync_scratch_media_device};
use crate::{OptionA2Error, WriteSafetyAuth};
use mzd_boot_layout::{
    DiskGeometry, RELFS_BULK_RESTORE_MOUNT_OPTS, build_fsck_relfs_args, build_mkfs_relfs_args,
    validate_relfs_mount_opts,
};
use std::fs::OpenOptions;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MKFS_EXT4_CANDIDATES: &[&str] = &[
    "/sbin/mkfs.ext4",
    "/sbin/mkfs.ext4.e2fsprogs",
    "/usr/sbin/mkfs.ext4",
    "/sbin/mke2fs",
    "/sbin/mke2fs.e2fsprogs",
];

/// Configuration for constructing a [`Pid1PathAOps`] backend.
pub(crate) struct Pid1PathAOpsConfig {
    pub(crate) scratch_dev: PathBuf,
    pub(crate) p1_dir: PathBuf,
    pub(crate) p3_dir: PathBuf,
    pub(crate) p4_dir: Option<PathBuf>,
    pub(crate) ffx00_path: PathBuf,
    pub(crate) boot1_path: Option<PathBuf>,
    pub(crate) auth: WriteSafetyAuth,
    pub(crate) fb_kind: FbProgressKind,
    pub(crate) os_name: String,
    pub(crate) install_tips: Vec<String>,
}

pub(crate) struct Pid1PathAOps<'a> {
    scratch_dev: PathBuf,
    p1_dir: PathBuf,
    p3_dir: PathBuf,
    p4_dir: Option<PathBuf>,
    ffx00_path: PathBuf,
    boot1_path: Option<PathBuf>,
    auth: WriteSafetyAuth,
    fb_prog: &'a mut Fb0ProgressPresenter,
    fb_kind: FbProgressKind,
    os_name: String,
    install_tips: Vec<String>,
    progress_throttle: ProgressEmitThrottle,
    started_at: Instant,
    last_tip_idx: Option<usize>,
}

impl<'a> Pid1PathAOps<'a> {
    pub(crate) fn new(cfg: Pid1PathAOpsConfig, fb_prog: &'a mut Fb0ProgressPresenter) -> Self {
        Self {
            scratch_dev: cfg.scratch_dev,
            p1_dir: cfg.p1_dir,
            p3_dir: cfg.p3_dir,
            p4_dir: cfg.p4_dir,
            ffx00_path: cfg.ffx00_path,
            boot1_path: cfg.boot1_path,
            auth: cfg.auth,
            fb_prog,
            fb_kind: cfg.fb_kind,
            os_name: cfg.os_name,
            install_tips: cfg.install_tips,
            progress_throttle: ProgressEmitThrottle::new(),
            started_at: Instant::now(),
            last_tip_idx: None,
        }
    }
}

impl PathAOps for Pid1PathAOps<'_> {
    fn disk_geometry(&self) -> DiskGeometry {
        if let Ok(raw) = std::fs::read_to_string("/sys/block/mmcblk0/size")
            && let Ok(total_sectors) = raw.trim().parse::<u64>()
            && total_sectors > 0
        {
            return DiskGeometry {
                sector_size: mzd_boot_layout::SECTOR_SIZE,
                total_sectors,
            };
        }
        DiskGeometry::hardware_mmc04g()
    }

    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
            .open("/dev/mmcblk0")
            .map_err(|e| OptionA2Error::Io(format!("open MBR /dev/mmcblk0: {e}")))?;
        let mut buf = [0u8; 512];
        f.read_exact_at(&mut buf, 0)
            .map_err(|e| OptionA2Error::Io(format!("read MBR /dev/mmcblk0: {e}")))?;
        Ok(buf)
    }

    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error> {
        let p1_str = self.p1_dir.to_string_lossy().to_string();
        let p3_str = self.p3_dir.to_string_lossy().to_string();
        umount_strict(&p1_str, "pid1-pre-mbr-p1")?;
        umount_strict(&p3_str, "pid1-pre-mbr-p3")?;
        umount_strict("/tmp/mzd-data", "pid1-pre-mbr-data")?;
        umount_strict("/tmp/mzd-p4", "pid1-pre-mbr-p4")?;

        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
            .open("/dev/mmcblk0")
            .map_err(|e| OptionA2Error::Io(format!("open RW /dev/mmcblk0: {e}")))?;
        f.write_all_at(mbr, 0)
            .map_err(|e| OptionA2Error::Io(format!("write MBR /dev/mmcblk0: {e}")))?;
        f.sync_all()
            .map_err(|e| OptionA2Error::Io(format!("fsync MBR /dev/mmcblk0: {e}")))?;
        let mut rb = [0u8; 512];
        f.read_exact_at(&mut rb, 0)
            .map_err(|e| OptionA2Error::Io(format!("readback MBR /dev/mmcblk0: {e}")))?;
        if rb != *mbr {
            return Err(OptionA2Error::IntegrityMismatch(
                "512-byte MBR readback mismatch after PID-1 write".to_string(),
            ));
        }
        let (_p1_sec, p3_sec, p4_sec) = blkpg::sync_p1_p3_p4_from_mbr(&f, mbr)?;
        drop(f);

        if !wait_block_dev(
            Path::new("/dev/mmcblk0p1"),
            "/sys/block/mmcblk0/mmcblk0p1/dev",
            30,
            Duration::from_millis(100),
        ) {
            return Err(OptionA2Error::Io(
                "/dev/mmcblk0p1 did not reappear after BLKPG sync".to_string(),
            ));
        }
        if p3_sec > 0
            && !wait_block_dev(
                Path::new("/dev/mmcblk0p3"),
                "/sys/block/mmcblk0/mmcblk0p3/dev",
                30,
                Duration::from_millis(100),
            )
        {
            return Err(OptionA2Error::Io(
                "/dev/mmcblk0p3 did not appear after BLKPG sync".to_string(),
            ));
        }
        if p4_sec > 0
            && !wait_block_dev(
                Path::new("/dev/mmcblk0p4"),
                "/sys/block/mmcblk0/mmcblk0p4/dev",
                30,
                Duration::from_millis(100),
            )
        {
            return Err(OptionA2Error::Io(
                "/dev/mmcblk0p4 did not appear after BLKPG sync".to_string(),
            ));
        }
        Ok(())
    }

    fn p1_dir(&self) -> &Path {
        &self.p1_dir
    }

    fn p3_dir(&self) -> &Path {
        &self.p3_dir
    }

    fn format_and_mount_p1(&mut self, _new_p1_sectors: u64) -> Result<(), OptionA2Error> {
        let p1_str = self.p1_dir.to_string_lossy().to_string();
        umount_strict(&p1_str, "pid1-format-p1-umount")?;
        let mkfs_args = build_mkfs_relfs_args("/dev/mmcblk0p1")
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        {
            let tools = RoStockRootGuard::mount()?;
            tools.run_tool(&["/sbin/mkfs.relfs"], &mkfs_args, "pid1-mkfs.relfs")?;
        }
        let _ = std::fs::create_dir_all(&self.p1_dir);
        validate_relfs_mount_opts(RELFS_BULK_RESTORE_MOUNT_OPTS)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        mount_fs(
            "/dev/mmcblk0p1",
            &p1_str,
            "relfs",
            MS_NOATIME,
            RELFS_BULK_RESTORE_MOUNT_OPTS,
        )
        .map_err(OptionA2Error::Io)
    }

    fn fsck_p1(&mut self) -> Result<(), OptionA2Error> {
        // SAFETY: Flush all extracted RelFS data before unmounting for fsck.relfs.
        unsafe {
            sync();
        }
        let p1_str = self.p1_dir.to_string_lossy().to_string();
        umount_strict(&p1_str, "pid1-fsck-p1-umount")?;
        let fsck_args = build_fsck_relfs_args("/dev/mmcblk0p1", false)
            .map_err(|e| OptionA2Error::SafetyInterlock(e.to_string()))?;
        {
            let tools = RoStockRootGuard::mount()?;
            tools.run_tool(&["/sbin/fsck.relfs"], &fsck_args, "pid1-fsck.relfs")?;
        }
        mount_fs(
            "/dev/mmcblk0p1",
            &p1_str,
            "relfs",
            MS_RDONLY | MS_NOATIME,
            "",
        )
        .map_err(OptionA2Error::Io)
    }

    fn format_and_mount_p3(&mut self, _p3_sectors: u64) -> Result<(), OptionA2Error> {
        let p3_str = self.p3_dir.to_string_lossy().to_string();
        umount_strict(&p3_str, "pid1-format-p3-umount")?;
        let mkfs_args = build_mkfs_ext4_args("/dev/mmcblk0p3")?;
        {
            let tools = RoStockRootGuard::mount()?;
            tools.run_tool(MKFS_EXT4_CANDIDATES, &mkfs_args, "pid1-mkfs.ext4")?;
        }
        let _ = std::fs::create_dir_all(&self.p3_dir);
        mount_fs("/dev/mmcblk0p3", &p3_str, "ext4", MS_NOATIME, "").map_err(OptionA2Error::Io)
    }

    fn p4_dir(&self) -> Option<&Path> {
        self.p4_dir.as_deref()
    }

    fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
        let p4_dir = self.p4_dir.clone().ok_or_else(|| {
            OptionA2Error::InvalidInput("Pid1PathAOps missing p4_dir".to_string())
        })?;
        let p4_str = p4_dir.to_string_lossy().to_string();
        umount_strict(&p4_str, "pid1-format-p4-umount")?;
        let mkfs_args = build_mkfs_ext4_args("/dev/mmcblk0p4")?;
        {
            let tools = RoStockRootGuard::mount()?;
            tools.run_tool(MKFS_EXT4_CANDIDATES, &mkfs_args, "pid1-mkfs.ext4-p4")?;
        }
        let _ = std::fs::create_dir_all(&p4_dir);
        mount_fs("/dev/mmcblk0p4", &p4_str, "ext4", MS_NOATIME, "").map_err(OptionA2Error::Io)
    }

    fn mount_existing_p4_rw(&mut self) -> Result<(), OptionA2Error> {
        let Some(ref p4_dir) = self.p4_dir else {
            return Ok(());
        };
        let p4_str = p4_dir.to_string_lossy().to_string();
        if is_mountpoint_active(&p4_str) {
            return Ok(());
        }
        let _ = wait_block_dev(
            Path::new("/dev/mmcblk0p4"),
            "/sys/block/mmcblk0/mmcblk0p4/dev",
            30,
            Duration::from_millis(100),
        );
        let _ = std::fs::create_dir_all(p4_dir);
        mount_fs("/dev/mmcblk0p4", &p4_str, "ext4", MS_NOATIME, "").map_err(OptionA2Error::Io)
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
        sync_scratch_media_device(Some(&self.scratch_dev))
    }

    fn on_progress(
        &mut self,
        phase: PathAProgressPhase,
        pct: u8,
        eta: Option<&str>,
        multi_minute_p1_copy: bool,
    ) {
        let now = Instant::now();
        let done = matches!(phase, PathAProgressPhase::Done);
        let (tip_idx, tip_str) = if self.fb_kind == FbProgressKind::Installing
            && multi_minute_p1_copy
            && !done
        {
            let elapsed_s = now.saturating_duration_since(self.started_at).as_secs();
            match mzd_boot_menu::render::select_install_progress_tip(&self.install_tips, elapsed_s)
            {
                Some((idx, tip)) => (Some(idx), Some(tip)),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let tip_changed = tip_idx != self.last_tip_idx;
        let (kind, mono_pct) =
            self.progress_throttle
                .classify_monotonic(phase, pct, eta, multi_minute_p1_copy, now);
        let emit_ui = matches!(kind, ProgressEmitKind::FullUiAndSerial) || tip_changed;
        if !emit_ui && matches!(kind, ProgressEmitKind::Skip) {
            return;
        }
        mzd_boot_menu::diag_log::log_stdout(&format!(
            "GL_FLASH_HELPER_PROGRESS: phase={} pct={} eta={}",
            phase.label(),
            mono_pct,
            eta.unwrap_or("")
        ));
        if emit_ui {
            self.last_tip_idx = tip_idx;
            self.fb_prog
                .present_detailed(&crate::fb_progress::FbProgressSpec {
                    kind: self.fb_kind,
                    os_name: &self.os_name,
                    transition: None,
                    pct: mono_pct,
                    step_label: phase.label(),
                    eta_label: eta,
                    multi_minute_p1_copy,
                    done,
                    tip: tip_str,
                });
        }
    }
}
