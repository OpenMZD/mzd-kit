// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mzd-diag-log-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ring_buffer_bounds_memory_tracks_incremental_cursor_and_reports_eviction() {
    let mut ring = Stage2DiagRing::new(1024);
    ring.init_session_banner("stage2-test", Some("mzd_boot.stage1_us=725900"));
    ring.record_line("GL_FLASH_HELPER_START: pid=1");
    let snap1 = ring.snapshot_pending().expect("pending bytes after start");
    let text1 = String::from_utf8_lossy(&snap1.bytes);
    assert!(text1.contains("=== MZD-BOOT SESSION (stage2-test) ==="));
    assert!(text1.contains("STAGE2_CMDLINE: mzd_boot.stage1_us=725900"));
    assert!(text1.contains("GL_FLASH_HELPER_START: pid=1"));
    assert_eq!(snap1.dropped_reported, 0);

    ring.mark_flushed(snap1.end_offset, snap1.dropped_reported);
    assert!(!ring.has_pending());
    assert!(ring.snapshot_pending().is_none());

    // Subsequent lines flush strictly incrementally (no duplicate banner or earlier lines).
    ring.record_line("STAGE2_MENU_ACTION: restart");
    let snap2 = ring.snapshot_pending().expect("incremental pending");
    let text2 = String::from_utf8_lossy(&snap2.bytes);
    assert!(!text2.contains("GL_FLASH_HELPER_START"));
    assert!(text2.contains("STAGE2_MENU_ACTION: restart"));
    ring.mark_flushed(snap2.end_offset, snap2.dropped_reported);

    // Overflow ring well past 1024 B without flushing -> bounded size + explicit drop banner.
    for i in 0..80 {
        ring.record_line(&format!("LINE_{i:03}_PADDING_0123456789ABCDEF"));
    }
    assert!(ring.buffered_len() <= 1024);
    let snap3 = ring.snapshot_pending().expect("overflow pending");
    let text3 = String::from_utf8_lossy(&snap3.bytes);
    assert!(snap3.dropped_reported > 0);
    assert!(text3.contains("dropped"));
    assert!(text3.contains("LINE_079_PADDING"));
    ring.mark_flushed(snap3.end_offset, snap3.dropped_reported);
    assert!(!ring.has_pending());
}

#[test]
fn unarmed_usb_root_performs_zero_writes() {
    let tmp = TempDir::new("unarmed");
    let res = flush_bytes_to_armed_mount_root(tmp.path(), b"[  0.100s] test\n").unwrap();
    assert_eq!(res, FlushOutcome::NotArmed);
    assert!(
        !tmp.path().join(DIAG_LOGS_DIR_NAME).exists(),
        "unarmed USB root must never create mzd-drive-logs/"
    );

    // Symlink MZD_DRIVE_DIAG must ALSO be rejected with zero writes!
    let target = tmp.path().join("decoy");
    fs::write(&target, b"1").unwrap();
    symlink(&target, tmp.path().join(DIAG_MARKER_NAME)).unwrap();
    let res_sym = flush_bytes_to_armed_mount_root(tmp.path(), b"[  0.200s] test\n").unwrap();
    assert_eq!(res_sym, FlushOutcome::NotArmed);
    assert!(!tmp.path().join(DIAG_LOGS_DIR_NAME).exists());

    // Directory MZD_DRIVE_DIAG must ALSO be rejected with zero writes!
    fs::remove_file(tmp.path().join(DIAG_MARKER_NAME)).unwrap();
    fs::create_dir(tmp.path().join(DIAG_MARKER_NAME)).unwrap();
    let res_dir = flush_bytes_to_armed_mount_root(tmp.path(), b"[  0.300s] test\n").unwrap();
    assert_eq!(res_dir, FlushOutcome::NotArmed);
    assert!(!tmp.path().join(DIAG_LOGS_DIR_NAME).exists());
}

#[test]
fn armed_usb_root_appends_rotates_at_4mib_and_refuses_symlinks() {
    let tmp = TempDir::new("armed");
    fs::write(tmp.path().join(DIAG_MARKER_NAME), b"").unwrap();

    let r1 =
        flush_bytes_to_armed_mount_root(tmp.path(), b"=== MZD-BOOT SESSION ===\nline1\n").unwrap();
    assert_eq!(
        r1,
        FlushOutcome::Written {
            bytes: 31,
            rotated: false
        }
    );
    let r2 = flush_bytes_to_armed_mount_root(tmp.path(), b"line2\n").unwrap();
    assert_eq!(
        r2,
        FlushOutcome::Written {
            bytes: 6,
            rotated: false
        }
    );

    let log_path = tmp.path().join(DIAG_LOGS_DIR_NAME).join(DIAG_LOG_FILE_NAME);
    let rot_path = tmp
        .path()
        .join(DIAG_LOGS_DIR_NAME)
        .join(DIAG_LOG_ROTATED_NAME);
    assert_eq!(
        rot_path.file_name().and_then(|n| n.to_str()),
        Some("mzd-boot.log.prev")
    );
    assert_eq!(
        fs::read_to_string(&log_path).unwrap(),
        "=== MZD-BOOT SESSION ===\nline1\nline2\n"
    );
    assert!(!rot_path.exists());

    // Exceed 4 MiB ceiling -> rotates current log to mzd-boot.log.prev cleanly!
    let big = vec![b'A'; (USB_LOG_MAX_BYTES as usize) - 10];
    let r3 = flush_bytes_to_armed_mount_root(tmp.path(), &big).unwrap();
    assert_eq!(
        r3,
        FlushOutcome::Written {
            bytes: big.len(),
            rotated: true
        }
    );
    assert_eq!(
        fs::read_to_string(&rot_path).unwrap(),
        "=== MZD-BOOT SESSION ===\nline1\nline2\n"
    );
    assert_eq!(fs::metadata(&log_path).unwrap().len(), big.len() as u64);

    // Symlinked mzd-boot.log MUST be refused fail-closed!
    let outside = tmp.path().join("outside.txt");
    fs::write(&outside, b"untouched").unwrap();
    fs::remove_file(&log_path).unwrap();
    symlink(&outside, &log_path).unwrap();
    assert!(flush_bytes_to_armed_mount_root(tmp.path(), b"evil\n").is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");

    // Symlinked mzd-boot.log.prev during rotation MUST be refused fail-closed!
    fs::remove_file(&log_path).unwrap();
    fs::write(&log_path, vec![b'B'; USB_LOG_MAX_BYTES as usize]).unwrap();
    fs::remove_file(&rot_path).unwrap();
    symlink(&outside, &rot_path).unwrap();
    assert!(flush_bytes_to_armed_mount_root(tmp.path(), b"trigger-rotate\n").is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");

    // Symlinked mzd-drive-logs directory MUST be refused fail-closed!
    let tmp_symdir = TempDir::new("symdir");
    fs::write(tmp_symdir.path().join(DIAG_MARKER_NAME), b"").unwrap();
    let real_dir = tmp_symdir.path().join("real-target");
    fs::create_dir(&real_dir).unwrap();
    symlink(&real_dir, tmp_symdir.path().join(DIAG_LOGS_DIR_NAME)).unwrap();
    assert!(flush_bytes_to_armed_mount_root(tmp_symdir.path(), b"x\n").is_err());
    assert!(!real_dir.join(DIAG_LOG_FILE_NAME).exists());
}

#[test]
fn proc_mounts_and_removable_dev_helpers_reject_emmc_and_nand() {
    let sample = "\
/dev/mmcblk0p4 /tmp/mzd-data ext4 rw,noatime 0 0\n\
/dev/sdb1 /tmp/mzd-boot-usb vfat ro,nosuid,nodev,noexec 0 0\n\
/dev/sdc1 /mnt/my\\040usb vfat rw 0 0\n";
    assert_eq!(
        parse_proc_mounts_for_target(sample, Path::new("/tmp/mzd-boot-usb")),
        Some(("/dev/sdb1".to_string(), "vfat".to_string()))
    );
    assert_eq!(
        parse_proc_mounts_for_target(sample, Path::new("/mnt/my usb")),
        Some(("/dev/sdc1".to_string(), "vfat".to_string()))
    );
    assert_eq!(
        parse_proc_mounts_for_target(sample, Path::new("/tmp/absent")),
        None
    );

    let devs = mounted_devices_from_proc_mounts(sample);
    assert!(devs.contains(&"/dev/sdb1".to_string()));
    assert!(devs.contains(&"/dev/mmcblk0p4".to_string()));

    assert!(is_removable_sd_dev_path("/dev/sda"));
    assert!(is_removable_sd_dev_path("/dev/sdb1"));
    assert!(is_removable_sd_dev_path("/dev/sdab1"));
    assert!(!is_removable_sd_dev_path("/dev/mmcblk0p4"));
    assert!(!is_removable_sd_dev_path("/dev/mmcblk0boot1"));
    assert!(!is_removable_sd_dev_path("/dev/ffx00"));
    assert!(!is_removable_sd_dev_path("/dev/sd"));
}
