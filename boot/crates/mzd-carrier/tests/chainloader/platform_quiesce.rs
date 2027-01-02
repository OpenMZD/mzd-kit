// SPDX-License-Identifier: GPL-3.0-or-later
//! `platform_quiesce` integration tests for `mzd-carrier`.

use crate::common::{Fixture, TempDir};
use mzd_carrier::manifest::SafetyPolicy;
use mzd_carrier::platform::{
    MountState, PlatformError, ReversePolarity, parse_gpio_value, parse_proc_mounts_state,
};
use mzd_carrier::verify::verify_mzd_streaming;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn gpio_polarity_and_proc_mounts_parsers() {
    // Active-low (Mazda Gen-1 default: 1 = idle, 0 = Reverse asserted)
    assert_eq!(parse_gpio_value("1\n", true), Ok(false));
    assert_eq!(parse_gpio_value("0\n", true), Ok(true));
    // Active-high
    assert_eq!(parse_gpio_value("1\n", false), Ok(true));
    assert_eq!(parse_gpio_value("0\n", false), Ok(false));
    assert!(parse_gpio_value("2\n", true).is_err());

    let mounts = "\
rootfs / rootfs rw 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 rw,relatime,data=ordered 0 0
/dev/sda1 /tmp/mnt/sd_nav vfat rw,noatime 0 0
";
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/data_persist"),
        MountState::MountedReadWrite
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/missing"),
        MountState::NotMounted
    );

    let mounts_ro = format!("{mounts}/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0\n");
    assert_eq!(
        parse_proc_mounts_state(&mounts_ro, "/tmp/mnt/data_persist"),
        MountState::MountedReadOnly
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_platform_reads_reverse_gpio_escape_flag_and_quiesce_mounts() {
    use mzd_carrier::manifest::EscapeHatch;
    use mzd_carrier::platform::{ChainloadPlatform, LinuxPlatform, PlatformConfig};

    let dir = TempDir::new("linux-platform");
    let gpio = dir.path().join("reverse_val");
    let esc = dir.path().join("escape_flag");
    let mounts = dir.path().join("proc_mounts");

    fs::write(&gpio, "1\n").unwrap(); // active-low idle -> false
    fs::write(
        &mounts,
        "rootfs / rootfs rw 0 0\n/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0\n",
    )
    .unwrap();

    let mut plat = LinuxPlatform::new(PlatformConfig {
        reverse_gpio_paths: vec![gpio.clone()],
        explicit_reverse_gpio: true,
        reverse_gpio_export_num: None,
        reverse_polarity: ReversePolarity::Auto {
            default_active_low: true,
        },
        escape_flag_paths: vec![esc.clone()],
        input_dev_dir: dir.path().join("no-input"),
        escape_keycodes: vec![158, 14, 1],
        quiesce_mount_path: PathBuf::from("/tmp/mnt/data_persist/"),
        proc_mounts_path: mounts.clone(),
        ..PlatformConfig::default()
    });

    assert_eq!(plat.is_reverse_engaged(), Ok(false));
    fs::write(&gpio, "0\n").unwrap(); // active-low asserted -> true
    assert_eq!(plat.is_reverse_engaged(), Ok(true));

    assert_eq!(
        plat.is_escape_hatch_triggered(EscapeHatch::HoldBack),
        Ok(false)
    );
    fs::write(&esc, "1").unwrap();
    assert_eq!(
        plat.is_escape_hatch_triggered(EscapeHatch::HoldBack),
        Ok(true)
    );
    assert_eq!(plat.is_escape_hatch_triggered(EscapeHatch::None), Ok(false));

    // Already mounted RO in proc_mounts (even with trailing slash!) -> quiesce_storage succeeds without EPERM
    assert_eq!(plat.quiesce_storage(), Ok(()));
    // restore_storage is a clean no-op because quiesce_storage didn't flip RW -> RO
    assert_eq!(plat.restore_storage(), Ok(()));

    // Missing Reverse GPIO -> fail-closed ReverseProbe error
    fs::remove_file(&gpio).unwrap();
    assert!(matches!(
        plat.is_reverse_engaged(),
        Err(PlatformError::ReverseProbe(_))
    ));
}

#[test]
fn proc_mounts_normalizes_trailing_slashes_and_octal_escapes() {
    let mounts = "\
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 rw,relatime 0 0
/dev/sda1 /mnt/my\\040sd\\011card vfat ro,noatime 0 0
rootfs / rootfs rw 0 0
";
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/data_persist/"),
        MountState::MountedReadWrite
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/tmp/mnt/data_persist///"),
        MountState::MountedReadWrite
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/mnt/my sd\tcard"),
        MountState::MountedReadOnly
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/mnt/my sd\tcard/"),
        MountState::MountedReadOnly
    );
    assert_eq!(
        parse_proc_mounts_state(mounts, "/"),
        MountState::MountedReadWrite
    );
}

#[test]
fn gpio43_reverse_polarity_handles_both_stock_inverted_and_raw_active_high() {
    use mzd_carrier::platform::{PlatformConfig, native_platform, resolve_gpio_active_low};

    let dir = TempDir::new("gpio43-polarity");
    let stock_rev = dir.path().join("Reverse");
    let raw_gpio43 = dir.path().join("gpio43");
    let raw_gpio43_no_al = dir.path().join("no-al").join("gpio43");
    let corrupt_dir = dir.path().join("corrupt-rev");
    fs::create_dir_all(&stock_rev).unwrap();
    fs::create_dir_all(&raw_gpio43).unwrap();
    fs::create_dir_all(&raw_gpio43_no_al).unwrap();
    fs::create_dir_all(&corrupt_dir).unwrap();

    // Case 1: Stock Mazda 3.0.35 /sys/class/gpio/Reverse (active_low=1 -> 1=Park, 0=Reverse)
    fs::write(stock_rev.join("active_low"), "1\n").unwrap();
    fs::write(stock_rev.join("value"), "1\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&stock_rev.join("value"), true, None),
        Ok(true)
    );
    let mut p_stock = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![stock_rev.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert_eq!(p_stock.is_reverse_engaged(), Ok(false));
    fs::write(stock_rev.join("value"), "0\n").unwrap();
    assert_eq!(p_stock.is_reverse_engaged(), Ok(true));

    // Case 2: Raw GPIO43 (DI_VIP_SHIFTR active_low=0 -> 0=Park, 1=Reverse)
    fs::write(raw_gpio43.join("active_low"), "0\n").unwrap();
    fs::write(raw_gpio43.join("value"), "0\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&raw_gpio43.join("value"), true, None),
        Ok(false)
    );
    let mut p_raw = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert_eq!(p_raw.is_reverse_engaged(), Ok(false));
    fs::write(raw_gpio43.join("value"), "1\n").unwrap();
    assert_eq!(p_raw.is_reverse_engaged(), Ok(true));

    // Case 3 (P0-1): Pre-existing raw gpio43/value WITHOUT sibling active_low MUST default
    // to active-HIGH (1=Reverse, 0=Park) — never silently inverted to active-low!
    fs::write(raw_gpio43_no_al.join("value"), "0\n").unwrap();
    assert_eq!(
        resolve_gpio_active_low(&raw_gpio43_no_al.join("value"), true, None),
        Ok(false)
    );
    let mut p_raw_no_al = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43_no_al.join("value")],
        reverse_gpio_export_num: None,
        reverse_polarity: ReversePolarity::Auto {
            default_active_low: true,
        },
        ..PlatformConfig::default()
    });
    assert_eq!(p_raw_no_al.is_reverse_engaged(), Ok(false));
    fs::write(raw_gpio43_no_al.join("value"), "1\n").unwrap();
    assert_eq!(p_raw_no_al.is_reverse_engaged(), Ok(true));

    // Case 4 (P0-1): Explicit CLI override (--reverse-active-low / --reverse-active-high)
    // wins unconditionally on BOTH raw gpio43 fallback AND stock Reverse!
    assert_eq!(
        resolve_gpio_active_low(&raw_gpio43.join("value"), false, Some(true)),
        Ok(true)
    );
    assert_eq!(
        resolve_gpio_active_low(&stock_rev.join("value"), true, Some(false)),
        Ok(false)
    );
    let mut p_explicit = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![raw_gpio43.join("value")],
        reverse_gpio_export_num: None,
        reverse_polarity: ReversePolarity::ActiveLow,
        ..PlatformConfig::default()
    });
    // raw_gpio43/value currently holds "1\n"; explicit --reverse-active-low treats "1" as idle
    assert_eq!(p_explicit.is_reverse_engaged(), Ok(false));

    // Case 5 (P0-1): Corrupt sibling active_low MUST fail closed (ReverseProbe -> exit 13)!
    fs::write(corrupt_dir.join("active_low"), "2\n").unwrap();
    fs::write(corrupt_dir.join("value"), "1\n").unwrap();
    assert!(resolve_gpio_active_low(&corrupt_dir.join("value"), true, None).is_err());
    let mut p_corrupt = native_platform(PlatformConfig {
        reverse_gpio_paths: vec![corrupt_dir.join("value")],
        reverse_gpio_export_num: None,
        ..PlatformConfig::default()
    });
    assert!(matches!(
        p_corrupt.is_reverse_engaged(),
        Err(PlatformError::ReverseProbe(_))
    ));
}

#[derive(Default)]
struct MockQuiesceOps {
    ro_results: std::collections::BTreeMap<String, Result<(), i32>>,
    freeze_results: std::collections::BTreeMap<String, Result<(), i32>>,
    log: Vec<String>,
}

impl mzd_carrier::platform::QuiesceOps for MockQuiesceOps {
    fn sync(&mut self) {
        self.log.push("sync".to_string());
    }
    fn remount_ro(&mut self, mp: &str) -> Result<(), i32> {
        self.log.push(format!("remount_ro:{mp}"));
        self.ro_results.get(mp).copied().unwrap_or(Ok(()))
    }
    fn remount_rw(&mut self, mp: &str) -> Result<(), i32> {
        self.log.push(format!("remount_rw:{mp}"));
        Ok(())
    }
    fn freeze_fs(&mut self, mp: &str) -> Result<(), i32> {
        self.log.push(format!("freeze:{mp}"));
        self.freeze_results
            .get(mp)
            .copied()
            .unwrap_or(Err(libc::EOPNOTSUPP))
    }
    fn thaw_fs(&mut self, mp: &str) -> Result<(), i32> {
        self.log.push(format!("thaw:{mp}"));
        Ok(())
    }
}

fn assert_quiesce_stock_ebusy_cases(targets: &[mzd_carrier::platform::QuiesceTarget]) {
    use mzd_carrier::platform::{
        QuiesceRollbackState, quiesce_mounts_with_ops, restore_mounts_with_ops,
    };

    // Case A: Real Stock Mazda 74.00.324A — CMUBOOT locks RO strictly, while /tmp/mnt/data_persist
    // returns EBUSY (sm_svclauncher reflash.log fd) & relfs returns EOPNOTSUPP on FIFREEZE!
    let mut ops_a = MockQuiesceOps::default();
    ops_a
        .ro_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EBUSY));
    ops_a
        .freeze_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EOPNOTSUPP));
    let mut rb_a = QuiesceRollbackState::default();
    quiesce_mounts_with_ops(targets, &mut ops_a, &mut rb_a)
        .expect("stock /tmp/mnt/data_persist EBUSY must succeed after double sync");
    assert_eq!(rb_a.remounted_ro, vec!["/tmp/mnt/cmuboot"]);
    assert!(rb_a.frozen.is_empty());
    assert_eq!(
        ops_a.log,
        vec![
            "sync",
            "remount_ro:/tmp/mnt/cmuboot",
            "remount_ro:/tmp/mnt/data_persist",
            "freeze:/tmp/mnt/data_persist",
            "sync",
            "sync",
        ]
    );
    restore_mounts_with_ops(&mut ops_a, &mut rb_a).unwrap();
    assert_eq!(
        ops_a.log.last().map(String::as_str),
        Some("remount_rw:/tmp/mnt/cmuboot")
    );

    // Case B: FIFREEZE succeeds on busy /tmp/mnt/data_persist -> restore_mounts_with_ops MUST call FITHAW!
    let mut ops_b = MockQuiesceOps::default();
    ops_b
        .ro_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EBUSY));
    ops_b
        .freeze_results
        .insert("/tmp/mnt/data_persist".to_string(), Ok(()));
    let mut rb_b = QuiesceRollbackState::default();
    quiesce_mounts_with_ops(targets, &mut ops_b, &mut rb_b).unwrap();
    assert_eq!(rb_b.frozen, vec!["/tmp/mnt/data_persist"]);
    restore_mounts_with_ops(&mut ops_b, &mut rb_b).unwrap();
    assert!(
        ops_b
            .log
            .contains(&"thaw:/tmp/mnt/data_persist".to_string())
    );
    assert!(
        ops_b
            .log
            .contains(&"remount_rw:/tmp/mnt/cmuboot".to_string())
    );
    assert!(rb_b.frozen.is_empty() && rb_b.remounted_ro.is_empty());
}

#[test]
fn storage_quiesce_locks_cmuboot_strictly_and_tolerates_stock_data_persist_ebusy() {
    use mzd_carrier::platform::{
        MountState, QuiesceRollbackState, find_containing_mount, plan_quiesce_targets,
        quiesce_mounts_with_ops,
    };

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

    assert_quiesce_stock_ebusy_cases(&targets);

    // Case C: CMUBOOT itself returning EBUSY MUST FAIL CLOSED (strict)!
    let mut ops_c = MockQuiesceOps::default();
    ops_c
        .ro_results
        .insert("/tmp/mnt/cmuboot".to_string(), Err(libc::EBUSY));
    let mut rb_c = QuiesceRollbackState::default();
    assert!(matches!(
        quiesce_mounts_with_ops(&targets, &mut ops_c, &mut rb_c),
        Err(PlatformError::StorageQuiesce(_))
    ));

    // Case D: Non-EBUSY error (EPERM) on /tmp/mnt/data_persist MUST FAIL CLOSED AND roll back CMUBOOT RW!
    let mut ops_d = MockQuiesceOps::default();
    ops_d
        .ro_results
        .insert("/tmp/mnt/data_persist".to_string(), Err(libc::EPERM));
    let mut rb_d = QuiesceRollbackState::default();
    assert!(matches!(
        quiesce_mounts_with_ops(&targets, &mut ops_d, &mut rb_d),
        Err(PlatformError::StorageQuiesce(_))
    ));
    assert!(
        ops_d
            .log
            .contains(&"remount_rw:/tmp/mnt/cmuboot".to_string()),
        "failed secondary quiesce must roll back already-RO CMUBOOT"
    );
    assert!(rb_d.remounted_ro.is_empty());

    // Case E: Explicit `--quiesce-mount "$BOOT_DIR"` deduplicates into a single strict CMUBOOT entry!
    let dedup = plan_quiesce_targets(
        Some(proc_mounts),
        Some("/tmp/mnt/cmuboot"),
        "/tmp/mnt/cmuboot",
        true,
    );
    assert_eq!(dedup.len(), 1);
    assert_eq!(dedup[0].mount_point, "/tmp/mnt/cmuboot");
    assert!(!dedup[0].allow_ebusy);

    // Case F: boot_dir residing directly on rootfs `/` must never queue `/` for remount RO!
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
    use mzd_carrier::platform::{
        SecondaryCpuOfflineGuard, discover_secondary_cpu_online_paths, parse_secondary_cpu_id,
    };

    // 1. CPU directory parser strictly excludes cpu0 and non-numeric sysfs entries.
    assert_eq!(parse_secondary_cpu_id("cpu0"), None);
    assert_eq!(parse_secondary_cpu_id("cpu"), None);
    assert_eq!(parse_secondary_cpu_id("cpufreq"), None);
    assert_eq!(parse_secondary_cpu_id("cpuidle"), None);
    assert_eq!(parse_secondary_cpu_id("cpu1a"), None);
    assert_eq!(parse_secondary_cpu_id("cpu1"), Some(1));
    assert_eq!(parse_secondary_cpu_id("cpu2"), Some(2));
    assert_eq!(parse_secondary_cpu_id("cpu10"), Some(10));

    // 2. Missing sysfs dir (single-core / non-hotplug kernel) is a clean no-op.
    let missing = TempDir::new("cpu-sysfs-missing");
    let guard_missing =
        SecondaryCpuOfflineGuard::offline_all(&missing.path().join("nope")).unwrap();
    assert!(guard_missing.offlined_paths().is_empty());

    // 3. Multi-core sysfs: cpu0 untouched, already-offline cpu2 untouched, cpu1 & cpu3
    //    offlined ascending and restored cleanly to "1\n" on Drop!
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

    let discovered = discover_secondary_cpu_online_paths(sysfs.path());
    assert_eq!(
        discovered.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    {
        let guard = SecondaryCpuOfflineGuard::offline_all(sysfs.path())
            .expect("offlining cpu1 and cpu3 must succeed");
        assert_eq!(guard.offlined_paths().len(), 2);
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu0/online")).unwrap(),
            "1\n",
            "boot cpu0 must NEVER be offlined"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
            "0\n"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu2/online")).unwrap(),
            "0\n"
        );
        assert_eq!(
            fs::read_to_string(sysfs.path().join("cpu3/online")).unwrap(),
            "0\n"
        );
    }

    // After Drop: cpu1 & cpu3 restored to "1\n", pre-offline cpu2 remains "0\n"!
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu0/online")).unwrap(),
        "1\n"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu2/online")).unwrap(),
        "0\n",
        "already-offline cpu2 must NOT be spuriously brought online on rollback"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu3/online")).unwrap(),
        "1\n"
    );
}

#[cfg(unix)]
#[test]
fn secondary_cpu_offline_guard_fails_closed_and_rolls_back_on_symlink_or_corrupt_node() {
    use mzd_carrier::platform::SecondaryCpuOfflineGuard;
    use std::os::unix::fs::symlink;

    // 1. Symlink at cpu2/online -> fails closed (O_NOFOLLOW), preserves symlink target,
    //    AND automatically restores earlier-offlined cpu1/online back to "1\n"!
    let sysfs = TempDir::new("cpu-sysfs-symlink");
    let outside = TempDir::new("cpu-sysfs-outside");
    let secret = outside.path().join("secret");
    fs::write(&secret, "1\n").unwrap();

    fs::create_dir_all(sysfs.path().join("cpu1")).unwrap();
    fs::create_dir_all(sysfs.path().join("cpu2")).unwrap();
    fs::write(sysfs.path().join("cpu1/online"), "1\n").unwrap();
    symlink(&secret, sysfs.path().join("cpu2/online")).unwrap();

    let err = SecondaryCpuOfflineGuard::offline_all(sysfs.path())
        .expect_err("symlinked cpu2/online MUST fail closed");
    assert!(matches!(err, PlatformError::KexecFailed(_)));
    assert_eq!(
        fs::read_to_string(&secret).unwrap(),
        "1\n",
        "symlink target must never be modified"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n",
        "cpu1 MUST be rolled back online when cpu2 fails"
    );

    // 2. Corrupt cpu2/online value -> fails closed AND rolls back cpu1 online!
    fs::remove_file(sysfs.path().join("cpu2/online")).unwrap();
    fs::write(sysfs.path().join("cpu2/online"), "maybe\n").unwrap();
    let err2 = SecondaryCpuOfflineGuard::offline_all(sysfs.path())
        .expect_err("corrupt cpu2/online MUST fail closed");
    assert!(matches!(err2, PlatformError::KexecFailed(_)));
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_kexec_load_module_pins_cpu0_offlines_secondary_and_rolls_back_on_error() {
    use mzd_carrier::{
        ChainloadPlatform, KexecRequest, PlatformConfig, PlatformError, platform::LinuxPlatform,
    };

    let sysfs = TempDir::new("linux-kexec-cpu-rollback");
    fs::create_dir_all(sysfs.path().join("cpu0")).unwrap();
    fs::create_dir_all(sysfs.path().join("cpu1")).unwrap();
    fs::write(sysfs.path().join("cpu0/online"), "1\n").unwrap();
    fs::write(sysfs.path().join("cpu1/online"), "1\n").unwrap();

    let mut before_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let have_before = unsafe {
        libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut before_set) == 0
    };
    assert!(have_before, "sched_getaffinity should succeed on Linux");

    let proc_dir = sysfs.path().join("empty-proc");
    fs::create_dir_all(&proc_dir).unwrap();
    // Incompatible / missing kallsyms MUST fail closed BEFORE offlining secondary CPUs!
    let dummy_path = sysfs.path().join("dummy.ko");
    let mut plat = LinuxPlatform::new(PlatformConfig {
        cpu_sysfs_dir: sysfs.path().to_path_buf(),
        proc_dir: proc_dir.clone(),
        ..PlatformConfig::default()
    });
    fs::write(proc_dir.join("kallsyms"), "80340000 T printk\n").unwrap();
    let gate_err = plat
        .kexec_load_module(&KexecRequest {
            module_bytes: b"\x7fELFnot-a-real-ko",
            module_path: &dummy_path,
            kernel_path: &dummy_path,
            dtb_path: &dummy_path,
            initramfs_path: Some(&dummy_path),
            cmdline: None,
            module_params: "",
        })
        .expect_err("incompatible kallsyms must refuse kexec_load_module");
    assert!(
        matches!(&gate_err, PlatformError::KexecFailed(msg) if msg.contains("Stock kernel ABI gate")),
        "expected Stock kernel ABI gate error, got {gate_err:?}"
    );
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n"
    );

    // Compatible Stock 74.x kallsyms passes the gate and exercises CPU0 pin + secondary offline
    // + rollback on SYS_init_module failure.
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
    let res = plat.kexec_load_module(&KexecRequest {
        module_bytes: b"\x7fELFnot-a-real-ko",
        module_path: &dummy_path,
        kernel_path: &dummy_path,
        dtb_path: &dummy_path,
        initramfs_path: Some(&dummy_path),
        cmdline: None,
        module_params: "",
    });
    assert!(
        matches!(res, Err(PlatformError::KexecFailed(_))),
        "invalid ELF module must return KexecFailed, got {res:?}"
    );

    // Rollback invariants: cpu1/online restored to "1\n" AND CPU affinity restored!
    assert_eq!(
        fs::read_to_string(sysfs.path().join("cpu1/online")).unwrap(),
        "1\n",
        "cpu1/online MUST be restored to 1 after SYS_init_module fails"
    );
    let mut after_set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe {
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut after_set)
        },
        0
    );
    for cpu in 0..64 {
        let b = unsafe { libc::CPU_ISSET(cpu, &before_set) };
        let a = unsafe { libc::CPU_ISSET(cpu, &after_set) };
        assert_eq!(
            a, b,
            "CPU {cpu} affinity bit must be restored after kexec failure"
        );
    }
}

#[cfg(unix)]
#[derive(Default)]
struct MockProcState {
    stopped: Vec<u32>,
    continued: Vec<u32>,
    slept_ms: Vec<u64>,
}

#[cfg(unix)]
struct MockProcOps {
    proc_dir: PathBuf,
    state: std::rc::Rc<std::cell::RefCell<MockProcState>>,
}

#[cfg(unix)]
impl mzd_carrier::platform::ProcessQuiesceOps for MockProcOps {
    fn sigstop(&mut self, pid: u32) -> std::io::Result<bool> {
        if pid == 600 {
            // Simulate process exiting (ESRCH) right before SIGSTOP delivery.
            return Ok(false);
        }
        self.state.borrow_mut().stopped.push(pid);
        // Transition mock /proc/<pid>/stat + task/<pid>/stat into 'T' state.
        let pdir = self.proc_dir.join(pid.to_string());
        let stat_line = format!("{pid} (stopped) T 1 {pid} {pid} 0 -1\n");
        let _ = fs::write(pdir.join("stat"), &stat_line);
        let _ = fs::write(
            pdir.join("task").join(pid.to_string()).join("stat"),
            &stat_line,
        );
        Ok(true)
    }
    fn sigcont(&mut self, pid: u32) {
        self.state.borrow_mut().continued.push(pid);
    }
    fn sleep_ms(&mut self, ms: u64) {
        self.state.borrow_mut().slept_ms.push(ms);
    }
}

#[cfg(unix)]
fn write_mock_pu_proc_tree(proc_root: &std::path::Path) {
    use std::os::unix::fs::symlink;

    let make_proc =
        |pid: u32, name: &str, state: char, fd_target: Option<&str>, maps: Option<&str>| {
            let pdir = proc_root.join(pid.to_string());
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
    make_proc(600, "racy_logo", 'R', Some("/dev/graphics/galcore"), None);
}

#[cfg(unix)]
fn assert_pu_device_and_stat_parsers() {
    use mzd_carrier::platform::{is_pu_device_path, parse_proc_stat_state};

    // 1. Device path matcher accepts ONLY i.MX6 PU-domain devices (never fb0/spi/vim_app).
    assert!(is_pu_device_path("/dev/galcore"));
    assert!(is_pu_device_path("/dev/galcore0"));
    assert!(is_pu_device_path("/dev/graphics/galcore"));
    assert!(is_pu_device_path("/dev/mxc_vpu"));
    assert!(is_pu_device_path("/dev/mxc_vpu (deleted)"));
    assert!(!is_pu_device_path("/dev/galcore_fake"));
    assert!(!is_pu_device_path("/dev/fb0"));
    assert!(!is_pu_device_path("/dev/mxc_ipu"));
    assert!(!is_pu_device_path("/dev/spidev0.0"));
    assert!(!is_pu_device_path("/usr/lib/libGAL.so"));

    // 2. /proc/<pid>/stat parser handles spaces and nested parentheses inside comm safely.
    assert_eq!(
        parse_proc_stat_state("304 (jciNativegui) S 1 304 304 0 -1"),
        Some('S')
    );
    assert_eq!(
        parse_proc_stat_state("713 (opera (render) proc) R 1 713 713"),
        Some('R')
    );
    assert_eq!(parse_proc_stat_state("900 (tranlogo) T 1 900"), Some('T'));
    assert_eq!(parse_proc_stat_state("malformed"), None);
}

#[cfg(unix)]
#[test]
fn pu_client_quiesce_guard_stops_galcore_and_vpu_clients_and_resumes_on_drop() {
    use mzd_carrier::platform::{
        PuClientQuiesceGuard, discover_pu_client_pids, is_pid_fully_stopped_or_gone,
    };
    use std::cell::RefCell;
    use std::rc::Rc;

    assert_pu_device_and_stat_parsers();

    // 3. Mock /proc tree with diverse processes (init, self, vim_app, galcore, stopped, vpu, ESRCH).
    let proc = TempDir::new("mock-proc-pu-quiesce");
    write_mock_pu_proc_tree(proc.path());

    assert_eq!(
        discover_pu_client_pids(proc.path(), &[50]),
        vec![304, 520, 600]
    );
    assert!(!is_pid_fully_stopped_or_gone(proc.path(), 304));
    assert!(is_pid_fully_stopped_or_gone(proc.path(), 410));

    let state = Rc::new(RefCell::new(MockProcState::default()));
    {
        let guard = PuClientQuiesceGuard::quiesce(
            proc.path(),
            &[50],
            MockProcOps {
                proc_dir: proc.path().to_path_buf(),
                state: Rc::clone(&state),
            },
        );
        assert_eq!(guard.stopped_pids(), &[304, 520]);
        assert!(is_pid_fully_stopped_or_gone(proc.path(), 304));
        assert!(is_pid_fully_stopped_or_gone(proc.path(), 520));
        // Confirm drain sleep occurred once when PU clients were stopped.
        assert_eq!(state.borrow().slept_ms, vec![150]);
        assert!(state.borrow().continued.is_empty());
    }
    // On Drop: resumed in reverse order, never touched pid 1, 50, 114, 410, or 600!
    assert_eq!(state.borrow().stopped, vec![304, 520]);
    assert_eq!(state.borrow().continued, vec![520, 304]);

    // 4. Fast path when NO PU clients exist: 0 signals, 0 ms sleep!
    let empty_proc = TempDir::new("mock-proc-empty");
    let empty_state = Rc::new(RefCell::new(MockProcState::default()));
    {
        let guard = PuClientQuiesceGuard::quiesce(
            empty_proc.path(),
            &[50],
            MockProcOps {
                proc_dir: empty_proc.path().to_path_buf(),
                state: Rc::clone(&empty_state),
            },
        );
        assert!(guard.stopped_pids().is_empty());
    }
    assert!(empty_state.borrow().stopped.is_empty());
    assert!(empty_state.borrow().continued.is_empty());
    assert!(empty_state.borrow().slept_ms.is_empty());
}

#[test]
fn stock_linux_3_0_35_128kib_stack_safety_for_verify() {
    // Stock Mazda Linux 3.0.35 defaults to `ulimit -s 128` (128 KiB RLIMIT_STACK).
    // Verify streaming `.mzd` payload hashing (`verify_mzd_streaming`) stays within a 128 KiB stack.
    let fix = Fixture::create("stock-128kib-stack", SafetyPolicy::default());
    let bundle_path = fix.bundle_path.clone();

    let bundle_t = bundle_path.clone();
    let handle = std::thread::Builder::new()
        .name("gl-boot-128k-stack".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            let (_, verified) =
                verify_mzd_streaming(&bundle_t).expect("verify_mzd_streaming under 128 KiB stack");
            assert!(verified.total_bytes > 0);
        })
        .expect("spawn 128 KiB stack thread");
    handle.join().expect("128 KiB stack thread panicked");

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
            "mzd-carrier verify under ulimit -s 128 failed ({:?}): stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn wdog_reset_cli_and_stage2_cancel_exits_to_stock_contract() {
    use mzd_carrier::flash_helper::{
        Stage2OverlayAction, Stage2OverlayBuildInputs, build_stage2_overlay_initrd,
    };
    use mzd_carrier::platform::{
        IMX6Q_WDOG1_MAP_BYTES, IMX6Q_WDOG1_PHYS_BASE, IMX6Q_WDOG1_WCR_WARM_RESET,
        trigger_imx6q_wdog1_warm_reset,
    };

    assert_eq!(IMX6Q_WDOG1_PHYS_BASE, 0x020B_C000);
    assert_eq!(IMX6Q_WDOG1_MAP_BYTES, 4096);
    assert_eq!(IMX6Q_WDOG1_WCR_WARM_RESET, 0x0004);

    // 1. CLI contract: missing confirmation fails closed; --dry-run succeeds cleanly.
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
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("DRY_RUN: WOULD_WDOG1_WARM_RESET (0x020bc000=0x0004)"));

    // 2. Symlink target rejected fail-closed even on --dry-run!
    let tmp = TempDir::new("wdog-reset-contract");
    let backing = tmp.path().join("wdog.bin");
    fs::write(&backing, vec![0u8; IMX6Q_WDOG1_MAP_BYTES]).unwrap();
    #[cfg(unix)]
    {
        let link = tmp.path().join("wdog-link");
        std::os::unix::fs::symlink(&backing, &link).unwrap();
        assert!(trigger_imx6q_wdog1_warm_reset(Some(&link), true).is_err());
    }

    // 3. On Linux, real mmap backing-file write proves exact 16-bit LE 0x0004 via CLI args
    //    produced by `option_a2_ffx00::stage2_menu::build_stage2_wdog_reset_args()`!
    #[cfg(target_os = "linux")]
    {
        let mut args = option_a2_ffx00::stage2_menu::build_stage2_wdog_reset_args();
        args.push("--dev-mem".to_string());
        args.push(backing.to_string_lossy().to_string());
        let out = Command::new(bin)
            .args(&args)
            .output()
            .expect("run mzd-carrier wdog-reset against backing file");
        assert!(
            out.status.success(),
            "wdog-reset backing file failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let bytes = fs::read(&backing).unwrap();
        assert_eq!(&bytes[0..2], &IMX6Q_WDOG1_WCR_WARM_RESET.to_le_bytes());
        assert!(bytes[2..].iter().all(|&b| b == 0));
    }

    // 4. `build_stage2_overlay_initrd` emits `GL_FH_CANCEL_EXITS_TO_STOCK=1` strictly on
    //    `confirm-install` (and omits it on `menu`), matching Stock-launched Stage 2 Cancel contract.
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
    .expect("build confirm-install stage2 overlay");
    let ci_txt = String::from_utf8_lossy(&ci.initrd);
    assert!(ci_txt.contains("GL_FH_CANCEL_EXITS_TO_STOCK=1"));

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
    .expect("build menu stage2 overlay");
    let menu_txt = String::from_utf8_lossy(&menu.initrd);
    assert!(!menu_txt.contains("GL_FH_CANCEL_EXITS_TO_STOCK="));
}
