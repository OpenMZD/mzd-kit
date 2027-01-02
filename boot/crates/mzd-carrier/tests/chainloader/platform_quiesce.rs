// SPDX-License-Identifier: GPL-3.0-or-later
//! Platform GPIO polarity, `/proc/mounts` quiesce planning, CPU offline, PU discovery, and WDOG1 tests.

use crate::common::{Fixture, TempDir};
use mzd_carrier::manifest::SafetyPolicy;
use mzd_carrier::platform::{
    CarrierPlatform, IMX6Q_WDOG1_MAP_BYTES, IMX6Q_WDOG1_PHYS_BASE, IMX6Q_WDOG1_WCR_WARM_RESET,
    MountState, PlatformConfig, PlatformError, ReversePolarity, SecondaryCpuOfflineGuard,
    discover_pu_client_pids, discover_secondary_cpu_online_paths, find_containing_mount,
    is_pid_fully_stopped_or_gone, is_pu_device_path, parse_gpio_value, parse_proc_mounts_state,
    parse_proc_stat_state, parse_secondary_cpu_id, plan_quiesce_targets, resolve_gpio_active_low,
    trigger_imx6q_wdog1_warm_reset,
};
use mzd_carrier::verify::verify_mzd_streaming;
use std::fs;
use std::process::Command;

#[test]
fn gpio_polarity_and_proc_mounts_parsers() {
    assert_eq!(parse_gpio_value("1\n", true), Ok(false));
    assert_eq!(parse_gpio_value("0\n", true), Ok(true));
    assert_eq!(parse_gpio_value("1\n", false), Ok(true));
    assert_eq!(parse_gpio_value("0\n", false), Ok(false));
    assert!(parse_gpio_value("2\n", true).is_err());

    let mounts = "\
rootfs / rootfs rw 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 rw,relatime,data=ordered 0 0
/dev/sda1 /mnt/my\\040sd\\011card vfat ro,noatime 0 0
";
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/data_persist/"),
        MountState::MountedReadWrite
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/missing"),
        MountState::NotMounted
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/mnt/my sd\tcard/"),
        MountState::MountedReadOnly
    );
    let mounts_ro = format!("{mounts}/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0\n");
    assert_eq!(
        parse_proc_mounts_state(&mounts_ro, "/tmp/mnt/data_persist"),
        MountState::MountedReadOnly
    );
}

#[test]
fn gpio43_reverse_polarity_handles_both_stock_inverted_and_raw_active_high() {
    let dir = TempDir::new("gpio43-polarity");
    let stock_rev = dir.path().join("Reverse");
    let raw_gpio43 = dir.path().join("gpio43");
    let raw_gpio43_no_al = dir.path().join("no-al").join("gpio43");
    let corrupt_dir = dir.path().join("corrupt-rev");
    for d in [&stock_rev, &raw_gpio43, &raw_gpio43_no_al, &corrupt_dir] {
        fs::create_dir_all(d).unwrap();
    }

    fs::write(stock_rev.join("active_low"), "1\n").unwrap();
    fs::write(stock_rev.join("value"), "1\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&stock_rev.join("value"), true, None),
        Ok(true)
    );
    let mut p_stock = CarrierPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![stock_rev.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert_eq!(p_stock.is_reverse_engaged(), Ok(false));
    fs::write(stock_rev.join("value"), "0\n").unwrap();
    assert_eq!(p_stock.is_reverse_engaged(), Ok(true));

    fs::write(raw_gpio43.join("active_low"), "0\n").unwrap();
    fs::write(raw_gpio43.join("value"), "0\n").unwrap();
    let mut p_raw = CarrierPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert_eq!(p_raw.is_reverse_engaged(), Ok(false));
    fs::write(raw_gpio43.join("value"), "1\n").unwrap();
    assert_eq!(p_raw.is_reverse_engaged(), Ok(true));

    // Pre-existing raw gpio43/value without sibling active_low defaults to active-HIGH.
    fs::write(raw_gpio43_no_al.join("value"), "0\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&raw_gpio43_no_al.join("value"), true, None),
        Ok(false)
    );

    // Explicit override wins unconditionally.
    let mut p_explicit = CarrierPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43.join("value")],
        reverse_gpio_export_num: None,
        reverse_polarity: ReversePolarity::ActiveLow,
        ..PlatformConfig::default()
    });
    assert_eq!(p_explicit.is_reverse_engaged(), Ok(false));

    // Corrupt sibling active_low fails closed.
    fs::write(corrupt_dir.join("active_low"), "2\n").unwrap();
    fs::write(corrupt_dir.join("value"), "1\n").unwrap();
    let mut p_corrupt = CarrierPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![corrupt_dir.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert!(matches!(
        p_corrupt.is_reverse_engaged(),
        Err(PlatformError::ReverseProbe(_))
    ));
}

#[test]
fn storage_quiesce_target_planner_orders_dedups_and_skips_root() {
    let proc_mounts = "\
rootfs / rootfs rw 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist relfs rw,noatime 0 0
/dev/sda1 /tmp/mnt/cmuboot vfat rw,sync,noatime 0 0
";
    assert_eq!(
        find_containing_mount(proc_mounts, "/tmp/mnt/cmuboot/boot"),
        Some(("/tmp/mnt/cmuboot".to_string(), MountState::MountedReadWrite))
    );
    assert_eq!(
        find_containing_mount(proc_mounts, "/tmp/unrelated"),
        Some(("/".to_string(), MountState::MountedReadWrite))
    );

    let targets = plan_quiesce_targets(
        Some(proc_mounts),
        Some("/tmp/mnt/cmuboot"),
        "/tmp/mnt/data_persist",
        true,
    );
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].mount_point, "/tmp/mnt/cmuboot");
    assert!(!targets[0].allow_ebusy);
    assert_eq!(targets[1].mount_point, "/tmp/mnt/data_persist");
    assert!(targets[1].allow_ebusy);

    // Explicit `--quiesce-mount "$BOOT_DIR"` deduplicates into a single strict entry.
    let dedup = plan_quiesce_targets(
        Some(proc_mounts),
        Some("/tmp/mnt/cmuboot"),
        "/tmp/mnt/cmuboot",
        true,
    );
    assert_eq!(dedup.len(), 1);
    assert!(!dedup[0].allow_ebusy);

    // Rootfs `/` is never queued.
    let root_only = plan_quiesce_targets(
        Some("rootfs / rootfs rw 0 0\n"),
        Some("/tmp/non-mount-boot-dir"),
        "/tmp/mnt/data_persist",
        true,
    );
    assert!(root_only.is_empty());
}

#[test]
fn secondary_cpu_offline_guard_offlines_and_rolls_back_cleanly() {
    assert_eq!(parse_secondary_cpu_id("cpu0"), None);
    assert_eq!(parse_secondary_cpu_id("cpufreq"), None);
    assert_eq!(parse_secondary_cpu_id("cpu1"), Some(1));
    assert_eq!(parse_secondary_cpu_id("cpu10"), Some(10));

    let sysfs = TempDir::new("cpu-sysfs-multi");
    for (dir, val) in [
        ("cpu0", Some("1\n")),
        ("cpu1", Some("1\n")),
        ("cpu2", Some("0\n")),
        ("cpu3", Some("1\n")),
        ("cpufreq", None),
    ] {
        let d = sysfs.path().join(dir);
        fs::create_dir_all(&d).unwrap();
        if let Some(v) = val {
            fs::write(d.join("online"), v).unwrap();
        }
    }
    assert_eq!(
        discover_secondary_cpu_online_paths(sysfs.path())
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    {
        let guard = SecondaryCpuOfflineGuard::offline_all(sysfs.path()).unwrap();
        assert_eq!(guard.offlined_paths().len(), 2);
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu0/online")).unwrap(),
            "1\n"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
            "0\n"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu3/online")).unwrap(),
            "0\n"
        );
    }
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu2/online")).unwrap(),
        "0\n"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu3/online")).unwrap(),
        "1\n"
    );
}

#[cfg(unix)]
#[test]
fn secondary_cpu_offline_guard_fails_closed_on_symlink_and_rolls_back() {
    use std::os::unix::fs::symlink;

    let sysfs = TempDir::new("cpu-sysfs-symlink");
    let outside = TempDir::new("cpu-sysfs-outside");
    let secret = outside.path().join("secret");
    fs::write(&secret, "1\n").unwrap();

    fs::create_dir_all(sysfs.path().join("cpu1")).unwrap();
    fs::create_dir_all(sysfs.path().join("cpu2")).unwrap();
    fs::write(sysfs.path().join("cpu1/online"), "1\n").unwrap();
    symlink(&secret, sysfs.path().join("cpu2/online")).unwrap();

    assert!(matches!(
        SecondaryCpuOfflineGuard::offline_all(sysfs.path()),
        Err(PlatformError::KexecFailed(_))
    ));
    assert_eq!(fs::read_to_string(&secret).unwrap(), "1\n");
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );
}

#[cfg(unix)]
#[test]
fn pu_client_discovery_and_stat_parsers() {
    use std::os::unix::fs::symlink;

    assert!(is_pu_device_path("/dev/galcore"));
    assert!(is_pu_device_path("/dev/galcore0"));
    assert!(is_pu_device_path("/dev/graphics/galcore"));
    assert!(is_pu_device_path("/dev/mxc_vpu (deleted)"));
    assert!(!is_pu_device_path("/dev/fb0"));
    assert!(!is_pu_device_path("/dev/spidev0.0"));

    assert_eq!(
        parse_proc_stat_state("713 (opera (render) proc) R 1 713 713"),
        Some('R')
    );

    let proc = TempDir::new("proc-pu-discovery");
    let make_proc =
        |pid: u32, name: &str, state: char, fd_target: Option<&str>, maps: Option<&str>| {
            let pdir = proc.path().join(pid.to_string());
            fs::create_dir_all(pdir.join("fd")).unwrap();
            fs::create_dir_all(pdir.join("task").join(pid.to_string())).unwrap();
            let stat_line = format!("{pid} ({name}) {state} 1 {pid} {pid} 0 -1\n");
            fs::write(pdir.join("stat"), &stat_line).unwrap();
            fs::write(
                pdir.join("task").join(pid.to_string()).join("stat"),
                &stat_line,
            )
            .unwrap();
            if let Some(target) = fd_target {
                symlink(target, pdir.join("fd/3")).unwrap();
            }
            if let Some(m) = maps {
                fs::write(pdir.join("maps"), m).unwrap();
            }
        };

    make_proc(1, "init_cmu", 'S', Some("/dev/galcore"), None);
    make_proc(50, "mzd-carrier", 'R', Some("/dev/galcore"), None);
    make_proc(114, "vim_app", 'S', Some("/dev/spidev0.0"), None);
    make_proc(304, "jciNativegui", 'R', Some("/dev/galcore"), None);
    make_proc(410, "paused_ui", 'T', Some("/dev/galcore"), None);
    make_proc(
        520,
        "vpu_dec",
        'S',
        Some("/dev/null"),
        Some("70000000-70010000 rw-s 00000000 00:05 42                  /dev/mxc_vpu (deleted)\n"),
    );

    assert_eq!(discover_pu_client_pids(proc.path(), &[50]), vec![304, 520]);
    assert!(!is_pid_fully_stopped_or_gone(proc.path(), 304));
    assert!(is_pid_fully_stopped_or_gone(proc.path(), 410));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_kexec_load_module_refuses_incompatible_kallsyms_and_rolls_back_cpu_on_error() {
    use mzd_carrier::KexecRequest;

    let sysfs = TempDir::new("linux-kexec-cpu-rollback");
    fs::create_dir_all(sysfs.path().join("cpu0")).unwrap();
    fs::create_dir_all(sysfs.path().join("cpu1")).unwrap();
    fs::write(sysfs.path().join("cpu0/online"), "1\n").unwrap();
    fs::write(sysfs.path().join("cpu1/online"), "1\n").unwrap();

    let proc_dir = sysfs.path().join("empty-proc");
    fs::create_dir_all(&proc_dir).unwrap();
    fs::write(proc_dir.join("kallsyms"), "80340000 T printk\n").unwrap();

    let dummy_path = sysfs.path().join("dummy.ko");
    let mut plat = CarrierPlatform::new(PlatformConfig {
        cpu_sysfs_dir: sysfs.path().to_path_buf(),
        proc_dir: proc_dir.clone(),
        ..PlatformConfig::default()
    });
    let gate_err = plat
        .kexec_load_module(&KexecRequest {
            module_bytes: b"\x7fELFnot-a-real-ko",
            module_path: &dummy_path,
            module_params: "",
        })
        .expect_err("incompatible kallsyms must refuse kexec_load_module");
    assert!(
        matches!(&gate_err, PlatformError::KexecFailed(msg) if msg.contains("Stock kernel ABI gate")),
        "got {gate_err:?}"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );

    fs::write(
        proc_dir.join("kallsyms"),
        "8004c3a4 T smp_send_stop\n\
         8004f0d8 T setup_mm_for_reboot\n\
         8004f174 T __iounmap\n\
         8004f3e4 T __arm_ioremap\n\
         800509cc T v7_flush_kern_cache_all\n\
         80051324 t l2x0_disable\n\
         80051374 t l2x0_flush_all\n\
         801adf10 T __copy_from_user\n\
         80350534 T printk\n",
    )
    .unwrap();
    assert!(matches!(
        plat.kexec_load_module(&KexecRequest {
            module_bytes: b"\x7fELFnot-a-real-ko",
            module_path: &dummy_path,
            module_params: "",
        }),
        Err(PlatformError::KexecFailed(_))
    ));
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );
}

#[test]
fn stock_linux_3_0_35_128kib_stack_safety_for_verify() {
    let fix = Fixture::create("stock-128kib-stack", SafetyPolicy::default());
    let bundle_path = fix.bundle_path.clone();

    let bundle_t = bundle_path.clone();
    std::thread::Builder::new()
        .name("gl-boot-128k-stack".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            let (_, verified) =
                verify_mzd_streaming(&bundle_t).expect("verify_mzd_streaming under 128 KiB stack");
            assert!(verified.total_bytes > 0);
        })
        .expect("spawn 128 KiB stack thread")
        .join()
        .expect("128 KiB stack thread panicked");

    #[cfg(target_os = "linux")]
    {
        let bin = env!("CARGO_BIN_EXE_mzd-carrier");
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg("ulimit -s 128 && exec \"$@\"")
            .arg("--")
            .arg(bin)
            .args(["verify", "--bundle", bundle_path.to_str().unwrap()])
            .output()
            .expect("run mzd-carrier verify under ulimit -s 128");
        assert!(
            out.status.success(),
            "mzd-carrier verify under ulimit -s 128 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn wdog_reset_cli_and_stage2_cancel_exits_to_stock_contract() {
    use mzd_carrier::flash_helper::{
        Stage2OverlayAction, Stage2OverlayBuildInputs, build_stage2_overlay_initrd,
    };

    assert_eq!(IMX6Q_WDOG1_PHYS_BASE, 0x020B_C000);
    assert_eq!(IMX6Q_WDOG1_MAP_BYTES, 4096);
    assert_eq!(IMX6Q_WDOG1_WCR_WARM_RESET, 0x0004);
    assert_eq!(
        trigger_imx6q_wdog1_warm_reset(true),
        Ok("DRY_RUN: WOULD_WDOG1_WARM_RESET (0x020bc000=0x0004)")
    );
    assert_eq!(
        option_a2_ffx00::stage2_menu::build_stage2_wdog_reset_args(),
        vec!["wdog-reset", "--confirm-wdog1-warm-reset"]
    );

    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    let no_confirm = Command::new(bin)
        .args(["wdog-reset"])
        .output()
        .expect("run mzd-carrier wdog-reset without confirmation");
    assert!(!no_confirm.status.success());

    let dry = Command::new(bin)
        .args(["wdog-reset", "--dry-run"])
        .output()
        .expect("run mzd-carrier wdog-reset --dry-run");
    assert!(dry.status.success());
    assert!(
        String::from_utf8_lossy(&dry.stdout)
            .contains("DRY_RUN: WOULD_WDOG1_WARM_RESET (0x020bc000=0x0004)")
    );

    // `build_stage2_overlay_initrd` emits `GL_FH_CANCEL_EXITS_TO_STOCK=1` strictly on `confirm-install`.
    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&0x424f_4f54u32.to_le_bytes());
    s0[4..8].copy_from_slice(&1u32.to_le_bytes());
    s0[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
    s0[0x44..0x48].copy_from_slice(&20u32.to_le_bytes());
    s0[0x48..0x4c].copy_from_slice(&512u32.to_le_bytes());
    s0[0x4c..0x50].copy_from_slice(&1u32.to_le_bytes());
    s0[0x50..0x54].copy_from_slice(&1u32.to_le_bytes());
    let fake_stock_initrd = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let fake_overlay = b"07070100000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000b00000000TRAILER!!!\0\0\0\0";

    let ci = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &fake_stock_initrd,
        factory_sector0: &s0,
        stage2_overlay: fake_overlay,
        action: Stage2OverlayAction::Menu {
            initial_screen: "confirm-install".to_string(),
            bench_stdin: false,
        },
        expected_stock_sha256: None,
    })
    .unwrap();
    assert!(String::from_utf8_lossy(&ci.initrd).contains("GL_FH_CANCEL_EXITS_TO_STOCK=1"));

    let menu = build_stage2_overlay_initrd(&Stage2OverlayBuildInputs {
        stock_initrd: &fake_stock_initrd,
        factory_sector0: &s0,
        stage2_overlay: fake_overlay,
        action: Stage2OverlayAction::Menu {
            initial_screen: "menu".to_string(),
            bench_stdin: false,
        },
        expected_stock_sha256: None,
    })
    .unwrap();
    assert!(!String::from_utf8_lossy(&menu.initrd).contains("GL_FH_CANCEL_EXITS_TO_STOCK="));
}
