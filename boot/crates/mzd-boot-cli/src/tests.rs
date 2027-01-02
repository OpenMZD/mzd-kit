// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for `mzd-boot` CLI subcommands.

#![forbid(unsafe_code)]

use crate::bundle_kexec::run_verify_bundle;
use crate::{run, EXIT_DEFERRED_ON_REVERSE};
use mzd_boot_kexec::fdt::FDT_MAGIC;
use mzd_boot_kexec::kexec::BUNDLE_README_TEXT;
use mzd_boot_kexec::sha256::Sha256;
use mzd_boot_kexec::zimage::ARM_ZIMAGE_MAGIC_LE;
use mzd_boot_layout::mzb1::{crc32_ieee, Mzb1ControlBlock, Mzb1NextAction};
use mzd_boot_layout::mzb1_io::write_mzb1_atomic_to_boot1;
use mzd_boot_layout::os_meta::{save_os_meta_atomic, DefaultOs, OsMeta};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_string()).collect()
}

fn mktemp(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!("mzd-boot-cli-{tag}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn minimal_zimage(fill: u8) -> Vec<u8> {
    let mut z = vec![fill; 4096];
    z[0x24..0x28].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    z[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    let zlen = z.len() as u32;
    z[0x2c..0x30].copy_from_slice(&zlen.to_le_bytes());
    z
}

fn minimal_dtb() -> Vec<u8> {
    let strings = b"bootargs\0";
    let mut st = Vec::new();
    st.extend_from_slice(&1u32.to_be_bytes());
    st.extend_from_slice(&[0u8; 4]);
    st.extend_from_slice(&1u32.to_be_bytes());
    st.extend_from_slice(b"chosen\0\0");
    let ba = b"console=ttymxc1,115200\0";
    st.extend_from_slice(&3u32.to_be_bytes());
    st.extend_from_slice(&(ba.len() as u32).to_be_bytes());
    st.extend_from_slice(&0u32.to_be_bytes());
    st.extend_from_slice(ba);
    st.resize(st.len() + (4 - (ba.len() % 4)) % 4, 0);
    st.extend_from_slice(&2u32.to_be_bytes());
    st.extend_from_slice(&2u32.to_be_bytes());
    st.extend_from_slice(&9u32.to_be_bytes());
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
    out.extend_from_slice(strings);
    out.resize(totalsize, 0);
    out
}

fn write_stored_zip(out: &Path, entries: &[(&str, &[u8])]) {
    let mut zip = Vec::new();
    let mut cd = Vec::new();
    for (name, data) in entries {
        let off = zip.len() as u32;
        let crc = crc32_ieee(data);
        let nb = name.as_bytes();
        let len = data.len() as u32;
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&len.to_le_bytes());
        zip.extend_from_slice(&len.to_le_bytes());
        zip.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(nb);
        zip.extend_from_slice(data);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&((0o100_644u32) << 16).to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_off = zip.len() as u32;
    let cd_len = cd.len() as u32;
    let n = entries.len() as u16;
    zip.extend_from_slice(&cd);
    zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&n.to_le_bytes());
    zip.extend_from_slice(&n.to_le_bytes());
    zip.extend_from_slice(&cd_len.to_le_bytes());
    zip.extend_from_slice(&cd_off.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    fs::write(out, &zip).unwrap();
}

#[test]
fn cli_plan_succeeds_for_na_4a_eu_and_json() {
    for region in ["na", "4a", "eu"] {
        let res = run(&s(&["mzd-boot", "plan", "--region", region])).expect("plan ok");
        assert!(res.output.contains("DRY-RUN PLAN"));
        assert!(res.output.contains("BIT-IDENTICAL"));

        let jres = run(&s(&["mzd-boot", "plan", "--region", region, "--json"])).expect("json ok");
        assert!(jres.output.contains("\"mode\": \"dry_run\""));
        assert!(jres.output.contains("\"untouched\": true"));
    }
}

#[test]
fn cli_verify_revert_succeeds_and_overflow_fails_closed() {
    let res = run(&s(&["mzd-boot", "verify-revert", "--region", "eu"])).expect("revert ok");
    assert!(res.output.contains("REVERT_VERIFY_OK"));

    let err = run(&s(&["mzd-boot", "plan", "--used-mib", "2800"]))
        .err()
        .unwrap();
    assert!(err.contains("insufficient eMMC slack"));
}

#[test]
fn cli_live_usb_dry_run_and_reverse_exit_13() {
    let dir = mktemp("liveusb");
    let z = minimal_zimage(0x42);
    let d = minimal_dtb();
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&d);
    let manifest = format!(
        "schema = 2\nname = \"Greenlight Dev\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\
         [safety]\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
    );
    let bundle = dir.join("greenlight-dev.mzd");
    write_stored_zip(
        &bundle,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", manifest.as_bytes()),
            ("os/zImage", &z),
            ("os/board.dtb", &d),
        ],
    );
    let cmdline = dir.join("cmdline");
    fs::write(&cmdline, "console=ttymxc1,115200\n").unwrap();
    let rev = dir.join("rev");
    fs::write(&rev, "0\n").unwrap();

    // 1. Direct `--bundle <FILE.mzd>` JSON + human dry-run succeed.
    let res = run(&s(&[
        "mzd-boot",
        "live-usb-boot",
        "--bundle",
        bundle.to_str().unwrap(),
        "--cmdline-file",
        cmdline.to_str().unwrap(),
        "--reverse-gpio",
        rev.to_str().unwrap(),
        "--reverse-active-high",
        "--dry-run",
        "--json",
    ]))
    .expect("dry-run json ok");
    assert_eq!(res.code, ExitCode::SUCCESS);
    assert!(res.output.contains("LIVE_USB_DRY_RUN_OK"));

    let res_direct = run(&s(&[
        "mzd-boot",
        "live-usb-boot",
        "--bundle",
        bundle.to_str().unwrap(),
        "--cmdline-file",
        cmdline.to_str().unwrap(),
        "--reverse-gpio",
        rev.to_str().unwrap(),
        "--reverse-active-high",
        "--dry-run",
    ]))
    .expect("direct --bundle dry-run ok");
    assert_eq!(res_direct.code, ExitCode::SUCCESS);
    assert!(res_direct.output.contains("LIVE_USB_DRY_RUN_OK"));

    // 2. Reverse = 1 (active-HIGH) => exit code 13!
    fs::write(&rev, "1\n").unwrap();
    let rev_res = run(&s(&[
        "mzd-boot",
        "live-usb-boot",
        "--bundle",
        bundle.to_str().unwrap(),
        "--cmdline-file",
        cmdline.to_str().unwrap(),
        "--reverse-gpio",
        rev.to_str().unwrap(),
        "--reverse-active-high",
        "--dry-run",
    ]))
    .expect("reverse defer ok");
    assert_eq!(rev_res.code, ExitCode::from(EXIT_DEFERRED_ON_REVERSE));
    assert!(rev_res.output.contains("LIVE_USB_DEFERRED_ON_REVERSE"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_preflight_fail_closed_and_retired_reboot_stock_rejected() {
    let dir = mktemp("preflight");
    assert!(run(&s(&["mzd-boot", "reboot-stock"])).is_err());

    // Unrecognized SPI-NOR dumps must fail closed!
    let m0 = dir.join("m0");
    let m1 = dir.join("m1");
    let m2 = dir.join("m2");
    let m3 = dir.join("m3");
    fs::write(&m0, [0xAAu8; 1024]).unwrap();
    fs::write(&m1, [0xFFu8; 16]).unwrap();
    fs::write(&m2, [0xBBu8; 1024]).unwrap();
    fs::write(&m3, [0xCCu8; 1024]).unwrap();
    let err = run(&s(&[
        "mzd-boot",
        "preflight",
        "--mtd0",
        m0.to_str().unwrap(),
        "--mtd1",
        m1.to_str().unwrap(),
        "--mtd2",
        m2.to_str().unwrap(),
        "--mtd3",
        m3.to_str().unwrap(),
    ]))
    .err()
    .unwrap();
    assert!(err.contains("bootloader preflight rejected (unrecognized mtd0 (IBS)"));
    assert!(err.contains("mtd1 (SEL) : 0xff [NORMAL]"));

    // Recovery-mode mtd1[0] != 0xff surfaces RECOVERY_MODE and fails closed.
    fs::write(&m1, [0x00u8; 16]).unwrap();
    let err_rec = run(&s(&[
        "mzd-boot",
        "preflight",
        "--mtd0",
        m0.to_str().unwrap(),
        "--mtd1",
        m1.to_str().unwrap(),
        "--mtd2",
        m2.to_str().unwrap(),
        "--mtd3",
        m3.to_str().unwrap(),
    ]))
    .err()
    .unwrap();
    assert!(err_rec.contains("mtd1 (SEL) : 0x00 [RECOVERY_MODE]"));

    let _ = fs::remove_dir_all(&dir);
}

fn write_mzd_zip_with_manifest(out: &Path, manifest: &str, payloads: &[(&str, &[u8])]) {
    let mut entries: Vec<(&str, &[u8])> = Vec::with_capacity(payloads.len() + 2);
    entries.push(("README.txt", BUNDLE_README_TEXT.as_bytes()));
    entries.push(("manifest.toml", manifest.as_bytes()));
    entries.extend_from_slice(payloads);
    write_stored_zip(out, &entries);
}

#[test]
fn cli_verify_bundle_valid_optional_initramfs_and_kexec_module() {
    let dir = mktemp("verify-bundle-ok");
    let z = minimal_zimage(0x5A);
    let d = minimal_dtb();
    let initrd = b"070701minimal-custom-os-initramfsTRAILER!!!\0";
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&d);
    let i_sha = Sha256::hash_bytes(initrd);

    // 1. OS-agnostic `.mzd` bundle WITH installable newc initramfs passes human + JSON
    let b1 = dir.join("custom.mzd");
    let m1 = format!(
        "schema = 2\nname = \"Custom Minimal Linux\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\
         \"os/initramfs.cpio\" = \"{i_sha}\"\n\
         [safety]\nmax_unsettled_boots = 2\ndefer_on_reverse = true\nescape_hatch = \"hold-back\"\n"
    );
    write_mzd_zip_with_manifest(
        &b1,
        &m1,
        &[
            ("os/zImage", &z),
            ("os/board.dtb", &d),
            ("os/initramfs.cpio", initrd),
        ],
    );
    let b1_s = b1.to_str().unwrap();

    let res = run(&s(&["mzd-boot", "verify-bundle", "--bundle", b1_s])).expect("human ok");
    assert!(res.output.contains("BUNDLE_VERIFY_OK"));
    assert!(res.output.contains("Custom Minimal Linux"));
    assert!(res.output.contains("os/initramfs.cpio"));

    let jres = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b1_s,
        "--json",
    ]))
    .expect("json ok");
    assert!(jres.output.contains("\"status\": \"BUNDLE_VERIFY_OK\""));
    assert!(jres.output.contains("\"schema\": 2"));
    assert!(jres.output.contains(&format!("\"sha256\": \"{i_sha}\"")));
    assert!(jres.output.contains("\"initramfs_install_error\": null"));

    // 2. Live-only gzip initramfs passes verify-bundle and surfaces non-null initramfs_install_error!
    let gz_ir = b"\x1f\x8b\x08\x00live-only-gzip-initramfs";
    let gz_sha = Sha256::hash_bytes(gz_ir);
    let b_gz = dir.join("live-only.mzd");
    let m_gz = format!(
        "schema = 2\nname = \"LiveOnly\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\
         \"os/initramfs.cpio.gz\" = \"{gz_sha}\"\n"
    );
    write_mzd_zip_with_manifest(
        &b_gz,
        &m_gz,
        &[
            ("os/zImage", &z),
            ("os/board.dtb", &d),
            ("os/initramfs.cpio.gz", gz_ir),
        ],
    );
    let gz_json = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b_gz.to_str().unwrap(),
        "--json",
    ]))
    .expect("live-only gzip verify-bundle ok");
    assert!(!gz_json.output.contains("\"initramfs_install_error\": null"));
    assert!(gz_json.output.contains("\"initramfs_install_error\": \""));

    // 3. Kernel-only bundle (omitted initramfs) passes cleanly
    let b2 = dir.join("kernel-only.mzd");
    let m2 = format!(
        "schema = 2\nname = \"Kernel-Only OS\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );
    write_mzd_zip_with_manifest(&b2, &m2, &[("os/zImage", &z), ("os/board.dtb", &d)]);
    let k_only = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b2.to_str().unwrap(),
        "--json",
    ]))
    .expect("kernel-only ok");
    assert!(k_only.output.contains("\"initramfs\": null"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_verify_bundle_kexec_module_verified_and_tamper_rejected() {
    let dir = mktemp("verify-bundle-kexec");
    let z = minimal_zimage(0x5A);
    let d = minimal_dtb();
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&d);

    let kmod = b"\x7fELFmock-kexec-module";
    let km_sha = Sha256::hash_bytes(kmod);
    let b3 = dir.join("carrier.mzd");
    let m3 = format!(
        "schema = 2\nname = \"Carrier Bundle\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"boot/kexec.ko\" = \"{km_sha}\"\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );
    write_mzd_zip_with_manifest(
        &b3,
        &m3,
        &[
            ("boot/kexec.ko", kmod),
            ("os/zImage", &z),
            ("os/board.dtb", &d),
        ],
    );
    let km_ok = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b3.to_str().unwrap(),
        "--json",
    ]))
    .expect("kexec_module ok");
    assert!(km_ok.output.contains(&format!("\"sha256\": \"{km_sha}\"")));

    let b3_bad = dir.join("carrier-tampered.mzd");
    write_mzd_zip_with_manifest(
        &b3_bad,
        &m3,
        &[
            ("boot/kexec.ko", b"\x7fELFtampered"),
            ("os/zImage", &z),
            ("os/board.dtb", &d),
        ],
    );
    let km_err = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b3_bad.to_str().unwrap(),
    ]))
    .err()
    .expect("tampered kexec_module must fail");
    assert!(km_err.contains("kexec_module SHA-256 mismatch"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_verify_bundle_fail_closed_on_tamper_bad_magic_and_symlink() {
    let dir = mktemp("verify-bundle-err");
    let z = minimal_zimage(0x5A);
    let d = minimal_dtb();
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&d);

    // 1. Tampered kernel fails closed on SHA-256 mismatch
    let m_ok = format!(
        "schema = 2\nname = \"Kernel-Only OS\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );
    let mut bad_z = z.clone();
    bad_z[128] ^= 0xFF;
    let b_tamper = dir.join("tampered.mzd");
    write_stored_zip(
        &b_tamper,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", m_ok.as_bytes()),
            ("os/zImage", &bad_z),
            ("os/board.dtb", &d),
        ],
    );
    let err = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b_tamper.to_str().unwrap(),
    ]))
    .err()
    .expect("tampered kernel must fail");
    assert!(err.contains("SHA-256 mismatch"));

    // 2. Bad ARM zImage magic (even with matching SHA-256!) fails closed
    let mut bad_magic = vec![0x00u8; 4096];
    bad_magic[0] = 0xAA;
    let bad_m_sha = Sha256::hash_bytes(&bad_magic);
    let m_bad = format!(
        "schema = 2\nname = \"Bad Magic\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{bad_m_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );
    let b_magic = dir.join("bad-magic.mzd");
    write_stored_zip(
        &b_magic,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", m_bad.as_bytes()),
            ("os/zImage", &bad_magic),
            ("os/board.dtb", &d),
        ],
    );
    let err_magic = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b_magic.to_str().unwrap(),
    ]))
    .err()
    .expect("bad zImage magic must fail");
    assert!(err_magic.contains("zImage"));

    // 3. Symlinked `.mzd` file rejected fail-closed
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real = dir.join("real.mzd");
        write_stored_zip(
            &real,
            &[
                ("README.txt", BUNDLE_README_TEXT.as_bytes()),
                ("manifest.toml", m_ok.as_bytes()),
                ("os/zImage", &z),
                ("os/board.dtb", &d),
            ],
        );
        let sym = dir.join("link.mzd");
        symlink(&real, &sym).unwrap();
        let err_sym = run(&s(&[
            "mzd-boot",
            "verify-bundle",
            "--bundle",
            sym.to_str().unwrap(),
        ]))
        .err()
        .expect("symlinked .mzd must fail");
        assert!(
            err_sym.contains("symlink")
                || err_sym.contains("symbolic links")
                || err_sym.contains("ELOOP")
                || err_sym.contains("loop"),
            "unexpected symlink error: {err_sym}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_menu_dump_png_all_screens_and_usb_prompt_contract() {
    let dir = mktemp("menu-cli");
    let z = minimal_zimage(0x00);
    let dtb = minimal_dtb();
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&dtb);

    let b_unnamed = dir.join("unnamed.mzd");
    let m_unnamed = format!(
        "schema = 2\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );
    write_stored_zip(
        &b_unnamed,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", m_unnamed.as_bytes()),
            ("os/zImage", &z),
            ("os/board.dtb", &dtb),
        ],
    );

    let vb = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b_unnamed.to_str().unwrap(),
        "--json",
    ]))
    .expect("verify-bundle with omitted name");
    assert!(vb.output.contains("\"name\": \"<unnamed>\""));
    assert!(vb.output.contains("\"version\": null"));
    assert!(vb.output.contains("\"display_name\": \"<unnamed>\""));

    let b_named = dir.join("greenlight-0.5.0.mzd");
    let m_named = format!(
        "schema = 2\nname = \"Greenlight\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );
    write_stored_zip(
        &b_named,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", m_named.as_bytes()),
            ("os/zImage", &z),
            ("os/board.dtb", &dtb),
        ],
    );
    let b_named_s = b_named.to_str().unwrap();
    let vb2 = run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b_named_s,
        "--json",
    ]))
    .expect("verify-bundle with name + version");
    assert!(vb2.output.contains("\"name\": \"Greenlight\""));
    assert!(vb2.output.contains("\"version\": \"0.5.0\""));
    assert!(vb2
        .output
        .contains("\"display_name\": \"Greenlight 0.5.0\""));

    for screen in [
        "main",
        "recovery",
        "usb",
        "usb-picker",
        "confirm-uninstall",
        "confirm-install",
        "popup",
        "first-install",
        "installing",
        "uninstalling",
    ] {
        let png = dir.join(format!("{screen}.png"));
        let res = run(&s(&[
            "mzd-boot",
            "menu",
            "--dump-png",
            png.to_str().unwrap(),
            "--screen",
            screen,
            "--installed-name",
            "Greenlight",
            "--usb-name",
            "MyOS",
        ]))
        .expect("dump-png");
        assert_eq!(res.code, ExitCode::SUCCESS);
        let raw = fs::read(&png).unwrap();
        assert!(raw.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
        assert_eq!(&raw[16..20], &800u32.to_be_bytes());
        assert_eq!(&raw[20..24], &480u32.to_be_bytes());
    }

    let pop_png = dir.join("usb-prompt.png");
    let pop_res = run(&s(&[
        "mzd-boot",
        "usb-prompt",
        "--bundle",
        b_named_s,
        "--dump-png",
        pop_png.to_str().unwrap(),
        "--installed-name",
        "Greenlight",
        "--allow-install",
    ]))
    .expect("usb-prompt dump-png");
    assert_eq!(pop_res.code, ExitCode::SUCCESS);
    assert!(fs::read(&pop_png).unwrap().len() > 1000);

    assert!(run(&s(&["mzd-boot", "usb-prompt", "--bundle", b_named_s])).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_usb_prompt_opens_manifest_without_hashing_payloads() {
    let dir = mktemp("usb-prompt-fast");
    let z = minimal_zimage(0x00);
    let dtb = minimal_dtb();
    let k_sha = Sha256::hash_bytes(&z);
    let d_sha = Sha256::hash_bytes(&dtb);
    let manifest = format!(
        "schema = 2\nname = \"Greenlight\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n"
    );

    // `usb-prompt` reads ONLY the ZIP central directory + `manifest.toml` (< 1 ms) and never
    // re-hashes multi-MiB payloads over USB 2.0 before painting Frame 1 (`verify-bundle` and
    // `live-usb-boot` remain strict cryptographic verifiers).
    let mut bad_z = z;
    bad_z[0] ^= 0xff;
    let b_unhashed = dir.join("unhashed-payload.mzd");
    write_stored_zip(
        &b_unhashed,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", manifest.as_bytes()),
            ("os/zImage", &bad_z),
            ("os/board.dtb", &dtb),
        ],
    );
    let fast_png = dir.join("usb-prompt-fast.png");
    assert!(run(&s(&[
        "mzd-boot",
        "verify-bundle",
        "--bundle",
        b_unhashed.to_str().unwrap(),
    ]))
    .is_err());
    let fast_res = run(&s(&[
        "mzd-boot",
        "usb-prompt",
        "--bundle",
        b_unhashed.to_str().unwrap(),
        "--dump-png",
        fast_png.to_str().unwrap(),
        "--installed-name",
        "Greenlight",
        "--no-install",
    ]))
    .expect("usb-prompt must open manifest without hashing multi-MiB payloads");
    assert_eq!(fast_res.code, ExitCode::SUCCESS);
    assert!(fs::read(&fast_png).unwrap().len() > 1000);

    // Malformed `.mzd` without manifest.toml still fails closed in `usb-prompt`.
    let b_bad_zip = dir.join("no-manifest.mzd");
    write_stored_zip(&b_bad_zip, &[("README.txt", b"missing manifest")]);
    assert!(run(&s(&[
        "mzd-boot",
        "usb-prompt",
        "--bundle",
        b_bad_zip.to_str().unwrap(),
        "--dump-png",
        fast_png.to_str().unwrap(),
    ]))
    .is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_os_meta_dump_png_and_retired_subcommands_fail_closed() {
    let dir = mktemp("os-meta-cli");
    let meta_path = dir.join("meta.toml");
    let meta = OsMeta {
        id: Some("greenlight".to_string()),
        name: "Greenlight".to_string(),
        version: Some("0.4.0".to_string()),
        rootfs_tar_sha256: Some("c".repeat(64)),
        mzd_boot_version: Some("0.5.0".to_string()),
    };
    save_os_meta_atomic(&meta_path, &meta).unwrap();
    let meta_s = meta_path.to_str().unwrap();

    // Retired boot-state subcommand and interactive Linux 7 menu without --dump-png fail closed.
    assert!(run(&s(&["mzd-boot", "boot-state", "show", "--state", meta_s])).is_err());
    let menu_err = run(&s(&["mzd-boot", "menu"]))
        .err()
        .expect("interactive Linux 7 menu without --dump-png must fail");
    assert!(menu_err.contains("retired"), "got: {menu_err}");
    assert!(run(&s(&["mzd-boot", "menu", "--boot-state", meta_s])).is_err());
    assert!(run(&s(&[
        "mzd-boot",
        "menu",
        "--option-a2-bin",
        "/bin/option-a2-ffx00"
    ]))
    .is_err());

    let png = dir.join("from-os-meta.png");
    let png_res = run(&s(&[
        "mzd-boot",
        "menu",
        "--os-meta",
        meta_s,
        "--dump-png",
        png.to_str().unwrap(),
        "--screen",
        "confirm-uninstall",
    ]))
    .expect("menu dump-png from os-meta");
    assert_eq!(png_res.code, ExitCode::SUCCESS);
    assert!(fs::read(&png).unwrap().len() > 1000);

    let png_diff = dir.join("confirm-install-diff.png");
    let diff_res = run(&s(&[
        "mzd-boot",
        "menu",
        "--os-meta",
        meta_s,
        "--usb-name",
        "MyOS",
        "--usb-version",
        "1.0",
        "--installed-boot-sha256",
        &"a".repeat(64),
        "--usb-boot-sha256",
        &"b".repeat(64),
        "--usb-boot-version",
        "0.5.0",
        "--dump-png",
        png_diff.to_str().unwrap(),
        "--screen",
        "confirm-install",
        "--focus",
        "1",
    ]))
    .expect("menu dump-png confirm-install diff");
    assert_eq!(diff_res.code, ExitCode::SUCCESS);
    let diff_bytes = fs::read(&png_diff).unwrap();
    assert!(diff_bytes.len() > 1000);

    let png_first = dir.join("confirm-install-first.png");
    let first_res = run(&s(&[
        "mzd-boot",
        "menu",
        "--first-install",
        "--usb-name",
        "Greenlight",
        "--usb-version",
        "0.5.0",
        "--dump-png",
        png_first.to_str().unwrap(),
        "--screen",
        "confirm-install",
    ]))
    .expect("menu dump-png confirm-install first");
    assert_eq!(first_res.code, ExitCode::SUCCESS);
    let first_bytes = fs::read(&png_first).unwrap();
    assert!(first_bytes.len() > 1000);
    assert_ne!(diff_bytes, first_bytes);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_verify_bundle_rejects_unsupported_file_slot_and_emits_id_json() {
    let dir = mktemp("unsupported-slot");
    let z = minimal_zimage(0x5a);
    let dtb = minimal_dtb();
    let guest_ir = b"\x28\xb5\x2f\xfdguest-live-usb-try-initramfs";
    let mb_ir = b"retired-mzd-boot-initramfs";
    let k_sha = Sha256::hash_bytes(&z).to_hex();
    let d_sha = Sha256::hash_bytes(&dtb).to_hex();
    let g_sha = Sha256::hash_bytes(guest_ir).to_hex();
    let mb_sha = Sha256::hash_bytes(mb_ir).to_hex();

    let b_retired = dir.join("retired.mzd");
    let m_retired = format!(
        "schema = 2\nname = \"Greenlight\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\
         \"os/initramfs.cpio.zst\" = \"{g_sha}\"\n\"boot/mzd-boot-initramfs.cpio.zst\" = \"{mb_sha}\"\n"
    );
    write_stored_zip(
        &b_retired,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", m_retired.as_bytes()),
            ("os/zImage", &z),
            ("os/board.dtb", &dtb),
            ("os/initramfs.cpio.zst", guest_ir),
            ("boot/mzd-boot-initramfs.cpio.zst", mb_ir),
        ],
    );
    let retired_err = run_verify_bundle(&[
        "--bundle".to_string(),
        b_retired.to_string_lossy().into_owned(),
        "--json".to_string(),
    ])
    .err()
    .expect("unsupported payload path must fail closed");
    assert!(retired_err.contains("mzd-boot-initramfs") || retired_err.contains("unsupported"));

    let b_ok = dir.join("greenlight.mzd");
    let m_ok = format!(
        "schema = 2\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1-imx6q\"\n\
         [files]\n\"os/zImage\" = \"{k_sha}\"\n\"os/board.dtb\" = \"{d_sha}\"\n\"os/initramfs.cpio.zst\" = \"{g_sha}\"\n"
    );
    write_stored_zip(
        &b_ok,
        &[
            ("README.txt", BUNDLE_README_TEXT.as_bytes()),
            ("manifest.toml", m_ok.as_bytes()),
            ("os/zImage", &z),
            ("os/board.dtb", &dtb),
            ("os/initramfs.cpio.zst", guest_ir),
        ],
    );
    let verify_id = run_verify_bundle(&[
        "--bundle".to_string(),
        b_ok.to_string_lossy().into_owned(),
        "--json".to_string(),
    ])
    .expect("verify-bundle --json with id");
    assert!(verify_id.output.contains("\"id\": \"greenlight\""));
    assert!(verify_id
        .output
        .contains("\"initramfs_install_error\": null"));
    assert!(!verify_id.output.contains("\"mzd_boot_initramfs\""));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_menu_dump_png_error_screens_and_extra_screens() {
    let dir = mktemp("menu-guards");

    for (scr, extra) in [
        ("complete-install", vec![]),
        ("complete-update", vec![]),
        ("complete-restore", vec!["--media-removed"]),
        (
            "error-install",
            vec![
                "--error-code",
                "E-INS-PREFLIGHT",
                "--error-detail",
                "bundle digest mismatch",
            ],
        ),
        (
            "error-update",
            vec![
                "--error-code",
                "E-UPD-ROOTFS",
                "--error-detail",
                "live-only gzip initramfs cannot install to eMMC",
            ],
        ),
        ("error-restore", vec!["--error-code", "E-RST-EXEC"]),
        ("error-interrupted", vec!["--error-code", "E-UPD-STAGE"]),
        (
            "error-battery",
            vec!["--error-code", "E-BATT-LOW", "--error-detail", "10.6 V"],
        ),
        ("confirm-uninstall", vec![]),
    ] {
        let png = dir.join(format!("{scr}.png"));
        let mut argv = vec![
            "mzd-boot".to_string(),
            "menu".to_string(),
            "--dump-png".to_string(),
            png.to_string_lossy().into_owned(),
            "--screen".to_string(),
            scr.to_string(),
        ];
        for e in extra {
            argv.push(e.to_string());
        }
        let r = run(&argv).expect("dump-png screen");
        assert_eq!(r.code, ExitCode::SUCCESS);
        assert!(fs::read(&png).unwrap().len() > 1000);
    }

    let _ = fs::remove_dir_all(&dir);
}

fn seed_boot1_image(boot1: &Path) {
    fs::write(boot1, vec![0u8; 1024 * 1024]).unwrap();
    let init_blk = Mzb1ControlBlock {
        seq: 1,
        trial_pending: true,
        default_os: DefaultOs::Custom,
        next_action: Mzb1NextAction::None,
        boot_attempts: 2,
        max_attempts: 3,
        stage2_part_num: 3,
        os_part_num: 4,
        p3_start_lba: 2_500_000,
        p3_sectors: 32_768,
        p4_start_lba: 2_532_768,
        p4_sectors: 4_000_000,
        ..Mzb1ControlBlock::default()
    };
    write_mzb1_atomic_to_boot1(boot1, &init_blk, true).unwrap();
}

#[test]
fn cli_mzb1_read_settle_and_self_heal_fail_closed_on_blank() {
    let dir = mktemp("cli-mzb1-settle");
    let boot1 = dir.join("boot1.img");
    fs::write(&boot1, vec![0u8; 1024 * 1024]).unwrap();
    let b1_s = boot1.to_string_lossy().into_owned();

    assert!(run(&s(&[
        "mzd-boot",
        "mzb1",
        "read",
        "--boot1",
        &b1_s,
        "--allow-regular-file"
    ]))
    .is_err());
    assert!(run(&s(&[
        "mzd-boot",
        "mzb1",
        "settle",
        "--boot1",
        &b1_s,
        "--allow-regular-file"
    ]))
    .is_err());

    seed_boot1_image(&boot1);

    let rd = run(&s(&[
        "mzd-boot",
        "mzb1",
        "read",
        "--boot1",
        &b1_s,
        "--allow-regular-file",
        "--json",
    ]))
    .expect("mzb1 read");
    assert!(rd.output.contains("\"status\": \"MZB1_READ_OK\""));
    assert!(rd.output.contains("\"schema_ver\": 2"));
    assert!(rd.output.contains("\"trial_pending\": true"));
    assert!(rd.output.contains("\"boot_attempts\": 2"));

    let st = run(&s(&[
        "mzd-boot",
        "mzb1",
        "settle",
        "--boot1",
        &b1_s,
        "--allow-regular-file",
    ]))
    .expect("mzb1 settle");
    assert!(st.output.contains("TRIAL_PENDING=false"));
    assert!(st.output.contains("BOOT_ATTEMPTS=0"));
    assert!(st.output.contains("SEQ=2"));

    let st_noop = run(&s(&[
        "mzd-boot",
        "mzb1",
        "settle",
        "--boot1",
        &b1_s,
        "--allow-regular-file",
    ]))
    .expect("idempotent zero-write mzb1 settle");
    assert!(st_noop.output.contains("MZB1_SETTLED_OK"));
    assert!(st_noop.output.contains("SEQ=2"));

    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::OpenOptions::new().write(true).open(&b1_s).unwrap();
        f.seek(SeekFrom::Start(512)).unwrap();
        f.write_all(&[0u8; 512]).unwrap();
    }
    let st_heal = run(&s(&[
        "mzd-boot",
        "mzb1",
        "settle",
        "--boot1",
        &b1_s,
        "--allow-regular-file",
    ]))
    .expect("torn-sibling self-heal mzb1 settle");
    assert!(st_heal.output.contains("MZB1_SETTLED_OK"));
    assert!(st_heal.output.contains("SEQ=3"));

    // Hardware mode rejects non-/dev/mmcblk0boot1 path fail-closed!
    assert!(run(&s(&["mzd-boot", "mzb1", "read", "--boot1", &b1_s])).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_mzb1_set_next_action_and_set_default_alternate_sectors() {
    let dir = mktemp("cli-mzb1-actions");
    let boot1 = dir.join("boot1.img");
    seed_boot1_image(&boot1);
    let b1_s = boot1.to_string_lossy().into_owned();

    let act1 = run(&s(&[
        "mzd-boot",
        "mzb1",
        "set-next-action",
        "--boot1",
        &b1_s,
        "--allow-regular-file",
        "--action",
        "boot-menu",
    ]))
    .expect("set-next-action boot-menu");
    assert!(act1.output.contains("NEXT_ACTION=boot-menu"));
    assert!(act1.output.contains("SEQ=2"));

    let act2 = run(&s(&[
        "mzd-boot",
        "mzb1",
        "set-next-action",
        "--boot1",
        &b1_s,
        "--allow-regular-file",
        "--action",
        "boot-stock",
        "--json",
    ]))
    .expect("set-next-action boot-stock");
    assert!(act2.output.contains("\"next_action\": \"boot-stock\""));
    assert!(act2.output.contains("\"seq\": 3"));

    let def1 = run(&s(&[
        "mzd-boot",
        "mzb1",
        "set-default",
        "--boot1",
        &b1_s,
        "--allow-regular-file",
        "--default",
        "stock",
        "--json",
    ]))
    .expect("set-default stock");
    assert!(def1.output.contains("\"default_os\": \"stock\""));
    assert!(def1.output.contains("\"seq\": 4"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_menu_dump_png_supports_upgrading_and_sha_transition_flags() {
    let dir = mktemp("dump-upgrade-sha");
    let sha_old = format!("fe329cde{}", "0".repeat(56));
    let sha_new = format!("aab38211{}", "1".repeat(56));
    let p_confirm = dir.join("confirm-upgrade-sha.png");
    let p_progress = dir.join("upgrading-sha.png");
    let p_confirm_s = p_confirm.to_string_lossy().to_string();
    let p_progress_s = p_progress.to_string_lossy().to_string();

    let r1 = run(&s(&[
        "mzd-boot",
        "menu",
        "--dump-png",
        &p_confirm_s,
        "--screen",
        "confirm-install",
        "--focus",
        "1",
        "--installed-id",
        "greenlight",
        "--installed-name",
        "Greenlight",
        "--installed-version",
        "2.0.0",
        "--installed-rootfs-sha256",
        &sha_old,
        "--usb-id",
        "greenlight",
        "--usb-name",
        "Greenlight",
        "--usb-version",
        "2.0.0",
        "--usb-rootfs-sha256",
        &sha_new,
    ]))
    .expect("dump confirm-install SHA PNG");
    assert!(r1.output.contains("DUMP_PNG_OK"));
    assert!(p_confirm.is_file());

    let r2 = run(&s(&[
        "mzd-boot",
        "menu",
        "--dump-png",
        &p_progress_s,
        "--screen",
        "upgrading",
        "--pct",
        "42",
        "--installed-id",
        "greenlight",
        "--installed-name",
        "Greenlight",
        "--installed-version",
        "2.0.0",
        "--installed-rootfs-sha256",
        &sha_old,
        "--usb-id",
        "greenlight",
        "--usb-name",
        "Greenlight",
        "--usb-version",
        "2.0.0",
        "--usb-rootfs-sha256",
        &sha_new,
    ]))
    .expect("dump upgrading SHA PNG");
    assert!(r2.output.contains("DUMP_PNG_OK"));
    assert!(p_progress.is_file());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_stage_preflight_contract() {
    let dir = mktemp("p4-preflight-cli");
    let p4 = dir.join("p4");
    fs::create_dir_all(p4.join("mzd-boot/os")).unwrap();
    fs::create_dir_all(p4.join("mzd-boot/persist/mzd")).unwrap();
    fs::write(p4.join("mzd-boot/os/meta.toml"), "name = \"DemoOS\"\n").unwrap();
    fs::write(
        p4.join("mzd-boot/persist/mzd/staged-update.mzd"),
        vec![0u8; 8192],
    )
    .unwrap();
    let cmdline = dir.join("cmdline");
    fs::write(&cmdline, "console=ttymxc1,115200\n").unwrap();
    let live_flag = dir.join("live-usb-zero-write");
    let pm = dir.join("proc_mounts");
    fs::write(
        &pm,
        format!("/dev/mmcblk0p4 {} ext4 rw,noatime 0 0\n", p4.display()),
    )
    .unwrap();

    let call = |bytes: &str| {
        run(&s(&[
            "mzd-boot",
            "stage-preflight",
            "--bytes",
            bytes,
            "--p4-mount",
            p4.to_str().unwrap(),
            "--proc-mounts",
            pm.to_str().unwrap(),
            "--cmdline-file",
            cmdline.to_str().unwrap(),
            "--live-usb-flag",
            live_flag.to_str().unwrap(),
            "--json",
        ]))
        .expect("stage-preflight returns CmdResult")
    };

    // 1. Happy path: ok=true, 4x+32MiB required_bytes, and reclaimable credit.
    let ok_res = call("1048576");
    assert_eq!(ok_res.code, ExitCode::SUCCESS);
    assert!(ok_res.output.contains("\"ok\": true"));
    assert!(ok_res.output.contains("\"required_bytes\": 37748736"));
    assert!(ok_res.output.contains("\"reclaimable_staged_bytes\": 8192"));
    assert!(ok_res.output.contains("\"shortfall_bytes\": 0"));
    assert!(ok_res.output.contains("\"reason\": null"));

    // 2. Oversized >64 MiB bundle returns exit FAILURE with structured JSON on stdout.
    let big_res = call("70000000");
    assert_eq!(big_res.code, ExitCode::FAILURE);
    assert!(big_res.output.contains("\"ok\": false"));
    assert!(big_res.output.contains("64 MiB"));

    // 3. Live-USB flag returns exit FAILURE with structured JSON reason.
    fs::write(&live_flag, "1\n").unwrap();
    let live_res = call("1048576");
    assert_eq!(live_res.code, ExitCode::FAILURE);
    assert!(live_res.output.contains("\"ok\": false"));
    assert!(live_res.output.contains("Live-USB"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_last_boot_error_contract() {
    let dir = mktemp("p4-booterr-cli");
    let p4 = dir.join("p4");
    fs::create_dir_all(p4.join("mzd-boot/persist/mzd")).unwrap();
    let p4_s = p4.to_str().unwrap();

    let absent = run(&s(&[
        "mzd-boot",
        "last-boot-error",
        "read",
        "--p4-mount",
        p4_s,
        "--json",
    ]))
    .expect("absent read ok");
    assert!(absent.output.contains("\"present\": false"));
    assert!(absent.output.contains("\"message\": null"));

    fs::write(
        p4.join("mzd-boot/persist/mzd/last-boot-error.txt"),
        "error_code=E-UPD-VERIFY\nerror_detail=bad \"sha\"\n",
    )
    .unwrap();
    let present = run(&s(&[
        "mzd-boot",
        "last-boot-error",
        "read",
        "--p4-mount",
        p4_s,
        "--json",
    ]))
    .expect("present read ok");
    assert!(present.output.contains("\"present\": true"));
    assert!(present.output.contains("E-UPD-VERIFY"));
    assert!(present.output.contains("\\\"sha\\\""));

    let cleared = run(&s(&[
        "mzd-boot",
        "last-boot-error",
        "clear",
        "--p4-mount",
        p4_s,
        "--json",
    ]))
    .expect("clear ok");
    assert!(cleared.output.contains("\"cleared\": true"));

    let cleared_again = run(&s(&[
        "mzd-boot",
        "last-boot-error",
        "clear",
        "--p4-mount",
        p4_s,
        "--json",
    ]))
    .expect("second clear ok");
    assert!(cleared_again.output.contains("\"cleared\": false"));

    let _ = fs::remove_dir_all(&dir);
}
