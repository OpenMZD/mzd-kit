// SPDX-License-Identifier: GPL-3.0-or-later
//! Sysfs devtmpfs, GPIO aliases, removable disk, RCU kicker, and Linux-only FFI/scanner/TTY tests.

use super::super::*;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn sysfs_dev_major_minor_parser_and_linux_dev_encoding() {
    assert_eq!(parse_sysfs_dev_major_minor("8:1\n").unwrap(), (8, 1));
    assert_eq!(parse_sysfs_dev_major_minor("8:17").unwrap(), (8, 17));
    assert_eq!(parse_sysfs_dev_major_minor("179:0\n").unwrap(), (179, 0));
    assert_eq!(
        parse_sysfs_dev_major_minor("4095:1048575").unwrap(),
        (4095, 1_048_575)
    );

    // Linux new_encode_dev(maj, min) == (min & 0xff) | ((maj & 0xfff) << 8) | ((min & !0xff) << 12)
    assert_eq!(encode_linux_dev(1, 3), 0x0103);
    assert_eq!(encode_linux_dev(8, 17), (8 << 8) | 17);
    assert_eq!(encode_linux_dev(179, 4), (179 << 8) | 4);
    assert_eq!(encode_linux_dev(8, 256), (8 << 8) | (256 << 12));
    assert_eq!(
        encode_linux_dev(4095, 0x000f_ffff),
        0xff | (0x0fff << 8) | (0x000f_ff00 << 12)
    );

    assert!(parse_sysfs_dev_major_minor("").is_err());
    assert!(parse_sysfs_dev_major_minor("8").is_err());
    assert!(parse_sysfs_dev_major_minor("0:1").is_err());
    assert!(parse_sysfs_dev_major_minor("4096:0").is_err());
    assert!(parse_sysfs_dev_major_minor("8:1048576").is_err());
    assert!(parse_sysfs_dev_major_minor("abc:1").is_err());
    assert!(parse_sysfs_dev_major_minor("8:def").is_err());
    assert!(parse_sysfs_dev_major_minor("-1:1").is_err());
}

#[cfg(target_os = "linux")]
fn assert_linux_mknodat_roundtrip(tmp: &Path, sd_sysfs: &Path, mmc_sysfs: &Path, tty_sysfs: &Path) {
    use std::os::unix::fs::MetadataExt;

    if let Ok(meta) = std::fs::metadata("/dev/null") {
        assert_eq!(meta.rdev(), encode_linux_dev(1, 3));
    }

    let new_sd = tmp.join("sdb1-new");
    match ensure_dev_node_from_sysfs(&new_sd, sd_sysfs, SysfsDevKind::Block) {
        Ok(true) => {
            assert_eq!(
                std::fs::symlink_metadata(&new_sd).unwrap().rdev(),
                encode_linux_dev(8, 17)
            );
            assert!(ensure_dev_node_from_sysfs(&new_sd, sd_sysfs, SysfsDevKind::Block).unwrap());
            let drifted_sd = tmp.join("sysfs-sdb1-drifted");
            std::fs::write(&drifted_sd, "8:33\n").unwrap();
            assert!(ensure_dev_node_from_sysfs(&new_sd, &drifted_sd, SysfsDevKind::Block).unwrap());
            assert_eq!(
                std::fs::symlink_metadata(&new_sd).unwrap().rdev(),
                encode_linux_dev(8, 33)
            );
            let wrong_kind = ensure_dev_node_from_sysfs(&new_sd, tty_sysfs, SysfsDevKind::Char)
                .expect_err("block node squatting at char path must fail closed");
            assert!(wrong_kind.contains("not a char device"), "{wrong_kind}");

            let new_mmc = tmp.join("mmcblk0p4-new");
            assert!(ensure_dev_node_from_sysfs(&new_mmc, mmc_sysfs, SysfsDevKind::Block).unwrap());
            assert_eq!(
                std::fs::symlink_metadata(&new_mmc).unwrap().rdev(),
                encode_linux_dev(179, 4)
            );

            let new_tty = tmp.join("ttymxc0-new");
            assert!(ensure_dev_node_from_sysfs(&new_tty, tty_sysfs, SysfsDevKind::Char).unwrap());
            assert_eq!(
                std::fs::symlink_metadata(&new_tty).unwrap().rdev(),
                encode_linux_dev(207, 16)
            );
            let drifted_tty = tmp.join("sysfs-ttymxc0-drifted");
            std::fs::write(&drifted_tty, "207:17\n").unwrap();
            assert!(
                ensure_dev_node_from_sysfs(&new_tty, &drifted_tty, SysfsDevKind::Char).unwrap()
            );
            assert_eq!(
                std::fs::symlink_metadata(&new_tty).unwrap().rdev(),
                encode_linux_dev(207, 17)
            );
            let wrong_blk = ensure_dev_node_from_sysfs(&new_tty, sd_sysfs, SysfsDevKind::Block)
                .expect_err("char node squatting at block path must fail closed");
            assert!(wrong_blk.contains("not a block device"), "{wrong_blk}");
        }
        Ok(false) => panic!("expected Ok(true) or Err on missing node with valid sysfs"),
        Err(e) => {
            assert!(e.contains("mknodat("), "unexpected error: {e}");
        }
    }
}

#[test]
fn stock_3035_fake_sysfs_devtmpfs_contract_block_and_char_nodes() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    let tmp = std::env::temp_dir().join(format!(
        "mzd-boot-stock3035-devtmpfs-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    for (dev_name, kind) in [
        ("sdb1", SysfsDevKind::Block),
        ("mmcblk0p4", SysfsDevKind::Block),
        ("ttymxc0", SysfsDevKind::Char),
    ] {
        let res = ensure_dev_node_from_sysfs(
            &tmp.join(dev_name),
            &tmp.join(format!("missing-{dev_name}-dev")),
            kind,
        )
        .expect("missing sysfs dev must return Ok(false)");
        assert!(!res);
    }

    let bad_sysfs = tmp.join("sysfs-bad");
    std::fs::write(&bad_sysfs, "not-a-dev\n").unwrap();
    assert!(
        ensure_dev_node_from_sysfs(&tmp.join("sdb1"), &bad_sysfs, SysfsDevKind::Block).is_err()
    );
    assert!(
        ensure_dev_node_from_sysfs(&tmp.join("ttymxc0"), &bad_sysfs, SysfsDevKind::Char).is_err()
    );

    let sd_sysfs = tmp.join("sysfs-sdb1");
    let mmc_sysfs = tmp.join("sysfs-mmcblk0p4");
    let tty_sysfs = tmp.join("sysfs-ttymxc0");
    std::fs::write(&sd_sysfs, "8:17\n").unwrap();
    std::fs::write(&mmc_sysfs, "179:4\n").unwrap();
    std::fs::write(&tty_sysfs, "207:16\n").unwrap();

    #[cfg(unix)]
    for (name, sysfs, kind, expected_word) in [
        ("sdb1-sym", &sd_sysfs, SysfsDevKind::Block, "block"),
        ("mmcblk0p4-sym", &mmc_sysfs, SysfsDevKind::Block, "block"),
        ("ttymxc0-sym", &tty_sysfs, SysfsDevKind::Char, "char"),
    ] {
        let sym_dev = tmp.join(name);
        symlink("/dev/null", &sym_dev).unwrap();
        let err = ensure_dev_node_from_sysfs(&sym_dev, sysfs, kind)
            .expect_err("symlinked device node must fail closed");
        assert!(err.contains("symlink"), "{err}");
        assert!(err.contains(expected_word), "{err}");
        let wait_err = wait_dev_node_from_sysfs(&sym_dev, sysfs, kind, 5, Duration::from_secs(10))
            .expect_err("wait_dev_node_from_sysfs must propagate symlink error");
        assert!(wait_err.contains("symlink"), "{wait_err}");
    }

    for (name, sysfs, kind, expected_phrase) in [
        (
            "sdb1-reg",
            &sd_sysfs,
            SysfsDevKind::Block,
            "not a block device",
        ),
        (
            "mmcblk0p4-reg",
            &mmc_sysfs,
            SysfsDevKind::Block,
            "not a block device",
        ),
        (
            "ttymxc0-reg",
            &tty_sysfs,
            SysfsDevKind::Char,
            "not a char device",
        ),
    ] {
        let reg_dev = tmp.join(name);
        std::fs::write(&reg_dev, b"squatter").unwrap();
        let err = ensure_dev_node_from_sysfs(&reg_dev, sysfs, kind)
            .expect_err("regular file squatter must fail closed");
        assert!(err.contains(expected_phrase), "{err}");
    }

    assert!(!wait_dev_node_from_sysfs(
        &tmp.join("absent"),
        &tmp.join("absent-sysfs"),
        SysfsDevKind::Block,
        2,
        Duration::from_millis(1),
    )
    .unwrap());

    #[cfg(target_os = "linux")]
    assert_linux_mknodat_roundtrip(&tmp, &sd_sysfs, &mmc_sysfs, &tty_sysfs);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn stock_3035_fake_sysfs_gpio_aliases_wdi_usb_pwr_and_fail_loudly() {
    assert_eq!(HW_WDI_GPIO, 84);
    assert_eq!(HW_WDI_ALIASES, ["Watchdog Interrupt", "gpio84"]);
    assert_eq!(HW_WDI_DISABLE_GPIO, 87);
    assert_eq!(HW_WDI_DISABLE_ALIASES, ["Watchdog Disable", "gpio87"]);
    assert_eq!(USB_HOST1_PWR_GPIO, 95);
    assert_eq!(USB_HOST1_PWR_ALIASES, ["DO_HOST1_PWR", "gpio95"]);
    assert_eq!(USB_OTG_PWR_GPIO, 111);
    assert_eq!(USB_OTG_PWR_ALIASES, ["DO_OTG_PWR", "gpio111"]);

    let tmp = std::env::temp_dir().join(format!(
        "mzd-boot-stock3035-gpio-suite-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    let wdi_dis = tmp.join("Watchdog Disable");
    let wdi_int = tmp.join("Watchdog Interrupt");
    std::fs::create_dir_all(&wdi_dis).unwrap();
    std::fs::create_dir_all(&wdi_int).unwrap();
    std::fs::write(wdi_dis.join("value"), "0\n").unwrap();
    std::fs::write(wdi_int.join("value"), "0\n").unwrap();

    let dis_dir = set_sysfs_gpio_output_at(
        &tmp,
        HW_WDI_DISABLE_GPIO,
        &HW_WDI_DISABLE_ALIASES,
        true,
        || panic!("must not export pre-exported Watchdog Disable"),
    )
    .expect("Watchdog Disable must drive HIGH via value-only fallback");
    assert_eq!(dis_dir, wdi_dis);
    assert!(!wdi_dis.join("direction").exists());
    assert_eq!(
        std::fs::read_to_string(wdi_dis.join("value")).unwrap(),
        "1\n"
    );

    let kicked_dir = kick_hw_wdi_at(&tmp).expect("kick_hw_wdi_at must pulse Watchdog Interrupt");
    assert_eq!(kicked_dir, wdi_int);
    assert!(!wdi_int.join("direction").exists());
    assert_eq!(
        std::fs::read_to_string(wdi_int.join("value")).unwrap(),
        "0\n"
    );

    let h1_dir = tmp.join("DO_HOST1_PWR");
    std::fs::create_dir_all(&h1_dir).unwrap();
    std::fs::write(h1_dir.join("value"), "0\n").unwrap();
    let h1_res = set_sysfs_gpio_output_at(
        &tmp,
        USB_HOST1_PWR_GPIO,
        &USB_HOST1_PWR_ALIASES,
        true,
        || panic!("must not export pre-exported DO_HOST1_PWR"),
    )
    .expect("DO_HOST1_PWR must drive HIGH");
    assert_eq!(h1_res, h1_dir);
    assert_eq!(
        std::fs::read_to_string(h1_dir.join("value")).unwrap(),
        "1\n"
    );

    let export_file = tmp.join("export");
    std::fs::write(&export_file, "").unwrap();
    let otg_res =
        set_sysfs_gpio_output_at(&tmp, USB_OTG_PWR_GPIO, &USB_OTG_PWR_ALIASES, true, || {
            assert_eq!(std::fs::read_to_string(&export_file).unwrap(), "111\n");
            let d = tmp.join("DO_OTG_PWR");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("direction"), "in\n").unwrap();
            std::fs::write(d.join("value"), "0\n").unwrap();
        })
        .expect("post-export DO_OTG_PWR must resolve");
    assert_eq!(otg_res, tmp.join("DO_OTG_PWR"));
    assert_eq!(
        std::fs::read_to_string(otg_res.join("direction")).unwrap(),
        "high\n"
    );
    assert_eq!(
        std::fs::read_to_string(otg_res.join("value")).unwrap(),
        "1\n"
    );

    let empty_root = tmp.join("empty-gpio");
    std::fs::create_dir_all(&empty_root).unwrap();
    let wdi_err = kick_hw_wdi_at(&empty_root).expect_err("missing gpio84 must fail loudly");
    assert!(wdi_err.contains("sysfs gpio 84"), "{wdi_err}");
    assert!(wdi_err.contains("Watchdog Interrupt"), "{wdi_err}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn rcu_kicker_ticks_joins_fast_and_survives_panic() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let ticks = Arc::new(AtomicUsize::new(0));
    let res = rcu_umount::run_with_rcu_kicker_with_interval(
        Duration::from_millis(10),
        Some(Arc::clone(&ticks)),
        || {
            std::thread::sleep(Duration::from_millis(55));
            42u32
        },
    );
    assert_eq!(res, 42);
    let after_return = ticks.load(Ordering::Relaxed);
    assert!(after_return >= 2);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(ticks.load(Ordering::Relaxed), after_return);

    let t_fast = Instant::now();
    let fast_val =
        rcu_umount::run_with_rcu_kicker_with_interval(Duration::from_secs(5), None, || "fast");
    assert_eq!(fast_val, "fast");
    assert!(t_fast.elapsed() < Duration::from_millis(500));

    let panic_ticks = Arc::new(AtomicUsize::new(0));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rcu_umount::run_with_rcu_kicker_with_interval(
            Duration::from_millis(10),
            Some(Arc::clone(&panic_ticks)),
            || {
                std::thread::sleep(Duration::from_millis(25));
                panic!("simulated unwind");
            },
        )
    }));
    assert!(caught.is_err());
    let after_panic = panic_ticks.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(panic_ticks.load(Ordering::Relaxed), after_panic);
}

#[test]
fn removable_disk_absent_or_empty_handles_usb_unplug_and_hs_combo_sd_eject() {
    let base = std::env::temp_dir().join(format!(
        "mzd-boot-removable-disk-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    assert!(is_removable_disk_absent_or_empty_at(&base, "sdb"));

    let sda = base.join("sda");
    std::fs::create_dir_all(&sda).unwrap();
    std::fs::write(sda.join("size"), "15633408\n").unwrap();
    assert!(!is_removable_disk_absent_or_empty_at(&base, "sda"));

    std::fs::write(sda.join("size"), "0\n").unwrap();
    assert!(is_removable_disk_absent_or_empty_at(&base, "sda"));

    std::fs::remove_file(sda.join("size")).unwrap();
    assert!(is_removable_disk_absent_or_empty_at(&base, "sda"));

    #[cfg(target_os = "linux")]
    {
        assert!(sysfs::is_media_absent_open_errno(Some(2)));
        assert!(sysfs::is_media_absent_open_errno(Some(6)));
        assert!(sysfs::is_media_absent_open_errno(Some(19)));
        assert!(sysfs::is_media_absent_open_errno(Some(123)));
        assert!(!sysfs::is_media_absent_open_errno(Some(13)));
        assert!(!sysfs::is_media_absent_open_errno(Some(16)));
        assert!(!sysfs::is_media_absent_open_errno(None));
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(target_os = "linux")]
mod linux_runtime_tests {
    use super::super::super::{
        bench_stdin::BenchStdinGuard,
        linux_ffi::{
            self, fcntl, poll, tcgetattr, tcsetattr, write, PollFd, Termios, EBUSY_ERRNO, ECHO,
            ECHONL, F_GETFL, ICANON, ICRNL, IGNCR, INLCR, ISIG, IXON, MS_REMOUNT, O_NOFOLLOW,
            O_NONBLOCK, TCSANOW, VMIN, VTIME,
        },
        scratch_scanner::{probe_dir_rw_min_bytes, LiveScratchScanner},
        umount2_rcu_safe,
        usb_scanner::LiveUsbScanner,
        MNT_DETACH,
    };
    use crate::state::{MenuInput, ScratchIssue, ScratchMedia};
    use std::ffi::{c_char, c_int, c_void, CStr};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    #[test]
    fn linux_o_nofollow_rejects_symlinks_with_eloop() {
        use std::os::unix::fs::symlink;
        #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
        assert_eq!(O_NOFOLLOW, 0o100000);
        #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
        assert_eq!(O_NOFOLLOW, 0o400000);

        let dir = std::env::temp_dir().join(format!("mzd-menu-nofollow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real");
        let link = dir.join("link");
        std::fs::write(&real, b"ok").unwrap();
        symlink(&real, &link).unwrap();

        let err = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(&link)
            .expect_err("O_NOFOLLOW must reject symlink on ARM/Linux");
        assert_eq!(err.raw_os_error(), Some(40));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_scratch_probe_constants_and_rw_dir_check() {
        assert_eq!(MS_REMOUNT, 32);
        assert_eq!(EBUSY_ERRNO, 16);
        let dir = std::env::temp_dir().join(format!("mzd-menu-scratch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(probe_dir_rw_min_bytes(&dir, 4096));
        assert!(!probe_dir_rw_min_bytes(&dir, u64::MAX));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_live_usb_scanner_take_mount_dir_preserves_usb_dev() {
        let mut scanner =
            LiveUsbScanner::for_test_with_mounted(PathBuf::from("/run/mzd-boot/usb"), "/dev/sdb1");
        let taken = scanner
            .take_mount_dir_and_dev()
            .expect("must return both mount_dir and usb_dev");
        assert_eq!(taken.0, PathBuf::from("/run/mzd-boot/usb"));
        assert_eq!(taken.1, "/dev/sdb1");
        assert!(scanner.take_mount_dir_and_dev().is_none());
    }

    #[test]
    fn linux_bench_stdin_guard_nonblocking_decode_and_raii_restore() {
        unsafe extern "C" {
            fn pipe(fds: *mut c_int) -> c_int;
            fn close(fd: c_int) -> c_int;
        }

        assert_eq!(std::mem::size_of::<Termios>(), 60);

        let mut fds = [-1 as c_int; 2];
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
        let rfd = fds[0];
        let wfd = fds[1];

        let orig_flags = unsafe { fcntl(rfd, F_GETFL) };
        assert!(orig_flags >= 0);
        assert_eq!(orig_flags & O_NONBLOCK, 0);

        let mut events = Vec::new();
        {
            let mut guard = BenchStdinGuard::enter_fd(rfd);
            let during_flags = unsafe { fcntl(rfd, F_GETFL) };
            assert_ne!(during_flags & O_NONBLOCK, 0);

            let t0 = Instant::now();
            guard.poll(&mut events, t0);
            assert!(events.is_empty());
            assert!(!guard.is_eof());

            let payload = b"\x1b[Bj\r\nf\x1b";
            assert_eq!(
                unsafe { write(wfd, payload.as_ptr() as *const c_void, payload.len()) },
                payload.len() as isize
            );
            guard.poll(&mut events, t0);
            assert_eq!(
                events,
                vec![
                    MenuInput::RotateCw,
                    MenuInput::RotateCw,
                    MenuInput::OkPress,
                    MenuInput::Favorite,
                ]
            );
            events.clear();

            guard.poll(&mut events, t0 + Duration::from_millis(65));
            assert_eq!(events, vec![MenuInput::Back]);
            events.clear();

            assert_eq!(unsafe { close(wfd) }, 0);
            guard.poll(&mut events, t0 + Duration::from_millis(70));
            assert!(guard.is_eof());
            assert!(events.is_empty());
        }

        let restored_flags = unsafe { fcntl(rfd, F_GETFL) };
        assert_eq!(restored_flags, orig_flags);
        assert_eq!(unsafe { close(rfd) }, 0);
    }

    fn open_test_pty() -> (c_int, std::fs::File, Termios, c_int) {
        const O_RDWR: c_int = 2;
        const O_NOCTTY_VAL: c_int = 0o400;
        unsafe extern "C" {
            fn posix_openpt(flags: c_int) -> c_int;
            fn grantpt(fd: c_int) -> c_int;
            fn unlockpt(fd: c_int) -> c_int;
            fn ptsname(fd: c_int) -> *const c_char;
        }

        let master_fd = unsafe { posix_openpt(O_RDWR | O_NOCTTY_VAL) };
        assert!(master_fd >= 0, "posix_openpt failed");
        assert_eq!(unsafe { grantpt(master_fd) }, 0);
        assert_eq!(unsafe { unlockpt(master_fd) }, 0);
        let slave_name_ptr = unsafe { ptsname(master_fd) };
        assert!(!slave_name_ptr.is_null());
        let slave_name = unsafe { CStr::from_ptr(slave_name_ptr) }
            .to_str()
            .expect("valid UTF-8 ptsname");

        let slave_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NOCTTY_VAL)
            .open(slave_name)
            .expect("open PTY slave");
        let slave_fd = slave_file.as_raw_fd();

        let mut orig_tio = Termios::default();
        assert_eq!(unsafe { tcgetattr(slave_fd, &mut orig_tio) }, 0);
        orig_tio.c_iflag |= ICRNL | IXON;
        orig_tio.c_lflag |= ICANON | ECHO | ISIG;
        orig_tio.c_cc[VMIN] = 0;
        orig_tio.c_cc[VTIME] = 2;
        assert_eq!(unsafe { tcsetattr(slave_fd, TCSANOW, &orig_tio) }, 0);
        assert_eq!(unsafe { tcgetattr(slave_fd, &mut orig_tio) }, 0);
        let orig_flags = unsafe { fcntl(slave_fd, F_GETFL) };
        assert_eq!(orig_flags & O_NONBLOCK, 0);
        (master_fd, slave_file, orig_tio, orig_flags)
    }

    fn assert_bench_termios_raw(slave_fd: c_int, orig_tio: &Termios) {
        let mut raw_tio = Termios::default();
        assert_eq!(unsafe { tcgetattr(slave_fd, &mut raw_tio) }, 0);
        assert_eq!(raw_tio.c_iflag & (INLCR | IGNCR | ICRNL | IXON), 0);
        assert_eq!(raw_tio.c_lflag & (ICANON | ECHO | ECHONL | ISIG), 0);
        assert_eq!(raw_tio.c_oflag, orig_tio.c_oflag);
        assert_eq!(raw_tio.c_cc[VMIN], 1);
        assert_eq!(raw_tio.c_cc[VTIME], 0);
    }

    fn assert_termios_restored(slave_fd: c_int, orig_tio: &Termios, orig_flags: c_int) {
        let mut restored_tio = Termios::default();
        assert_eq!(unsafe { tcgetattr(slave_fd, &mut restored_tio) }, 0);
        assert_eq!(restored_tio.c_iflag, orig_tio.c_iflag);
        assert_eq!(restored_tio.c_lflag, orig_tio.c_lflag);
        assert_eq!(restored_tio.c_oflag, orig_tio.c_oflag);
        assert_eq!(restored_tio.c_cc[VMIN], orig_tio.c_cc[VMIN]);
        assert_eq!(restored_tio.c_cc[VTIME], orig_tio.c_cc[VTIME]);
        assert_eq!(unsafe { fcntl(slave_fd, F_GETFL) }, orig_flags);
    }

    #[test]
    fn linux_bench_stdin_guard_tty_disables_icrnl_dedups_crlf_and_restores_termios() {
        unsafe extern "C" {
            fn close(fd: c_int) -> c_int;
        }
        let (master_fd, slave_file, orig_tio, orig_flags) = open_test_pty();
        let slave_fd = slave_file.as_raw_fd();

        // Pre-stuff stale warm-kexec UART noise and wait until delivered into n_tty queue.
        let stale = b"q\x13\r";
        assert_eq!(
            unsafe { write(master_fd, stale.as_ptr() as *const c_void, stale.len()) },
            stale.len() as isize
        );
        let mut pfd = PollFd {
            fd: slave_fd,
            events: linux_ffi::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { poll(&mut pfd, 1, 500) }, 1);
        assert_ne!(pfd.revents & linux_ffi::POLLIN, 0);

        {
            let mut guard = BenchStdinGuard::enter_fd(slave_fd);
            assert!(guard.is_ready());
            assert_bench_termios_raw(slave_fd, &orig_tio);

            let mut events = Vec::new();
            let t0 = Instant::now();
            for tick in 0..3u64 {
                guard.poll(&mut events, t0 + Duration::from_millis(tick * 16));
                assert!(events.is_empty());
                assert!(!guard.is_eof());
            }

            let payload = b"\x13j\r\n";
            assert_eq!(
                unsafe { write(master_fd, payload.as_ptr() as *const c_void, payload.len()) },
                payload.len() as isize
            );
            let t1 = t0 + Duration::from_millis(60);
            for _ in 0..10 {
                guard.poll(&mut events, t1);
                if events.len() >= 2 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(5));
            guard.poll(&mut events, t1 + Duration::from_millis(5));
            assert_eq!(events, vec![MenuInput::RotateCw, MenuInput::OkPress]);
            assert!(!guard.is_eof());
        }

        assert_termios_restored(slave_fd, &orig_tio, orig_flags);
        drop(slave_file);
        assert_eq!(unsafe { close(master_fd) }, 0);
    }

    #[test]
    fn linux_bench_stdin_guard_bad_fd_fails_closed_not_ready() {
        let guard = BenchStdinGuard::enter_fd(-1);
        assert!(!guard.is_ready(), "invalid fd must never report ready");
        assert!(guard.is_eof(), "invalid fd must fail closed with eof=true");
    }

    #[test]
    fn linux_umount2_rcu_safe_preserves_errno_and_rejects_nul() {
        let nul_err = umount2_rcu_safe(Path::new("/tmp/mzd\0bad"), MNT_DETACH)
            .expect_err("interior NUL must fail");
        assert_eq!(nul_err.kind(), std::io::ErrorKind::InvalidInput);

        let missing = Path::new("/tmp/mzd-boot-nonexistent-mountpoint-rcu-test-999999");
        let err = umount2_rcu_safe(missing, MNT_DETACH)
            .expect_err("non-existent mountpoint must return error");
        let raw = err.raw_os_error().expect("must preserve raw OS errno");
        assert!(matches!(raw, 1 | 2 | 22), "unexpected errno {raw} ({err})");
    }

    #[test]
    fn live_scratch_scanner_reset_clears_cached_media_and_rejections() {
        let mut scanner = LiveScratchScanner::new();
        scanner.ready_dev = Some(("/dev/sdb1".to_string(), ScratchMedia::UsbDrive));
        scanner
            .rejected_devs
            .push(("/dev/sda1".to_string(), Some(ScratchIssue::ExfatSd)));
        scanner.busy_backoff.push((
            "/dev/sdc1".to_string(),
            Instant::now() + Duration::from_secs(2),
        ));
        scanner.last_issue = Some(ScratchIssue::ExfatSd);

        scanner.reset_on_leave_confirm_uninstall(|| {});
        assert!(scanner.ready_dev.is_none());
        assert!(scanner.rejected_devs.is_empty());
        assert!(scanner.busy_backoff.is_empty());
        assert!(scanner.last_issue.is_none());
    }
}
