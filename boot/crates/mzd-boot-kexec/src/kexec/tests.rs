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

#[derive(Debug, Default)]
struct MockKexecTransport {
    calls: Vec<String>,
    last_entry: Option<u32>,
    last_segments: Vec<(String, u32, usize, usize)>,
}

impl KexecTransport for MockKexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError> {
        self.calls.push("kexec_load".to_string());
        self.last_entry = Some(plan.entry_phys);
        self.last_segments = plan
            .segments
            .iter()
            .map(|s| (s.name.to_string(), s.phys_addr, s.data.len(), s.mem_size))
            .collect();
        Ok(())
    }

    fn sync_fs(&mut self) {
        self.calls.push("sync".to_string());
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        self.calls.push("prepare_emmc_user_area".to_string());
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        self.calls.push("reboot_kexec".to_string());
        Ok(())
    }
}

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

fn write_sample_mzd(out: &Path, tamper_kernel: bool) {
    let z = fake_zimage(4096);
    let d = minimal_dtb("console=ttymxc1,115200");
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&d);
    let manifest = format!(
        "schema = 2\nname = \"Test Live OS\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\
         [safety]\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
    );
    let stored_z = if tamper_kernel { fake_zimage(4097) } else { z };
    write_test_zip(
        out,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes(), 0o100_644),
            ("manifest.toml", manifest.as_bytes(), 0o100_644),
            ("os/zImage", &stored_z, 0o100_644),
            ("os/board.dtb", &d, 0o100_644),
        ],
    );
}

fn write_sample_usb(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    write_sample_mzd(&dir.join("test-live-os.mzd"), false);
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
    write_sample_mzd(&dir.join("test-live-os.mzd"), true);
    assert!(matches!(
        run_live_usb_override(&opts, &mut transport),
        Err(KexecError::IntegrityMismatch(_))
    ));
    assert!(transport.calls.is_empty());

    // 4. boot-stock marker overrides even a tampered .mzd bundle!
    fs::write(dir.join("boot-stock"), b"").unwrap();
    assert!(matches!(
        run_live_usb_override(&opts, &mut transport).unwrap(),
        LiveUsbOutcome::EscapeWithoutStock { .. }
    ));

    // 5. Direct --bundle <FILE.mzd> mode boots cleanly without scanning usb_dir.
    let direct_mzd = dir.join("direct.mzd");
    write_sample_mzd(&direct_mzd, false);
    let direct_opts = LiveUsbOptions {
        bundle: Some(direct_mzd),
        cmdline_path: cmdline,
        stock_toob_path: dir.join("no-stock.bin"),
        reverse_gpio_path: Some(rev_val),
        probe_evdev: false,
        dry_run: true,
        ..LiveUsbOptions::default()
    };
    assert!(matches!(
        run_live_usb_override(&direct_opts, &mut transport).unwrap(),
        LiveUsbOutcome::LiveUsbReady { .. }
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
    write_sample_mzd(&usb_a.join("test-live-os.mzd"), true);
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
fn verify_mzd_bundle_computes_mzd_boot_sha256_and_reads_semver_and_cancel() {
    let dir = temp_dir("verify-mb-sha");
    let mzd0 = dir.join("base.mzd");
    write_sample_mzd(&mzd0, false);

    // Sample .mzd has no boot/loader.bin -> mzd_boot_payload_sha256 is None.
    let rep0 = verify_mzd_bundle(&mzd0).expect("verify sample without boot/loader.bin");
    assert!(rep0.mzd_boot_payload_sha256.is_none());
    assert!(rep0.mzd_boot_version.is_none());

    // Cancellable variant matches standard verify and aborts immediately when cancel=true.
    let never_cancel = AtomicBool::new(false);
    let rep_can = verify_mzd_bundle_cancellable(&mzd0, &never_cancel).expect("uncancelled verify");
    assert_eq!(rep0, rep_can);
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        verify_mzd_bundle_cancellable(&mzd0, &cancelled).unwrap_err(),
        KexecError::Cancelled
    );

    // Add valid MZD1 boot/loader.bin + boot/recovery.cpio.gz -> exact loader SHA-256 + MZD1 semver!
    let zimage = fake_zimage(4096);
    let dtb = minimal_dtb("console=ttymxc1,115200");
    let stage1_payload = vec![0xA5u8; 4096];
    let stage1_bin = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(1, 2, 3, 2, &stage1_payload);
    let mut stage2_ov = vec![0x1f, 0x8b, 0x08, 0x00];
    stage2_ov.extend_from_slice(b"synthetic-stage2-overlay-gz");
    let k_sha = Sha256::hash_bytes(&zimage);
    let d_sha = Sha256::hash_bytes(&dtb);
    let s1_sha = Sha256::hash_bytes(&stage1_bin);
    let s2_sha = Sha256::hash_bytes(&stage2_ov);

    let updated = format!(
        "schema = 2\n\
         name = \"MyOS\"\n\
         version = \"1.0\"\n\
         mzd_boot_version = \"0.5.0\"\n\
         board = \"mazda-gen1-imx6q\"\n\
         \n\
         [files]\n\
         \"os/zImage\" = \"{k_sha}\"\n\
         \"os/board.dtb\" = \"{d_sha}\"\n\
         \"boot/loader.bin\" = \"{s1_sha}\"\n\
         \"boot/recovery.cpio.gz\" = \"{s2_sha}\"\n"
    );
    let mzd1 = dir.join("with-boot.mzd");
    write_test_zip(
        &mzd1,
        &[
            ("manifest.toml", updated.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
            ("boot/loader.bin", &stage1_bin, 0o100_644),
            ("boot/recovery.cpio.gz", &stage2_ov, 0o100_644),
        ],
    );

    let rep1 = verify_mzd_bundle(&mzd1).expect("verify sample with boot/loader.bin");
    assert_eq!(
        rep1.mzd_boot_payload_sha256.as_deref(),
        Some(s1_sha.to_hex().as_str())
    );
    // MZD1 semver takes precedence over manifest mzd_boot_version.
    assert_eq!(rep1.mzd_boot_version.as_deref(), Some("1.2.3"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn discover_mzd_bundles_skips_dotfiles_symlinks_dirs_sorts_and_caps() {
    let dir = temp_dir("discover-mzd");
    // macOS AppleDouble & hidden dotfiles must be skipped.
    fs::write(dir.join("._greenlight.mzd"), b"appledouble").unwrap();
    fs::write(dir.join(".hidden.mzd"), b"hidden").unwrap();
    // Non-.mzd files and .mzd directories must be skipped.
    fs::write(dir.join("README.txt"), b"hi").unwrap();
    fs::create_dir(dir.join("dir-named.mzd")).unwrap();
    // Real regular .mzd files (mixed case, unsorted creation order).
    for i in (0..20).rev() {
        let ext = if i % 2 == 0 { "mzd" } else { "MZD" };
        fs::write(dir.join(format!("os-{i:02}.{ext}")), b"placeholder").unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("os-00.mzd"), dir.join("00-symlink.mzd")).unwrap();

    let found = discover_mzd_bundles_in_dir(&dir).expect("discover_mzd_bundles_in_dir");
    assert_eq!(found.len(), MAX_DISCOVERED_MZD_BUNDLES);
    let names: Vec<&str> = found
        .iter()
        .map(|p| p.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(names[0], "os-00.mzd");
    assert_eq!(names[1], "os-01.MZD");
    assert_eq!(names[15], "os-15.MZD");
    assert!(!names.iter().any(|n| n.starts_with('.')));
    assert!(!names.contains(&"00-symlink.mzd"));
    assert!(!names.contains(&"dir-named.mzd"));

    #[cfg(unix)]
    {
        let link_dir = dir.join("symdir");
        std::os::unix::fs::symlink(&dir, &link_dir).unwrap();
        assert!(discover_mzd_bundles_in_dir(&link_dir).is_err());
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn with_entry_reader_streams_and_enforces_size_caps() {
    let dir = temp_dir("with-entry-reader");
    let mzd = dir.join("stream.mzd");
    write_sample_mzd(&mzd, false);

    let mut reader = MzdBundleReader::open(&mzd).unwrap();
    let (streamed, declared) = reader
        .with_entry_reader("os/zImage", 8192, |r, sz| -> Result<_, KexecError> {
            assert_eq!(
                r.read(&mut []).map_err(|e| KexecError::Io(e.to_string()))?,
                0
            );
            let mut prefix = [0u8; 64];
            r.read_exact(&mut prefix)
                .map_err(|e| KexecError::Io(e.to_string()))?;
            // Zero-length read mid-stream must honor std::io::Read and not trigger UnexpectedEof.
            assert_eq!(
                r.read(&mut []).map_err(|e| KexecError::Io(e.to_string()))?,
                0
            );
            let mut out = prefix.to_vec();
            r.read_to_end(&mut out)
                .map_err(|e| KexecError::Io(e.to_string()))?;
            Ok((out, sz))
        })
        .expect("streaming entry read");
    assert_eq!(declared, 4096);
    assert_eq!(streamed.len(), 4096);

    // Declared size > max_bytes fails closed before invoking closure.
    let too_small: Result<(), KexecError> =
        reader.with_entry_reader("os/zImage", 1024, |_, _| Ok(()));
    assert!(too_small.unwrap_err().to_string().contains("exceeds cap"));

    // Missing entry fails closed.
    let missing: Result<(), KexecError> =
        reader.with_entry_reader("os/nope.bin", 1024, |_, _| Ok(()));
    assert!(missing.is_err());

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

fn write_test_zip(out: &Path, entries: &[(&str, &[u8], u32)]) {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    let f = fs::File::create(out).unwrap();
    let mut zw = ZipWriter::new(f);
    for &(name, data, mode) in entries {
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .unix_permissions(mode);
        zw.start_file(name, opts).unwrap();
        zw.write_all(data).unwrap();
    }
    zw.finish().unwrap();
}

#[test]
fn verifies_mzd_bundle_zip_and_rejects_tampering() {
    let dir = temp_dir("mzd-bundle-verify");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    assert!(is_mzd_bundle_path(Path::new("/usb/greenlight-2.0.0.mzd")));
    assert!(is_mzd_bundle_path(Path::new("/usb/GREENLIGHT.MZD")));
    assert!(!is_mzd_bundle_path(Path::new("/usb/greenlight.zip")));

    let zimage = fake_zimage(4096);
    let dtb = minimal_dtb("console=ttymxc1,115200");
    let initramfs = b"07070100000000000081A40000000000000000000000010000000000000000000000000000000000000000000000000000000B00000000TRAILER!!!\0\0\0\0".to_vec();
    let recovery = [
        0x1fu8, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x03, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    let early_init = [
        0x02u8, 0x21, 0x4c, 0x18, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    let loader = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(2, 1, 0, 2, &[0xEA; 64]);

    let manifest_toml = format!(
        "schema = 2\nid = \"demo\"\nname = \"Demo OS\"\nversion = \"1.2.3\"\n\
         board = \"mazda-gen1-imx6q\"\ninstall_tips = [\"Tip one\", \"Tip two\"]\n\n\
         [files]\n\"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n\
         \"os/initramfs.cpio\" = \"{}\"\n\"boot/loader.bin\" = \"{}\"\n\
         \"boot/recovery.cpio.gz\" = \"{}\"\n\"boot/early-init.cpio.lz4\" = \"{}\"\n",
        Sha256::hash_bytes(&zimage).to_hex(),
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(&initramfs).to_hex(),
        Sha256::hash_bytes(&loader).to_hex(),
        Sha256::hash_bytes(&recovery).to_hex(),
        Sha256::hash_bytes(&early_init).to_hex(),
    );

    let ok_path = dir.join("demo-1.2.3.mzd");
    write_test_zip(
        &ok_path,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes(), 0o100_644),
            ("manifest.toml", manifest_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
            ("os/initramfs.cpio", &initramfs, 0o100_644),
            ("boot/loader.bin", &loader, 0o100_644),
            ("boot/recovery.cpio.gz", &recovery, 0o100_644),
            ("boot/early-init.cpio.lz4", &early_init, 0o100_644),
        ],
    );

    let peek = read_mzd_bundle_manifest(&ok_path).expect("fast manifest peek");
    assert_eq!(peek.display_name(), "Demo OS 1.2.3");
    assert_eq!(peek.install_tips, vec!["Tip one", "Tip two"]);

    let rep = verify_mzd_bundle(&ok_path).expect("verify valid .mzd bundle");
    assert_eq!(rep.schema, 2);
    assert_eq!(rep.display_name, "Demo OS 1.2.3");
    assert_eq!(rep.stage1_version.as_deref(), Some("2.1.0"));
    assert_eq!(rep.install_tips, vec!["Tip one", "Tip two"]);
    assert!(rep.initramfs_install_error.is_none());

    // Single-pass verify_and_retain returns exact verified buffers only when requested.
    let never_cancel = AtomicBool::new(false);
    let mut reader = MzdBundleReader::open(&ok_path).unwrap();
    let (rep_ret, retained) = reader
        .verify_and_retain(true, true, &never_cancel)
        .expect("verify_and_retain(true, true)");
    assert_eq!(rep_ret, rep);
    assert_eq!(retained.dtb.as_deref(), Some(dtb.as_slice()));
    assert_eq!(retained.initramfs.as_deref(), Some(initramfs.as_slice()));
    assert_eq!(
        retained.stage2_overlay.as_deref(),
        Some(recovery.as_slice())
    );
    assert_eq!(
        retained.slot_initramfs.as_deref(),
        Some(early_init.as_slice())
    );
    let (_, empty_ret) = reader
        .verify_and_retain(false, false, &never_cancel)
        .expect("verify_and_retain(false, false)");
    assert_eq!(empty_ret, RetainedBundlePayloads::default());

    // Unlisted extra file inside ZIP fails closed.
    let smuggled = dir.join("smuggled.mzd");
    write_test_zip(
        &smuggled,
        &[
            ("manifest.toml", manifest_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
            ("os/initramfs.cpio", &initramfs, 0o100_644),
            ("boot/loader.bin", &loader, 0o100_644),
            ("boot/recovery.cpio.gz", &recovery, 0o100_644),
            ("boot/early-init.cpio.lz4", &early_init, 0o100_644),
            ("os/unlisted.bin", b"sneaky", 0o100_644),
        ],
    );
    assert!(verify_mzd_bundle(&smuggled)
        .unwrap_err()
        .to_string()
        .contains("unlisted"));

    let mut bad_z = zimage.clone();
    bad_z[100] ^= 0xFF;
    let tampered = dir.join("tampered.mzd");
    write_test_zip(
        &tampered,
        &[
            ("manifest.toml", manifest_toml.as_bytes(), 0o100_644),
            ("os/zImage", &bad_z, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
            ("os/initramfs.cpio", &initramfs, 0o100_644),
            ("boot/loader.bin", &loader, 0o100_644),
            ("boot/recovery.cpio.gz", &recovery, 0o100_644),
            ("boot/early-init.cpio.lz4", &early_init, 0o100_644),
        ],
    );
    assert!(matches!(
        verify_mzd_bundle(&tampered),
        Err(KexecError::IntegrityMismatch(_))
    ));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_mzd_bundle_zip_symlinks_traversal_and_missing_manifest() {
    let dir = temp_dir("mzd-bundle-reject");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let sym_zip = dir.join("symlink.mzd");
    {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};

        let f = fs::File::create(&sym_zip).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zw.start_file("manifest.toml", opts).unwrap();
        zw.write_all(b"schema = 2\n").unwrap();
        zw.add_symlink("os/evil-link", "/etc/passwd", opts).unwrap();
        zw.finish().unwrap();
    }
    let sym_err = verify_mzd_bundle(&sym_zip).unwrap_err().to_string();
    assert!(sym_err.contains("symlink"), "got: {sym_err}");

    let trav_zip = dir.join("traversal.mzd");
    write_test_zip(
        &trav_zip,
        &[
            ("manifest.toml", b"schema = 2\n", 0o100_644),
            ("../escape.bin", b"nope", 0o100_644),
        ],
    );
    assert!(verify_mzd_bundle(&trav_zip).is_err());

    let no_manifest = dir.join("no-manifest.mzd");
    write_test_zip(&no_manifest, &[("README.txt", b"hi\n", 0o100_644)]);
    assert!(verify_mzd_bundle(&no_manifest)
        .unwrap_err()
        .to_string()
        .contains("manifest.toml"));

    // Root slash, unlisted, and compressed directory entries MUST fail closed.
    for bad_dir in ["/", "evil/"] {
        let dir_zip = dir.join(format!("dir-{}.mzd", bad_dir.len()));
        let f = fs::File::create(&dir_zip).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zw.add_directory(bad_dir, opts).unwrap();
        zw.start_file("manifest.toml", opts).unwrap();
        std::io::Write::write_all(&mut zw, b"schema = 2\n").unwrap();
        zw.finish().unwrap();
        assert!(
            verify_mzd_bundle(&dir_zip).is_err(),
            "expected ZIP dir `{bad_dir}` rejected"
        );
    }

    let zimage = fake_zimage(4096);
    let dtb = minimal_dtb("console=ttymxc1,115200");
    let manifest_toml = format!(
        "schema = 2\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\n[files]\n\
         \"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n",
        Sha256::hash_bytes(&zimage).to_hex(),
        Sha256::hash_bytes(&dtb).to_hex(),
    );

    let deflated_dir = dir.join("deflated-dir.mzd");
    {
        let f = fs::File::create(&deflated_dir).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zw.add_directory("os/", opts).unwrap();
        zw.start_file("manifest.toml", opts).unwrap();
        std::io::Write::write_all(&mut zw, manifest_toml.as_bytes()).unwrap();
        zw.finish().unwrap();
    }
    assert!(verify_mzd_bundle(&deflated_dir).is_err());

    // Non-UTF-8 and oversized (> 4 KiB) README.txt fail closed in open().
    let bad_readme = dir.join("bad-readme.mzd");
    write_test_zip(
        &bad_readme,
        &[
            ("README.txt", &[0xff, 0xfe, 0x00], 0o100_644),
            ("manifest.toml", manifest_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
        ],
    );
    assert!(verify_mzd_bundle(&bad_readme)
        .unwrap_err()
        .to_string()
        .contains("UTF-8"));

    let huge_readme = dir.join("huge-readme.mzd");
    write_test_zip(
        &huge_readme,
        &[
            ("README.txt", &vec![b'A'; 5000], 0o100_644),
            ("manifest.toml", manifest_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
        ],
    );
    assert!(verify_mzd_bundle(&huge_readme).is_err());

    // Prepended polyglot prefix (archive.offset() != 0) fails closed.
    let valid_path = dir.join("valid.mzd");
    write_test_zip(
        &valid_path,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes(), 0o100_644),
            ("manifest.toml", manifest_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
        ],
    );
    let mut poly = b"#!/bin/sh\n".to_vec();
    poly.extend_from_slice(&fs::read(&valid_path).unwrap());
    let poly_path = dir.join("polyglot.mzd");
    fs::write(&poly_path, &poly).unwrap();
    assert!(verify_mzd_bundle(&poly_path)
        .unwrap_err()
        .to_string()
        .contains("offset"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verifies_mzd_bundle_on_128kib_stack_and_rejects_missing_declared_entry() {
    let dir = temp_dir("mzd-bundle-stack-and-missing");
    let zimage = fake_zimage(4096);
    let dtb = minimal_dtb("console=ttymxc1,115200");
    let newc = b"07070100000000000081A40000000000000000000000010000000000000000000000000000000000000000000000000000000B00000000TRAILER!!!\0\0\0\0";
    let manifest_toml = format!(
        "schema = 2\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\n[files]\n\
         \"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n\"os/initramfs.cpio\" = \"{}\"\n",
        Sha256::hash_bytes(&zimage).to_hex(),
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(newc).to_hex(),
    );

    // P1 regression: Deflated + Stored verification succeeds on a strict 128 KiB thread stack.
    let stack_mzd = dir.join("stack-128k.mzd");
    {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};

        let mut zw = ZipWriter::new(fs::File::create(&stack_mzd).unwrap());
        let defl = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zw.start_file("README.txt", defl).unwrap();
        zw.write_all(BUNDLE_README_TEXT.as_bytes()).unwrap();
        zw.start_file("manifest.toml", defl).unwrap();
        zw.write_all(manifest_toml.as_bytes()).unwrap();
        zw.start_file("os/zImage", stored).unwrap();
        zw.write_all(&zimage).unwrap();
        zw.start_file("os/board.dtb", defl).unwrap();
        zw.write_all(&dtb).unwrap();
        zw.start_file("os/initramfs.cpio", defl).unwrap();
        zw.write_all(newc).unwrap();
        zw.finish().unwrap();
    }
    let stack_path = stack_mzd.clone();
    std::thread::Builder::new()
        .name("mzd-128k-stack".to_string())
        .stack_size(128 * 1024)
        .spawn(move || verify_mzd_bundle(&stack_path))
        .unwrap()
        .join()
        .unwrap()
        .expect("verify_mzd_bundle must fit cleanly inside 128 KiB stack");

    // P2 regression: MzdBundleReader::open / read_mzd_bundle_manifest fail closed if declared [files] entry is missing.
    let missing_entry = dir.join("missing-dtb.mzd");
    write_test_zip(
        &missing_entry,
        &[
            ("manifest.toml", manifest_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/initramfs.cpio", newc, 0o100_644),
        ],
    );
    let err = read_mzd_bundle_manifest(&missing_entry)
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing declared entry"), "got: {err}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_schema_v2_cpio_extension_magic_mismatches() {
    let dir = temp_dir("mzd-bundle-v2-magic");
    let zimage = fake_zimage(4096);
    let dtb = minimal_dtb("console=ttymxc1,115200");
    let newc = b"07070100000000000081A40000000000000000000000010000000000000000000000000000000000000000000000000000000B00000000TRAILER!!!\0\0\0\0";
    let gz = [
        0x1fu8, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x03, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ];
    let loader = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(2, 1, 0, 2, &[0xEA; 64]);

    let bad_ir_toml = format!(
        "schema = 2\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\n[files]\n\
         \"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n\"os/initramfs.cpio.zst\" = \"{}\"\n",
        Sha256::hash_bytes(&zimage).to_hex(),
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(newc).to_hex(),
    );
    let bad_ir = dir.join("bad-ir-ext.mzd");
    write_test_zip(
        &bad_ir,
        &[
            ("manifest.toml", bad_ir_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
            ("os/initramfs.cpio.zst", newc, 0o100_644),
        ],
    );
    assert!(verify_mzd_bundle(&bad_ir)
        .unwrap_err()
        .to_string()
        .contains("does not match declared extension"));

    let bad_rec_toml = format!(
        "schema = 2\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\n[files]\n\
         \"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n\
         \"boot/loader.bin\" = \"{}\"\n\"boot/recovery.cpio.gz\" = \"{}\"\n",
        Sha256::hash_bytes(&zimage).to_hex(),
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(&loader).to_hex(),
        Sha256::hash_bytes(newc).to_hex(),
    );
    let bad_rec = dir.join("bad-rec-ext.mzd");
    write_test_zip(
        &bad_rec,
        &[
            ("manifest.toml", bad_rec_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
            ("boot/loader.bin", &loader, 0o100_644),
            ("boot/recovery.cpio.gz", newc, 0o100_644),
        ],
    );
    assert!(verify_mzd_bundle(&bad_rec)
        .unwrap_err()
        .to_string()
        .contains("does not match declared extension"));

    let bad_ei_toml = format!(
        "schema = 2\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\n[files]\n\
         \"os/zImage\" = \"{}\"\n\"os/board.dtb\" = \"{}\"\n\"boot/early-init.cpio.lz4\" = \"{}\"\n",
        Sha256::hash_bytes(&zimage).to_hex(),
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(&gz).to_hex(),
    );
    let bad_ei = dir.join("bad-ei-ext.mzd");
    write_test_zip(
        &bad_ei,
        &[
            ("manifest.toml", bad_ei_toml.as_bytes(), 0o100_644),
            ("os/zImage", &zimage, 0o100_644),
            ("os/board.dtb", &dtb, 0o100_644),
            ("boot/early-init.cpio.lz4", &gz, 0o100_644),
        ],
    );
    assert!(verify_mzd_bundle(&bad_ei)
        .unwrap_err()
        .to_string()
        .contains("does not match declared extension"));

    let _ = fs::remove_dir_all(&dir);
}
