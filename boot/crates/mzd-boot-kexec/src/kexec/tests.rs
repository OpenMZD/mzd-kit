// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::bundle::has_valid_initramfs_magic;
use super::live_usb::{inspect_and_verify_usb_dir, select_best_usb_in_pass, InspectedUsb};
use super::shim::ARM_SHIM_BODY_WORDS;
use super::*;
use crate::fdt::{read_chosen_bootargs, FDT_MAGIC};
use crate::sha256::Sha256;
use crate::zimage::ARM_ZIMAGE_MAGIC_LE;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("mzd-boot-kexec-{tag}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_zimage(len: usize) -> Vec<u8> {
    let mut z = vec![0x55u8; len];
    z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    z[0x2c..0x30].copy_from_slice(&(len as u32).to_le_bytes());
    z
}

fn minimal_dtb(bootargs: &str) -> Vec<u8> {
    let mut strings = Vec::new();
    strings.extend_from_slice(b"bootargs\0");
    let mut st = Vec::new();
    st.extend_from_slice(&1u32.to_be_bytes()); // BEGIN_NODE "/"
    st.extend_from_slice(&[0u8; 4]);
    st.extend_from_slice(&1u32.to_be_bytes()); // BEGIN_NODE "chosen"
    st.extend_from_slice(b"chosen\0\0");
    let mut ba = bootargs.as_bytes().to_vec();
    ba.push(0);
    st.extend_from_slice(&3u32.to_be_bytes()); // PROP
    st.extend_from_slice(&(ba.len() as u32).to_be_bytes());
    st.extend_from_slice(&0u32.to_be_bytes()); // nameoff = 0 ("bootargs")
    st.extend_from_slice(&ba);
    let pad = (4 - (ba.len() % 4)) % 4;
    st.resize(st.len() + pad, 0);
    st.extend_from_slice(&2u32.to_be_bytes()); // END_NODE chosen
    st.extend_from_slice(&2u32.to_be_bytes()); // END_NODE root
    st.extend_from_slice(&9u32.to_be_bytes()); // END

    let off_rsv = 48usize;
    let off_struct = off_rsv + 16;
    let off_strings = off_struct + st.len();
    let totalsize = (off_strings + strings.len() + 3) & !3;
    let mut out = Vec::with_capacity(totalsize);
    out.extend_from_slice(&FDT_MAGIC);
    out.extend_from_slice(&(totalsize as u32).to_be_bytes());
    out.extend_from_slice(&(off_struct as u32).to_be_bytes());
    out.extend_from_slice(&(off_strings as u32).to_be_bytes());
    out.extend_from_slice(&(off_rsv as u32).to_be_bytes());
    out.extend_from_slice(&17u32.to_be_bytes());
    out.extend_from_slice(&16u32.to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&(strings.len() as u32).to_be_bytes());
    out.extend_from_slice(&(st.len() as u32).to_be_bytes());
    out.resize(off_rsv, 0);
    out.extend_from_slice(&[0u8; 16]);
    out.extend_from_slice(&st);
    out.extend_from_slice(&strings);
    out.resize(totalsize, 0);
    out
}

fn write_sample_usb(dir: &Path) {
    fs::create_dir_all(dir.join("boot")).unwrap();
    let z = fake_zimage(4096);
    let d = minimal_dtb("console=ttymxc1,115200");
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&d);
    fs::write(dir.join("boot/zImage"), &z).unwrap();
    fs::write(dir.join("boot/cmu.dtb"), &d).unwrap();
    let manifest = format!(
        "schema = 1\nname = \"Test Live OS\"\nboard = \"mazda-gen1-imx6q\"\n\
         kernel = \"boot/zImage\"\ndtb = \"boot/cmu.dtb\"\n\
         [sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n\
         [safety]\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
    );
    fs::write(dir.join("cmu-boot.toml"), manifest).unwrap();
}

#[test]
fn shim_length_and_tail_words_match_verified_contract() {
    assert_eq!((ARM_SHIM_BODY_WORDS.len() + 3) * 4, ARM_SHIM_BYTES);
    let shim = build_arm_kexec_shim(DT_BOOT_MACH_TYPE, PHYS_LINUX_DTB, PHYS_LINUX_ZIMAGE);
    assert_eq!(
        u32::from_le_bytes(shim[1116..1120].try_into().unwrap()),
        DT_BOOT_MACH_TYPE
    );
    assert_eq!(
        u32::from_le_bytes(shim[1120..1124].try_into().unwrap()),
        PHYS_LINUX_DTB
    );
    assert_eq!(
        u32::from_le_bytes(shim[1124..1128].try_into().unwrap()),
        PHYS_LINUX_ZIMAGE
    );
}

#[test]
fn removable_usb_filter_rejects_internal_flash_devices() {
    for ok in ["sda", "sda1", "sdb2", "sdc10"] {
        assert!(is_removable_usb_block_name(ok), "{ok} should be accepted");
    }
    for bad in [
        "mmcblk0",
        "mmcblk0p1",
        "mmcblk0p2",
        "mtd0",
        "mtd2",
        "ubi0",
        "ffx00",
        "loop0",
        "zram0",
        "sd",
        "sd1",
        "../sda1",
    ] {
        assert!(!is_removable_usb_block_name(bad), "{bad} must be rejected");
    }
}

#[test]
fn live_usb_end_to_end_patches_loop_guard_and_executes_kexec_order() {
    let dir = temp_dir("e2e");
    write_sample_usb(&dir);
    let cmdline = dir.join("cmdline");
    fs::write(&cmdline, "console=ttymxc1,115200 direct_ibc=1\n").unwrap();
    let rev_gpio = dir.join("rev-val");
    fs::write(&rev_gpio, "0\n").unwrap(); // raw active-HIGH: 0 = Park

    let opts = LiveUsbOptions {
        usb_dir: Some(dir.clone()),
        cmdline_path: cmdline,
        stock_toob_path: dir.join("no-stock.bin"),
        reverse_gpio_path: Some(rev_gpio),
        reverse_active_low: Some(false),
        probe_evdev: false,
        ..LiveUsbOptions::default()
    };
    let mut transport = MockKexecTransport::default();
    let outcome = run_live_usb_override(&opts, &mut transport).expect("live usb ok");
    match outcome {
        LiveUsbOutcome::LiveUsbReady { plan, .. } => {
            assert_eq!(plan.entry_phys, PHYS_SHIM_PAGE);
            assert_eq!(plan.arg_phys, PHYS_LINUX_DTB);
            assert_eq!(plan.kernel_phys, PHYS_LINUX_ZIMAGE);
            let dtb_seg = plan.segments.iter().find(|s| s.name == "live-dtb").unwrap();
            let patched_ba = read_chosen_bootargs(&dtb_seg.data).unwrap().unwrap();
            assert!(patched_ba.contains("console=ttymxc1,115200"));
            assert!(patched_ba.contains(LIVE_USB_CMDLINE_GUARD));
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    assert_eq!(
        transport.calls,
        vec![
            "sync",
            "kexec_load",
            "sync",
            "prepare_emmc_user_area",
            "reboot_kexec"
        ]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn loop_guard_reverse_defer_tamper_and_boot_stock_priority() {
    let dir = temp_dir("guards");
    write_sample_usb(&dir);
    let cmdline = dir.join("cmdline");
    let rev_dir = dir.join("gpio_rev");
    fs::create_dir_all(&rev_dir).unwrap();
    let rev_val = rev_dir.join("value");
    fs::write(rev_dir.join("active_low"), "1\n").unwrap();
    fs::write(&rev_val, "0\n").unwrap(); // active_low=1 + value=0 => Reverse ENGAGED!

    // 1. Loop guard suppresses re-kexec when already running Live USB.
    fs::write(&cmdline, "console=ttymxc1,115200 mzd_boot.live_usb=1\n").unwrap();
    let mut transport = MockKexecTransport::default();
    let mut opts = LiveUsbOptions {
        usb_dir: Some(dir.clone()),
        cmdline_path: cmdline.clone(),
        stock_toob_path: dir.join("no-stock.bin"),
        reverse_gpio_path: Some(rev_val.clone()),
        probe_evdev: false,
        ..LiveUsbOptions::default()
    };
    assert!(matches!(
        run_live_usb_override(&opts, &mut transport).unwrap(),
        LiveUsbOutcome::AlreadyLiveUsb
    ));
    assert!(transport.calls.is_empty());

    // 2. Reverse engaged defers kexec cleanly (FMVSS 111).
    fs::write(&cmdline, "console=ttymxc1,115200\n").unwrap();
    assert!(matches!(
        run_live_usb_override(&opts, &mut transport).unwrap(),
        LiveUsbOutcome::DeferredOnReverse { .. }
    ));
    assert!(transport.calls.is_empty());

    // 3. Clear Reverse + tamper kernel -> fail closed!
    fs::write(&rev_val, "1\n").unwrap(); // active_low=1 + value=1 => Park
    fs::write(dir.join("boot/zImage"), fake_zimage(4097)).unwrap();
    assert!(matches!(
        run_live_usb_override(&opts, &mut transport),
        Err(KexecError::IntegrityMismatch(_))
    ));
    assert!(transport.calls.is_empty());

    // 4. boot-stock marker overrides even a tampered cmu-boot.toml!
    fs::write(dir.join("boot-stock"), b"").unwrap();
    assert!(matches!(
        run_live_usb_override(&opts, &mut transport).unwrap(),
        LiveUsbOutcome::EscapeWithoutStock { .. }
    ));

    // 5. Rejects segment overlap with lvds_fb0 carveout.
    let bad_seg = vec![KexecSegmentSpec {
        name: "overlap-fb0",
        phys_addr: PHYS_LVDS_FB0_START,
        mem_size: KEXEC_PAGE_SIZE,
        data: vec![0u8; 64],
    }];
    assert!(validate_kexec_segments(&bad_seg).is_err());

    opts.dry_run = true;
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unescapes_proc_mounts_octal_spaces() {
    assert_eq!(
        unescape_proc_mounts_field("/tmp/mnt/NO\\040NAME"),
        "/tmp/mnt/NO NAME"
    );
    assert_eq!(
        unescape_proc_mounts_field("/mnt/a\\011b\\134c"),
        "/mnt/a\tb\\c"
    );
}

#[test]
fn corrupt_active_low_fails_closed_and_ddr_bounds_enforced() {
    let dir = temp_dir("active-low");
    let gpio_dir = dir.join("Reverse");
    fs::create_dir_all(&gpio_dir).unwrap();
    let val = gpio_dir.join("value");
    fs::write(&val, "1\n").unwrap();
    fs::write(gpio_dir.join("active_low"), "garbage\n").unwrap();
    assert!(probe_reverse_engaged(Some(&val), None).is_err());

    // DDR3 bounds check rejects addresses below 0x1000_0000 or above 0x5000_0000.
    let low_seg = vec![KexecSegmentSpec {
        name: "too-low",
        phys_addr: 0x0800_0000,
        mem_size: KEXEC_PAGE_SIZE,
        data: vec![0u8; 64],
    }];
    assert!(validate_kexec_segments(&low_seg).is_err());
    let high_seg = vec![KexecSegmentSpec {
        name: "too-high",
        phys_addr: PHYS_DRAM_END,
        mem_size: KEXEC_PAGE_SIZE,
        data: vec![0u8; 64],
    }];
    assert!(validate_kexec_segments(&high_seg).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn multi_usb_boot_stock_preempts_live_usb_and_integrity_error() {
    let dir = temp_dir("multi-usb");
    let usb_a = dir.join("sda1");
    let usb_b = dir.join("sdb1");
    write_sample_usb(&usb_a);
    fs::create_dir_all(&usb_b).unwrap();
    fs::write(usb_b.join("boot-stock"), b"").unwrap();

    let pass = vec![
        ("/dev/sda1".to_string(), inspect_and_verify_usb_dir(&usb_a)),
        ("/dev/sdb1".to_string(), inspect_and_verify_usb_dir(&usb_b)),
    ];
    let (selected, err) = select_best_usb_in_pass(pass);
    assert!(err.is_none());
    assert!(matches!(
        selected,
        Some((ref dev, InspectedUsb::BootStockMarker)) if dev == "/dev/sdb1"
    ));

    // Even when sda1 fails SHA-256 verification, sdb1 boot-stock rescue stick still wins!
    fs::write(usb_a.join("boot/zImage"), fake_zimage(4097)).unwrap();
    let pass2 = vec![
        ("/dev/sda1".to_string(), inspect_and_verify_usb_dir(&usb_a)),
        ("/dev/sdb1".to_string(), inspect_and_verify_usb_dir(&usb_b)),
    ];
    let (selected2, err2) = select_best_usb_in_pass(pass2);
    assert!(err2.is_none());
    assert!(matches!(
        selected2,
        Some((ref dev, InspectedUsb::BootStockMarker)) if dev == "/dev/sdb1"
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verify_os_bundle_computes_mzd_boot_sha256_and_reads_optional_version() {
    let dir = temp_dir("verify-mb-sha");
    write_sample_usb(&dir);

    // Sample USB has no stage1_bin -> mzd_boot_payload_sha256 is None.
    let rep0 = verify_os_bundle(&dir).expect("verify sample without stage1_bin");
    assert!(rep0.mzd_boot_payload_sha256.is_none());
    assert!(rep0.mzd_boot_version.is_none());

    // Add valid MZD1 stage1_bin + stage2_overlay -> exact Stage 1 SHA-256 + MZD1 semver!
    let stage1_payload = vec![0xA5u8; 4096];
    let stage1_bin = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(1, 2, 3, 1, &stage1_payload);
    let mut stage2_ov = vec![0x1f, 0x8b, 0x08, 0x00];
    stage2_ov.extend_from_slice(b"synthetic-stage2-overlay-gz");
    fs::write(dir.join("boot/mzd-stage1.bin"), &stage1_bin).unwrap();
    fs::write(dir.join("boot/stage2-overlay.cpio.gz"), &stage2_ov).unwrap();
    let s1_sha = Sha256::hash_bytes(&stage1_bin);
    let s2_sha = Sha256::hash_bytes(&stage2_ov);

    let updated = format!(
        "schema = 1\n\
         name = \"MyOS\"\n\
         version = \"1.0\"\n\
         mzd_boot_version = \"0.5.0\"\n\
         board = \"mazda-gen1-cmu\"\n\
         kernel = \"{}\"\n\
         dtb = \"{}\"\n\
         stage1_bin = \"boot/mzd-stage1.bin\"\n\
         stage2_overlay = \"boot/stage2-overlay.cpio.gz\"\n\
         \n\
         [sha256]\n\
         kernel = \"{}\"\n\
         dtb = \"{}\"\n\
         stage1_bin = \"{s1_sha}\"\n\
         stage2_overlay = \"{s2_sha}\"\n",
        rep0.kernel_path.display(),
        rep0.dtb_path.display(),
        rep0.kernel_sha256,
        rep0.dtb_sha256,
    );
    fs::write(dir.join("cmu-boot.toml"), &updated).unwrap();

    let rep1 = verify_os_bundle(&dir).expect("verify sample with two-stage artifacts");
    assert_eq!(
        rep1.mzd_boot_payload_sha256.as_deref(),
        Some(s1_sha.to_hex().as_str())
    );
    // MZD1 semver takes precedence over manifest mzd_boot_version.
    assert_eq!(rep1.mzd_boot_version.as_deref(), Some("1.2.3"));

    // Sidecar fallback `mzd-boot-version` file works when stage1_bin & TOML omit version (and rejects symlinks).
    let no_stage1 = format!(
        "schema = 1\n\
         name = \"MyOS\"\n\
         version = \"1.0\"\n\
         board = \"mazda-gen1-cmu\"\n\
         kernel = \"{}\"\n\
         dtb = \"{}\"\n\
         \n\
         [sha256]\n\
         kernel = \"{}\"\n\
         dtb = \"{}\"\n",
        rep0.kernel_path.display(),
        rep0.dtb_path.display(),
        rep0.kernel_sha256,
        rep0.dtb_sha256,
    );
    fs::write(dir.join("cmu-boot.toml"), &no_stage1).unwrap();
    fs::write(dir.join("mzd-boot-version"), "0.6.0\n").unwrap();
    let rep2 = verify_os_bundle(&dir).expect("verify with sidecar mzd-boot-version");
    assert!(rep2.mzd_boot_payload_sha256.is_none());
    assert_eq!(rep2.mzd_boot_version.as_deref(), Some("0.6.0"));

    #[cfg(unix)]
    {
        fs::remove_file(dir.join("mzd-boot-version")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", dir.join("mzd-boot-version")).unwrap();
        let rep3 = verify_os_bundle(&dir).expect("symlink sidecar ignored safely");
        assert!(rep3.mzd_boot_version.is_none());
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn initramfs_magic_accepts_lz4_legacy_only_when_modern_allowed() {
    let lz4_legacy = [0x02u8, 0x21, 0x4c, 0x18, 0x04, 0x00, 0x00, 0x00];
    let zstd = [0x28u8, 0xb5, 0x2f, 0xfd, 0x20, 0x00];
    let gzip = [0x1fu8, 0x8b, 0x08, 0x00];
    let lz4_standard_frame = [0x04u8, 0x22, 0x4d, 0x18, 0x64, 0x40];

    assert!(has_valid_initramfs_magic(&lz4_legacy, true));
    assert!(has_valid_initramfs_magic(&zstd, true));
    assert!(has_valid_initramfs_magic(&gzip, true));
    // Stock 3.0.35 stage2_overlay rejects modern zstd & lz4-legacy
    assert!(!has_valid_initramfs_magic(&lz4_legacy, false));
    assert!(!has_valid_initramfs_magic(&zstd, false));
    assert!(has_valid_initramfs_magic(&gzip, false));
    // Linux CONFIG_RD_LZ4 requires legacy framing (`lz4 -l`), never standard frame magic
    assert!(!has_valid_initramfs_magic(&lz4_standard_frame, true));
}

#[test]
fn verify_os_bundle_cancellable_honors_cancel_flag_and_matches_standard_verify() {
    let dir = temp_dir("verify-cancel");
    let _ = fs::remove_dir_all(&dir);
    write_sample_usb(&dir);

    let never_cancel = AtomicBool::new(false);
    let rep_std = verify_os_bundle(&dir).expect("standard verify");
    let rep_can = verify_os_bundle_cancellable(&dir, &never_cancel).expect("uncancelled verify");
    assert_eq!(rep_std, rep_can);

    let cancelled = AtomicBool::new(true);
    let err = verify_os_bundle_cancellable(&dir, &cancelled)
        .expect_err("cancelled verify must abort immediately");
    assert_eq!(err, KexecError::Cancelled);

    let _ = fs::remove_dir_all(&dir);
}
