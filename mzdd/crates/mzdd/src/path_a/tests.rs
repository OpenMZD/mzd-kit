// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for Two-Stage Path A lifecycle handoff, persistence mounts, and diag signaling.

use super::*;
use std::time::{Duration, Instant};

#[test]
fn spawn_and_wait_logged_reports_success_missing_and_stderr_failure() {
    // 1. Missing binary fails loudly (never silent Ok).
    let missing = spawn_and_wait_logged("/nonexistent/mzd-helper-missing", &[]);
    assert!(missing.is_err());
    assert!(missing.unwrap_err().contains("not found"));

    // 2. Zero-exit binary succeeds cleanly.
    let ok = spawn_and_wait_logged("/bin/sh", &["-c".to_owned(), "exit 0".to_owned()]);
    assert!(ok.is_ok(), "expected /bin/sh exit 0 Ok, got {ok:?}");

    // 3. Non-zero exit captures stderr + exit status loudly.
    let err = spawn_and_wait_logged(
        "/bin/sh",
        &[
            "-c".to_owned(),
            "echo 'mzd-helper boom detail' >&2; exit 7".to_owned(),
        ],
    )
    .expect_err("non-zero exit must return Err");
    assert!(err.contains("mzd-helper boom detail"), "err={err}");
    assert!(err.contains('7'), "err={err}");

    // 4. Oversized stderr (> 4 KiB) drains cleanly without pipe deadlock and marks truncation.
    let trunc = spawn_and_wait_logged(
        "/bin/sh",
        &[
            "-c".to_owned(),
            "i=0; while [ $i -lt 200 ]; do echo '0123456789abcdef0123456789abcdef' >&2; i=$((i+1)); done; exit 3".to_owned(),
        ],
    )
    .expect_err("oversized stderr non-zero exit must return Err");
    assert!(trunc.contains("[truncated]"), "trunc={trunc}");
}

#[test]
fn lifecycle_cli_builders_match_frozen_mzd_boot_and_carrier_contract() {
    let backup = Path::new("/lib/stock/ffx00-stock.bin");
    assert!(cmdline_requests_skip_menu(
        "console=ttymxc0,115200 mzd_boot.skip_menu=1 quiet"
    ));
    assert!(!cmdline_requests_skip_menu(
        "console=ttymxc0,115200 mzd_boot.skip_menu=0"
    ));
    assert_eq!(
        build_usb_try_args("/run/mzd/usb-bundle/sda1/greenlight.mzd", Some(backup)),
        vec![
            "live-usb-boot",
            "--bundle",
            "/run/mzd/usb-bundle/sda1/greenlight.mzd",
            "--stock-toob",
            "/lib/stock/ffx00-stock.bin",
            "--cmdline-file",
            "/dev/null",
            "--no-evdev",
        ]
    );
    assert_eq!(
        build_usb_try_args("/run/mzd/usb-bundle/sda1/greenlight.mzd", None),
        vec![
            "live-usb-boot",
            "--bundle",
            "/run/mzd/usb-bundle/sda1/greenlight.mzd",
            "--cmdline-file",
            "/dev/null",
            "--no-evdev",
        ]
    );
}

#[test]
fn path_a_next_action_validation_and_atomic_write_guards() {
    assert_eq!(validate_path_a_next_action("menu").unwrap(), "menu");
    assert_eq!(
        validate_path_a_next_action("confirm-install").unwrap(),
        "confirm-install"
    );
    assert_eq!(
        validate_path_a_next_action("confirm-restore").unwrap(),
        "confirm-restore"
    );
    assert_eq!(
        validate_path_a_next_action("apply-staged-update").unwrap(),
        "apply-staged-update"
    );
    assert_eq!(
        validate_path_a_next_action("boot-stock").unwrap(),
        "boot-stock"
    );
    assert!(validate_path_a_next_action("").is_err());
    assert!(validate_path_a_next_action("reboot").is_err());
    assert!(validate_path_a_next_action("confirm-install\n").is_err());
    assert!(validate_path_a_next_action("../menu").is_err());

    let base = std::env::temp_dir().join(format!(
        "mzdd-next-action-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();

    // Missing `mzd-boot/` dir fails closed (never creates directories on an uninitialized mount)
    assert!(write_path_a_next_action_atomic(&base, "confirm-install").is_err());

    // Valid write creates exact `"confirm-install\n"` atomically with zero leftover temp files
    let mb_dir = base.join("mzd-boot");
    std::fs::create_dir_all(&mb_dir).unwrap();
    let dst = write_path_a_next_action_atomic(&base, "confirm-install").unwrap();
    assert_eq!(dst, mb_dir.join("next-action"));
    assert_eq!(std::fs::read_to_string(&dst).unwrap(), "confirm-install\n");
    let entries: Vec<_> = std::fs::read_dir(&mb_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["next-action"]);

    // Overwrite with `"confirm-restore"` and `"boot-stock"` replaces cleanly
    let dst2 = write_path_a_next_action_atomic(&base, "confirm-restore").unwrap();
    assert_eq!(std::fs::read_to_string(&dst2).unwrap(), "confirm-restore\n");
    let dst3 = write_path_a_next_action_atomic(&base, "boot-stock").unwrap();
    assert_eq!(std::fs::read_to_string(&dst3).unwrap(), "boot-stock\n");

    // Symlinked target file fails closed
    #[cfg(unix)]
    {
        let outside = base.join("outside.txt");
        std::fs::write(&outside, b"untouched").unwrap();
        std::fs::remove_file(&dst).unwrap();
        std::os::unix::fs::symlink(&outside, &dst).unwrap();
        assert!(write_path_a_next_action_atomic(&base, "menu").is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn cmdline_live_usb_and_reboot_stock_plan_cover_all_boot_modes() {
    assert!(cmdline_has_live_usb(
        "console=ttymxc1,115200 mzd_boot.live_usb=1 direct_ibc=1"
    ));
    assert!(cmdline_has_live_usb("mzd_boot.live_usb=1"));
    assert!(!cmdline_has_live_usb("mzd_boot.live_usb=0"));
    assert!(!cmdline_has_live_usb("mzd_boot.live_usb=10"));
    assert!(!cmdline_has_live_usb("xmzd_boot.live_usb=1"));
    assert!(!cmdline_has_live_usb(""));

    // Two-Stage p4 takes priority even while running Live-USB Try on an installed car.
    assert_eq!(
        choose_reboot_stock_plan(true, true),
        RebootStockPlan::PathANextAction
    );
    assert_eq!(
        choose_reboot_stock_plan(true, false),
        RebootStockPlan::PathANextAction
    );
    // Bone-Stock car running Live-USB Try (no p4): clean hardware restart.
    assert_eq!(
        choose_reboot_stock_plan(false, true),
        RebootStockPlan::LiveUsbHardwareRestart
    );
    // Neither installed p4 nor Live-USB Try: explicit Unavailable (legacy Split-TOOB retired!).
    assert_eq!(
        choose_reboot_stock_plan(false, false),
        RebootStockPlan::Unavailable
    );
    assert_eq!(
        choose_boot_menu_plan(true, true),
        BootMenuPlan::PathANextAction
    );
    assert_eq!(
        choose_boot_menu_plan(true, false),
        BootMenuPlan::PathANextAction
    );
    assert_eq!(
        choose_boot_menu_plan(false, true),
        BootMenuPlan::LiveUsbHardwareRestart
    );
    assert_eq!(
        choose_boot_menu_plan(false, false),
        BootMenuPlan::Unavailable
    );

    // `path_a_p4_root_has_os_meta` returns true ONLY for regular non-symlink
    // `mzd-boot/os/meta.toml` (empty/partial p4 partition or symlinked os/ fails closed).
    let base = std::env::temp_dir().join(format!(
        "mzdd-p4-probe-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    assert!(!path_a_p4_root_has_os_meta(&base));
    let mb = base.join("mzd-boot");
    std::fs::create_dir_all(&mb).unwrap();
    assert!(!path_a_p4_root_has_os_meta(&base));
    // Legacy `boot-state.toml` alone MUST NOT pass!
    std::fs::write(mb.join("boot-state.toml"), b"schema = 1\n").unwrap();
    assert!(!path_a_p4_root_has_os_meta(&base));
    let os_dir = mb.join("os");
    #[cfg(unix)]
    {
        let outside_dir = base.join("outside-os");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("meta.toml"), b"schema = 1\n").unwrap();
        std::os::unix::fs::symlink(&outside_dir, &os_dir).unwrap();
        assert!(!path_a_p4_root_has_os_meta(&base));
        std::fs::remove_file(&os_dir).unwrap();
    }
    std::fs::create_dir_all(&os_dir).unwrap();
    assert!(!path_a_p4_root_has_os_meta(&base));
    #[cfg(unix)]
    {
        let target = base.join("outside.toml");
        std::fs::write(&target, b"schema = 1\n").unwrap();
        std::os::unix::fs::symlink(&target, os_dir.join("meta.toml")).unwrap();
        assert!(!path_a_p4_root_has_os_meta(&base));
        std::fs::remove_file(os_dir.join("meta.toml")).unwrap();
    }
    std::fs::write(
        os_dir.join("meta.toml"),
        b"schema = 1\nname = \"Greenlight\"\n",
    )
    .unwrap();
    assert!(path_a_p4_root_has_os_meta(&base));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn proc_mounts_has_ext4_rw_and_syncfs_dir_enforce_strict_guards() {
    let sample = "\
/dev/mmcblk0p3 / ext4 ro,noatime,nodiratime 0 0
tmpfs /var tmpfs rw,relatime,size=65536k 0 0
/dev/mmcblk0p3 /mnt/p3-persist ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/sda1 /mnt/p3-wrong-dev ext4 rw,nosuid,nodev,noexec,noatime 0 0
/dev/mmcblk0p3 /mnt/p3-ro ext4 ro,nosuid,nodev,noexec,noatime 0 0
/dev/sda1 /mnt/p3-vfat vfat rw,noatime 0 0
";
    // `proc_mounts_has_ext4` matches BOTH RO (early async boot promotion) and RW ext4 mounts
    // while still strictly enforcing exact backing block device + fstype!
    assert!(proc_mounts_has_ext4(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-persist"
    ));
    assert!(proc_mounts_has_ext4(sample, "/dev/mmcblk0p3", "/mnt/p3-ro"));
    assert!(proc_mounts_has_ext4(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-ro/"
    ));
    assert!(!proc_mounts_has_ext4(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-wrong-dev"
    ));
    assert!(!proc_mounts_has_ext4(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-vfat"
    ));
    assert!(!proc_mounts_has_ext4(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/missing"
    ));

    assert!(proc_mounts_has_ext4_rw(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-persist"
    ));
    assert!(proc_mounts_has_ext4_rw(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-persist/"
    ));
    // Wrong backing block device MUST be rejected fail-closed!
    assert!(!proc_mounts_has_ext4_rw(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-wrong-dev"
    ));
    assert!(!proc_mounts_has_ext4_rw(sample, "/dev/mmcblk0p3", "/"));
    assert!(!proc_mounts_has_ext4_rw(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-ro"
    ));
    assert!(!proc_mounts_has_ext4_rw(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/p3-vfat"
    ));
    assert!(!proc_mounts_has_ext4_rw(sample, "/dev/mmcblk0p3", "/var"));
    assert!(!proc_mounts_has_ext4_rw(
        sample,
        "/dev/mmcblk0p3",
        "/mnt/missing"
    ));
    assert!(!proc_mounts_has_ext4_rw(
        "",
        "/dev/mmcblk0p3",
        "/mnt/p3-persist"
    ));
    // Substring option like `erw` or `norw` must NOT falsely match `rw`!
    assert!(!proc_mounts_has_ext4_rw(
        "/dev/mmcblk0p3 /mnt/p3-persist ext4 ro,norw,errors=remount-ro 0 0\n",
        "/dev/mmcblk0p3",
        "/mnt/p3-persist"
    ));

    let base = std::env::temp_dir().join(format!(
        "mzdd-syncfs-dir-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let real = base.join("real");
    std::fs::create_dir_all(&real).unwrap();
    syncfs_dir(&real).expect("syncfs_dir on regular directory");

    let file_p = base.join("not-a-dir");
    std::fs::write(&file_p, b"x").unwrap();
    assert!(syncfs_dir(&file_p).is_err());

    #[cfg(unix)]
    {
        let link_p = base.join("sym-dir");
        std::os::unix::fs::symlink(&real, &link_p).unwrap();
        assert!(syncfs_dir(&link_p).is_err());
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn two_stage_p4_device_selection_and_mzb1_handoff_plan_are_exact() {
    assert_eq!(select_path_a_data_dev(true), Some("/dev/mmcblk0p4"));
    assert_eq!(select_path_a_data_dev(false), None);

    assert_eq!(
        plan_mzb1_next_action("menu").unwrap(),
        Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: None,
        }
    );
    assert_eq!(
        plan_mzb1_next_action("boot-stock").unwrap(),
        Mzb1HandoffPlan {
            mzb1_action: "boot-stock",
            write_data_file_action: None,
        }
    );
    assert_eq!(
        plan_mzb1_next_action("confirm-install").unwrap(),
        Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("confirm-install"),
        }
    );
    assert_eq!(
        plan_mzb1_next_action("confirm-restore").unwrap(),
        Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("confirm-restore"),
        }
    );
    assert_eq!(
        plan_mzb1_next_action("apply-staged-update").unwrap(),
        Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("apply-staged-update"),
        }
    );
    assert!(plan_mzb1_next_action("bogus").is_err());
    assert!(proc_mounts_has_ext4_rw(
        "/dev/mmcblk0p4 /mnt/p3-persist ext4 rw,nosuid,nodev,noexec,noatime,commit=1 0 0\n",
        "/dev/mmcblk0p4",
        "/mnt/p3-persist"
    ));

    // Pre-reboot LVDS sleep hook must NEVER run when next-action validation fails or
    // Two-Stage p4/MZB1 handoff is unavailable (screen stays alive on rejected handoff).
    let mut hook_calls = 0usize;
    let mut flight = mzdd_core::flight::FlightRecorder::default();
    assert!(
        request_path_a_next_action("invalid-action", &mut flight, 500, || hook_calls += 1).is_err()
    );
    assert_eq!(hook_calls, 0);
    invoke_reboot_stock(false, &mut flight, 1_000, || hook_calls += 1);
    assert_eq!(hook_calls, 0);
    invoke_boot_menu(false, &mut flight, 1_500, || hook_calls += 1);
    assert_eq!(hook_calls, 0);
}

#[test]
fn pid_file_usb_mount_parser_flight_dump_and_diag_flush_wait() {
    let base = std::env::temp_dir().join(format!(
        "mzdd-diag-flush-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();

    // 1. Symlink-safe PID reader rejects missing, symlink, <= 1, own PID, and garbage.
    assert_eq!(read_pid_file_safe(&base.join("missing.pid")), None);
    let pid_valid = base.join("valid.pid");
    std::fs::write(&pid_valid, b"999999\n").unwrap();
    assert_eq!(read_pid_file_safe(&pid_valid), Some(999_999));

    let pid_one = base.join("one.pid");
    std::fs::write(&pid_one, b"1\n").unwrap();
    assert_eq!(read_pid_file_safe(&pid_one), None);

    let pid_self = base.join("self.pid");
    std::fs::write(&pid_self, format!("{}\n", std::process::id())).unwrap();
    assert_eq!(read_pid_file_safe(&pid_self), None);

    let pid_sym = base.join("sym.pid");
    std::os::unix::fs::symlink(&pid_valid, &pid_sym).unwrap();
    assert_eq!(read_pid_file_safe(&pid_sym), None);

    // 2. `/proc/mounts` USB bundle mountpoint parser filters strictly `/run/mzd/usb-bundle*`,
    //    unescapes `\040`, and sorts deepest-first.
    let sample_mounts = "\
/dev/mmcblk0p4 /mnt/p3-persist ext4 rw,noatime 0 0\n\
/dev/sda1 /run/mzd/usb-bundle/sda1 vfat ro,noatime 0 0\n\
/dev/sdb1 /run/mzd/usb-bundle/sdb1/sub\\040dir vfat ro 0 0\n\
/dev/sdc1 /run/mzd/usb-bundle-other vfat ro 0 0\n\
/dev/sdd1 /run/mzd/usb-bundle vfat ro 0 0\n";
    assert_eq!(
        parse_usb_bundle_mountpoints(sample_mounts),
        vec![
            "/run/mzd/usb-bundle/sdb1/sub dir".to_owned(),
            "/run/mzd/usb-bundle/sda1".to_owned(),
            "/run/mzd/usb-bundle".to_owned(),
        ]
    );

    // 3. Atomic flight-recorder tmpfs dump writes regular file & rejects symlinks.
    let mut flight = mzdd_core::flight::FlightRecorder::default();
    flight.record(1_234, "lifecycle", "reboot_handoff begin reason=menu");
    let fr_path = base.join("mzdd-flight-recorder.txt");
    assert!(dump_flight_recorder_to_tmp(&flight, &fr_path));
    let fr_txt = std::fs::read_to_string(&fr_path).unwrap();
    assert!(
        fr_txt.contains("reboot_handoff begin reason=menu"),
        "{fr_txt}"
    );
    let fr_sym = base.join("fr-sym.txt");
    std::os::unix::fs::symlink(base.join("fr-target.txt"), &fr_sym).unwrap();
    assert!(!dump_flight_recorder_to_tmp(&flight, &fr_sym));
    assert!(!base.join("fr-target.txt").exists());

    // 4. `signal_drive_diag_for_quiesce` (SIGUSR1) clears stale marker, flushes, & keeps
    //    child ALIVE for road-trip continuity; `signal_drive_diag_for_shutdown` (SIGTERM)
    //    clears stale marker, flushes, & exits cleanly well inside 800 ms!
    let flushed = base.join("drive-diag-flushed");
    assert!(wait_drive_diag_flushed(None, &flushed, 800));
    std::fs::write(&flushed, b"stale\n").unwrap();

    let ready = base.join("child.ready");
    let mut child = Command::new("/bin/sh")
        .args([
            "-c",
            "stop=0; fl=0; sp=''; \
             trap 'fl=1; [ -n \"$sp\" ] && kill $sp 2>/dev/null' USR1; \
             trap 'stop=1; [ -n \"$sp\" ] && kill $sp 2>/dev/null' TERM; \
             : > \"$2\"; \
             while [ \"$stop\" -eq 0 ]; do \
               if [ \"$fl\" -eq 0 ]; then sleep 0.1 & sp=$!; wait $sp 2>/dev/null || true; sp=''; fi; \
               if [ \"$fl\" -eq 1 ] && [ \"$stop\" -eq 0 ]; then \
                 fl=0; printf usr1 > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; \
               fi; \
             done; \
             printf term > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; exit 0",
            "sh",
            flushed.to_str().unwrap(),
            ready.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mock diag child");
    let cpid = child.id() as libc::pid_t;
    let child_pid_file = base.join("child.pid");
    std::fs::write(&child_pid_file, format!("{cpid}\n")).unwrap();
    let ready_deadline = Instant::now() + Duration::from_secs(2);
    while !ready.is_file() && Instant::now() < ready_deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ready.is_file(), "mock diag child did not install traps");

    let usr1_pid = signal_drive_diag_for_quiesce(&child_pid_file, &flushed);
    assert_eq!(usr1_pid, Some(cpid));
    let t0 = Instant::now();
    let ok_usr1 = wait_drive_diag_flushed(usr1_pid, &flushed, 800);
    assert!(ok_usr1, "SIGUSR1 quiesce flush must stamp fresh marker");
    assert!(
        t0.elapsed() < Duration::from_millis(700),
        "SIGUSR1 flush wait took {:?}",
        t0.elapsed()
    );
    assert_eq!(std::fs::read_to_string(&flushed).unwrap(), "usr1");
    assert!(
        !is_pid_gone_or_zombie(cpid),
        "drive-diag child must STAY ALIVE across SIGUSR1 cancelled ACC-OFF!"
    );

    let term_pid = signal_drive_diag_for_shutdown(&child_pid_file, &flushed);
    assert_eq!(term_pid, Some(cpid));
    let t1 = Instant::now();
    let ok_term = wait_drive_diag_flushed(term_pid, &flushed, 800);
    let _ = child.wait();
    assert!(ok_term, "SIGTERM shutdown flush must observe exit/marker");
    assert!(
        t1.elapsed() < Duration::from_millis(700),
        "SIGTERM flush wait took {:?}",
        t1.elapsed()
    );
    assert_eq!(std::fs::read_to_string(&flushed).unwrap(), "term");

    let _ = std::fs::remove_dir_all(&base);
}
