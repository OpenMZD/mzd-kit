// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & integration tests for `mzd-pack` (including <2 s packing speed proof, Live-USB +
//! Two-Stage output, CPIO overlay verification, and fail-closed security guards).

use mzd_boot_kexec::sha256::Sha256;
use mzd_pack::manifest::{
    parse_guest_manifest, parse_guest_manifest_with_options, parse_kit_lock, validate_guest_id,
};
use mzd_pack::{
    OutputFormat, PackOptions, pack_guest, verify_live_usb_dir, verify_live_usb_dir_with_options,
    write_lock_for_bundle, write_lock_for_bundle_and_layers,
};
use option_a2_ffx00::cpio::{
    CPIO_MODE_REG_EXEC, CPIO_MODE_REG_RO, CpioEntry, align4, build_newc_archive, parse_newc_entries,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("mzd-pack-test-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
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

fn make_arm32_elf(extra_len: usize) -> Vec<u8> {
    let mut b = vec![0u8; 64 + extra_len];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 1; // ELFCLASS32
    b[5] = 1; // ELFDATA2LSB
    b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    b
}

fn build_ustar_tar_with_modes(entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, mode, data) in entries {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        let mode_str = format!("{:07o}\0", mode & 0o7777);
        hdr[100..108].copy_from_slice(mode_str.as_bytes());
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{:011o}\0", data.len());
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let ck = format!("{:06o}\0 ", cksum);
        hdr[148..156].copy_from_slice(ck.as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(data);
        let pad = ((data.len() + 511) & !511) - data.len();
        tar.resize(tar.len() + pad, 0u8);
    }
    tar.resize(tar.len() + 1024, 0u8);
    tar
}

fn build_ustar_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let with_modes: Vec<(&str, u32, &[u8])> =
        entries.iter().map(|(n, d)| (*n, 0o644, *d)).collect();
    build_ustar_tar_with_modes(&with_modes)
}

fn make_mock_base_tar(dir: &Path, initramfs_payload_bytes: usize) -> PathBuf {
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    let dtb_len = dtb.len() as u32;
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&dtb_len.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes()); // off_dt_struct
    dtb[12..16].copy_from_slice(&56u32.to_be_bytes()); // off_dt_strings
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes()); // off_mem_rsvmap
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes()); // version = 17
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes()); // last_comp_version = 16
    dtb[32..36].copy_from_slice(&0u32.to_be_bytes()); // size_dt_strings
    dtb[36..40].copy_from_slice(&16u32.to_be_bytes()); // size_dt_struct
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes()); // FDT_BEGIN_NODE ""
    dtb[44..48].copy_from_slice(&0u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes()); // FDT_END_NODE
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes()); // FDT_END
    let base_blob = vec![0x5Au8; initramfs_payload_bytes];
    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: &base_blob,
    }])
    .unwrap();

    let z_sha = Sha256::hash_bytes(&zimage).to_hex();
    let d_sha = Sha256::hash_bytes(&dtb).to_hex();
    let i_sha = Sha256::hash_bytes(&base_cpio).to_hex();
    let sums = format!(
        "{d_sha}  dtb/imx6q-mazda-cmu-fastboot.dtb\n{i_sha}  initramfs/base.cpio\n{z_sha}  zImage\n"
    );
    let tar_bytes = build_ustar_tar(&[
        ("mzd-kit-base-0.2.0/SHA256SUMS", sums.as_bytes()),
        ("mzd-kit-base-0.2.0/dtb/imx6q-mazda-cmu-fastboot.dtb", &dtb),
        ("mzd-kit-base-0.2.0/initramfs/base.cpio", &base_cpio),
        ("mzd-kit-base-0.2.0/zImage", &zimage),
    ]);
    let bundle_path = dir.join("mzd-kit-base-0.2.0.tar");
    fs::write(&bundle_path, tar_bytes).unwrap();
    bundle_path
}

#[test]
fn manifest_and_lock_validation_rejects_unsafe_inputs() {
    assert!(validate_guest_id("hello-cmu").is_ok());
    for bad in ["", "../x", "a/b", "Upper", "con", "nul", "-lead"] {
        assert!(validate_guest_id(bad).is_err(), "expected `{bad}` rejected");
    }
    assert!(
        parse_guest_manifest("schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"../bin\"\n")
            .is_err()
    );
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"app\"\ncmdline_extra = \"mzd.telnet=1\"\n"
        )
        .is_err()
    );
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"app\"\ncmdline_extra = \"greenlight.telnet=1\"\n"
        )
        .is_err()
    );
    // Explicit allow_bench_cmdline = true must be honored end-to-end (not dead code!)
    let bench_ok = parse_guest_manifest_with_options(
        "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"app\"\ncmdline_extra = \"greenlight.telnet=1\"\n",
        true,
    )
    .expect("bench cmdline allowed when explicitly enabled");
    assert_eq!(
        bench_ok.cmdline_extra.as_deref(),
        Some("greenlight.telnet=1")
    );

    // Shell metacharacters, quotes, and whitespace in entrypoint must fail closed (P1-1)
    for bad_ep in [
        "/usr/bin/app;id",
        "/usr/bin/my app",
        "/usr/bin/app'x",
        "/usr/bin/$(id)",
        "/usr/bin/app`id`",
        "app&bg",
        "app|cat",
    ] {
        assert!(
            parse_guest_manifest(&format!(
                "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"{bad_ep}\"\n"
            ))
            .is_err(),
            "expected unsafe entrypoint `{bad_ep}` rejected"
        );
    }

    // Arbitrary absolute paths outside /usr/bin and /bin must still fail closed
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"/etc/passwd\"\n"
        )
        .is_err()
    );
    assert!(
        parse_guest_manifest(
            "schema = 1\nid = \"ok\"\nname = \"OK\"\nentrypoint = \"/usr/bin/../etc/passwd\"\n"
        )
        .is_err()
    );

    // Canonical sectioned sdk/templates/hello-cmu/mzd-guest.toml MUST parse cleanly!
    let hello_manifest_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/hello-cmu/mzd-guest.toml");
    let hello_text =
        fs::read_to_string(&hello_manifest_path).expect("read hello-cmu/mzd-guest.toml");
    let hello = parse_guest_manifest(&hello_text).expect("parse hello-cmu/mzd-guest.toml");
    assert_eq!(hello.id, "hello-cmu");
    assert_eq!(hello.schema, 1);
    assert_eq!(hello.version.as_deref(), Some("0.1.0"));
    assert_eq!(hello.license.as_deref(), Some("GPL-3.0-or-later"));
    assert_eq!(hello.entrypoint, PathBuf::from("/usr/bin/hello-cmu"));
    assert_eq!(
        hello.binary,
        Some(PathBuf::from(
            "target/armv7-unknown-linux-gnueabihf/release/hello-cmu"
        ))
    );
    assert_eq!(
        hello.host_entrypoint_path(Path::new("/work/guest")),
        PathBuf::from("/work/guest/hello-cmu")
    );
    assert_eq!(hello.storage_quota_mib, Some(4));
    assert!(hello.mzdd_enabled);

    assert!(parse_kit_lock("schema = 1\nkit_version = \"0.2.0\"\nbase_bundle = \"x.tar\"\nbase_sha256 = \"short\"\n").is_err());
}

#[test]
fn pack_live_usb_fast_and_verifiable() {
    let tmp = TempDir::new("e2e");
    // 4 MiB mock base initramfs -> verify sub-2-second zero-kernel-compile packing!
    let base_tar = make_mock_base_tar(tmp.path(), 4 * 1024 * 1024);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(guest_dir.join("assets/icons")).unwrap();
    fs::write(guest_dir.join("hello-cmu"), make_arm32_elf(4096)).unwrap();
    fs::write(guest_dir.join("assets/icons/logo.txt"), b"HELLO_CMU_ASSET").unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"hello-cmu\"\nname = \"Hello CMU\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello-cmu\"\nargs = [\"--fps\", \"60\"]\nassets = [\"assets\"]\n",
    )
    .unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "fastboot-emmc-boot1", &lock_path).unwrap();

    let out_dir = tmp.path().join("out");
    let report = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .unwrap();

    assert_eq!(report.guest_id, "hello-cmu");
    assert!(
        report.elapsed.as_secs_f64() < 2.0,
        "zero-kernel-compile pack took {:?} (must be < 2.0 s!)",
        report.elapsed
    );

    // 1. Live-USB verification through mzd-boot-kexec manifest parser + SHA-256 verify
    let usb_dir = report.live_usb_dir.as_ref().unwrap();
    let verified = verify_live_usb_dir(usb_dir).unwrap();
    assert_eq!(verified.name, "Hello CMU");
    assert!(verified.safety.defer_on_reverse);

    // 2. Verify concatenated initramfs unpacks BOTH base entry AND guest overlay CPIO cleanly!
    let ir_bytes = fs::read(usb_dir.join(verified.initramfs.unwrap())).unwrap();
    let base_entries = parse_newc_entries(&ir_bytes).unwrap();
    assert!(
        base_entries.iter().any(|e| e.name == "etc/mzd/base-marker"),
        "missing base marker in base CPIO: {:?}",
        base_entries.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    let trailer_pos = ir_bytes
        .windows(b"TRAILER!!!\0".len())
        .position(|w| w == b"TRAILER!!!\0")
        .expect("base TRAILER!!!");
    let guest_start = align4(trailer_pos + b"TRAILER!!!\0".len());
    let guest_entries = parse_newc_entries(&ir_bytes[guest_start..]).unwrap();
    let names: Vec<&str> = guest_entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"bin/mzd-guest"));
    assert!(!names.iter().any(|n| n.ends_with(".sh")));
    assert!(names.contains(&"etc/mzd/guest.toml"));
    assert!(names.contains(&"usr/share/mzd/guest/hello-cmu/assets/icons/logo.txt"));
}

#[test]
fn pack_fails_closed_on_lock_sha_mismatch_and_non_arm_elf() {
    let tmp = TempDir::new("fail-closed");
    let base_tar = make_mock_base_tar(tmp.path(), 1024);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app"), b"NOT_AN_ARM_ELF").unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"bad\"\nname = \"Bad\"\nentrypoint = \"app\"\n",
    )
    .unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &lock_path).unwrap();

    // Non-ARM binary must fail closed when allow_host_binary = false
    let err = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_path.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out1"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .unwrap_err();
    assert!(err.to_string().contains("ARM ELF"), "got: {err}");

    // Tampered base tarball must fail closed on lock SHA-256 check
    let mut tampered = fs::read(&base_tar).unwrap();
    tampered[10] ^= 0xFF;
    fs::write(&base_tar, tampered).unwrap();
    let err2 = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out2"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: true,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .unwrap_err();
    assert!(err2.to_string().contains("SHA-256 mismatch"), "got: {err2}");
}

#[test]
fn pack_real_hello_cmu_template_manifest_end_to_end() {
    let tmp = TempDir::new("hello-cmu-e2e");
    let base_tar = make_mock_base_tar(tmp.path(), 64 * 1024);

    let guest_dir = tmp.path().join("hello-cmu-stage");
    fs::create_dir_all(&guest_dir).unwrap();
    let template_manifest =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates/hello-cmu/mzd-guest.toml");
    let staged_manifest = guest_dir.join("mzd-guest.toml");
    fs::copy(&template_manifest, &staged_manifest).unwrap();
    // hello-cmu/mzd-guest.toml declares explicit [guest] binary = "target/armv7-unknown-linux-gnueabihf/release/hello-cmu"
    let bin_path = guest_dir.join("target/armv7-unknown-linux-gnueabihf/release/hello-cmu");
    fs::create_dir_all(bin_path.parent().unwrap()).unwrap();
    fs::write(&bin_path, make_arm32_elf(2048)).unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "fastboot-emmc-boot1", &lock_path).unwrap();

    let out_dir = tmp.path().join("live-usb");
    let report = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: staged_manifest,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("pack real hello-cmu template manifest");

    assert_eq!(report.guest_id, "hello-cmu");
    let verified = verify_live_usb_dir(&out_dir).expect("verify Live-USB dir");
    assert_eq!(verified.name, "Hello CMU");

    let ir_bytes = fs::read(out_dir.join(verified.initramfs.unwrap())).unwrap();
    let trailer_pos = ir_bytes
        .windows(b"TRAILER!!!\0".len())
        .position(|w| w == b"TRAILER!!!\0")
        .expect("base TRAILER!!!");
    let guest_start = align4(trailer_pos + b"TRAILER!!!\0".len());
    let guest_entries = parse_newc_entries(&ir_bytes[guest_start..]).unwrap();
    assert!(
        !guest_entries.iter().any(|e| e.name.ends_with(".sh")),
        "guest overlay must contain zero shell scripts"
    );
    let guest_toml_entry = guest_entries
        .iter()
        .find(|e| e.name == "etc/mzd/guest.toml")
        .expect("guest.toml in overlay");
    let toml_text = std::str::from_utf8(guest_toml_entry.data).unwrap();
    assert!(
        toml_text.contains("id = \"hello-cmu\""),
        "expected guest id = \"hello-cmu\" in guest.toml, got: {toml_text}"
    );
}

fn default_pack_opts(
    guest_dir: PathBuf,
    guest_manifest_path: PathBuf,
    lock_path: PathBuf,
    base_tar: PathBuf,
    out_dir: PathBuf,
) -> PackOptions {
    PackOptions {
        guest_dir,
        guest_manifest_path,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir,
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    }
}

fn find_cpio_trailers(bytes: &[u8]) -> Vec<usize> {
    let mut trailers = Vec::new();
    let mut off = 0usize;
    let needle = b"TRAILER!!!\0";
    while let Some(pos) = bytes[off..].windows(needle.len()).position(|w| w == needle) {
        let abs = off + pos;
        trailers.push(abs);
        off = abs + needle.len();
    }
    trailers
}

#[test]
fn pack_composable_sidecar_layer_and_multi_file_rootfs_under_500ms() {
    let tmp = TempDir::new("layers-rootfs");
    let base_tar = make_mock_base_tar(tmp.path(), 256 * 1024);

    // Build an external `cprxd` composable sidecar layer tarball (outside mzd-kit-base!)
    let cprxd_bin = make_arm32_elf(8192);
    let cprxd_toml = b"[service]\nname = \"cprxd\"\nexec = \"/usr/bin/cprxd\"\n\n[env]\nCPRX_HOMEKIT = \"/var/lib/greenlight/carplay/homekit.bin\"\nCPRX_NAME = \"{bt_alias}\"\n";
    let toml_rel = "cprxd-0.2.0/etc/mzd/services.d/cprxd.toml";
    let layer_tar_bytes = build_ustar_tar_with_modes(&[
        ("cprxd-0.2.0/usr/bin/cprxd", 0o755, &cprxd_bin),
        (toml_rel, 0o644, cprxd_toml),
        ("cprxd-0.2.0/etc/mzd/wifi-ssid", 0o644, b"CarPlay-AP\n"),
    ]);
    let layer_path = tmp.path().join("cprxd-armv7.tar");
    fs::write(&layer_path, &layer_tar_bytes).unwrap();

    // Multi-file Guest using `rootfs = "rootfs"` + declarative `[[layers]]`
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(guest_dir.join("rootfs/usr/bin")).unwrap();
    fs::create_dir_all(guest_dir.join("rootfs/usr/share/demo-guest/shaders")).unwrap();
    fs::write(
        guest_dir.join("rootfs/usr/bin/demo-guest"),
        make_arm32_elf(4096),
    )
    .unwrap();
    fs::write(
        guest_dir.join("rootfs/usr/share/demo-guest/shaders/ui.frag"),
        b"precision mediump float; void main() { gl_FragColor = vec4(1.0); }\n",
    )
    .unwrap();

    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        concat!(
            "[guest]\nschema = 1\nid = \"demo-guest\"\nname = \"Demo Composable Guest\"\n",
            "board = \"mazda-gen1\"\nentrypoint = \"/usr/bin/demo-guest\"\n",
            "rootfs = \"rootfs\"\nargs = [\"--cmu\"]\n\n[[layers]]\nid = \"cprxd\"\n",
        ),
    )
    .unwrap();

    let lock_path = guest_dir.join("mzd-kit.lock");
    let locked = write_lock_for_bundle_and_layers(
        &base_tar,
        "0.2.0",
        "fastboot-emmc-boot1",
        &[("cprxd".to_string(), layer_path.clone())],
        &lock_path,
    )
    .unwrap();
    assert_eq!(locked.layers.len(), 1);
    assert_eq!(locked.layers[0].id, "cprxd");

    let mut opts = default_pack_opts(
        guest_dir,
        guest_toml,
        lock_path,
        base_tar,
        tmp.path().join("dist"),
    );
    opts.layer_overrides.insert("cprxd".to_string(), layer_path);
    let report = pack_guest(&opts).unwrap();

    assert_eq!(report.layers_applied, vec!["cprxd"]);
    assert!(report.layer_overlay_cpio_bytes > 0);
    assert!(
        report.elapsed.as_millis() < 500,
        "composable pack took {:?} (expected < 500 ms)",
        report.elapsed
    );

    // Inspect all 3 concatenated CPIO segments: base -> layers -> guest
    let usb_dir = report.live_usb_dir.as_ref().unwrap();
    let verified = verify_live_usb_dir(usb_dir).unwrap();
    let ir_bytes = fs::read(usb_dir.join(verified.initramfs.unwrap())).unwrap();
    let trailers = find_cpio_trailers(&ir_bytes);
    assert_eq!(
        trailers.len(),
        3,
        "expected 3 CPIO segments (base + layers + guest)"
    );

    let needle_len = b"TRAILER!!!\0".len();
    let layer_entries = parse_newc_entries(&ir_bytes[align4(trailers[0] + needle_len)..]).unwrap();
    assert_eq!(
        layer_entries
            .iter()
            .find(|e| e.name == "usr/bin/cprxd")
            .expect("cprxd binary in layer CPIO")
            .mode,
        CPIO_MODE_REG_EXEC
    );
    assert_eq!(
        layer_entries
            .iter()
            .find(|e| e.name == "etc/mzd/services.d/cprxd.toml")
            .expect("cprxd service manifest in layer CPIO")
            .mode,
        CPIO_MODE_REG_RO
    );
    assert!(
        layer_entries
            .iter()
            .any(|e| e.name == "etc/mzd/wifi-ssid" && e.mode == CPIO_MODE_REG_RO)
    );

    let guest_entries = parse_newc_entries(&ir_bytes[align4(trailers[1] + needle_len)..]).unwrap();
    assert!(
        guest_entries
            .iter()
            .any(|e| e.name == "usr/bin/demo-guest" && e.mode == CPIO_MODE_REG_EXEC)
    );
    assert!(
        guest_entries
            .iter()
            .any(|e| e.name == "usr/share/demo-guest/shaders/ui.frag")
    );
    assert!(
        !guest_entries.iter().any(|e| e.name.ends_with(".sh")),
        "guest overlay must contain zero shell scripts"
    );
    let guest_toml_entry = guest_entries
        .iter()
        .find(|e| e.name == "etc/mzd/guest.toml")
        .expect("guest.toml in overlay");
    let toml_text = std::str::from_utf8(guest_toml_entry.data).unwrap();
    assert!(
        toml_text.contains("entrypoint = \"/usr/bin/demo-guest\"")
            && toml_text.contains("\"--cmu\""),
        "expected direct rootfs entrypoint and args in guest.toml, got: {toml_text}"
    );
}

#[test]
fn pack_rejects_tampered_layer_and_protected_layer1_overwrite() {
    let tmp = TempDir::new("layer-fail-closed");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "schema = 1\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[[layers]]\nid = \"evil\"\n",
    )
    .unwrap();

    // 1. Layer attempting to overwrite protected Layer-1 binaries/scripts MUST fail closed!
    for protected_target in [
        "bin/mzdd",
        "bin/sh",
        "bin/ash",
        "usr/bin/mzd-vpu",
        "usr/bin/mzd-check",
        "etc/mzd-sysroot",
    ] {
        let prot_bytes =
            build_ustar_tar_with_modes(&[(protected_target, 0o755, &make_arm32_elf(128))]);
        let prot_path = tmp.path().join("prot.tar");
        fs::write(&prot_path, &prot_bytes).unwrap();
        let prot_lock = tmp.path().join("prot.lock");
        write_lock_for_bundle_and_layers(
            &base_tar,
            "0.2.0",
            "sd-only",
            &[("evil".to_string(), prot_path.clone())],
            &prot_lock,
        )
        .unwrap();
        let mut opts = default_pack_opts(
            guest_dir.clone(),
            guest_toml.clone(),
            prot_lock,
            base_tar.clone(),
            tmp.path().join("out-prot"),
        );
        opts.layer_overrides.insert("evil".to_string(), prot_path);
        let prot_err = pack_guest(&opts).unwrap_err();
        assert!(
            prot_err.to_string().contains("protected Layer-1"),
            "expected `{protected_target}` rejected, got: {prot_err}"
        );
    }

    // 2. Tampered layer SHA-256 MUST fail closed BEFORE parsing tar!
    let evil_layer_bytes = build_ustar_tar_with_modes(&[("bin/mzdd", 0o755, &make_arm32_elf(128))]);
    let evil_layer_path = tmp.path().join("evil.tar");
    fs::write(&evil_layer_path, &evil_layer_bytes).unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle_and_layers(
        &base_tar,
        "0.2.0",
        "sd-only",
        &[("evil".to_string(), evil_layer_path.clone())],
        &lock_path,
    )
    .unwrap();
    let mut tampered = evil_layer_bytes;
    tampered[0] ^= 0xFF;
    fs::write(&evil_layer_path, tampered).unwrap();
    let mut tamper_opts = default_pack_opts(
        guest_dir,
        guest_toml,
        lock_path,
        base_tar,
        tmp.path().join("out-tamper"),
    );
    tamper_opts
        .layer_overrides
        .insert("evil".to_string(), evil_layer_path);
    let err2 = pack_guest(&tamper_opts).unwrap_err();
    assert!(
        err2.to_string().contains("SHA-256 mismatch"),
        "expected layer SHA-256 mismatch, got: {err2}"
    );
}

#[test]
fn pack_rejects_duplicate_cpio_entry_path_between_rootfs_and_entrypoint() {
    let tmp = TempDir::new("layer-dup-cpio");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let dup_guest = tmp.path().join("dup-guest");
    fs::create_dir_all(dup_guest.join("rootfs/bin")).unwrap();
    fs::write(dup_guest.join("app"), make_arm32_elf(256)).unwrap();
    fs::write(dup_guest.join("rootfs/bin/mzd-guest"), make_arm32_elf(256)).unwrap();
    let dup_toml = dup_guest.join("mzd-guest.toml");
    fs::write(
        &dup_toml,
        "schema = 1\nid = \"dup\"\nname = \"Dup\"\nentrypoint = \"app\"\nrootfs = \"rootfs\"\n",
    )
    .unwrap();
    let dup_lock = dup_guest.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &dup_lock).unwrap();
    let dup_err = pack_guest(&default_pack_opts(
        dup_guest,
        dup_toml,
        dup_lock,
        base_tar,
        tmp.path().join("out-dup"),
    ))
    .unwrap_err();
    assert!(
        dup_err.to_string().contains("duplicate CPIO entry path"),
        "expected duplicate CPIO path rejection, got: {dup_err}"
    );
}

fn make_mock_base_tar_with_manifest(
    dir: &Path,
    kit_ver: &str,
    profile: &str,
    schema_version: u32,
) -> PathBuf {
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    let dtb_len = dtb.len() as u32;
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&dtb_len.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes()); // off_dt_struct
    dtb[12..16].copy_from_slice(&56u32.to_be_bytes()); // off_dt_strings
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes()); // off_mem_rsvmap
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes()); // version = 17
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes()); // last_comp_version = 16
    dtb[32..36].copy_from_slice(&0u32.to_be_bytes()); // size_dt_strings
    dtb[36..40].copy_from_slice(&16u32.to_be_bytes()); // size_dt_struct
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes()); // FDT_BEGIN_NODE ""
    dtb[44..48].copy_from_slice(&0u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes()); // FDT_END_NODE
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes()); // FDT_END
    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: b"base",
    }])
    .unwrap();
    let manifest_json = format!(
        "{{\n  \"arch\": \"armv7-unknown-linux-gnueabihf\",\n  \"board\": \"mazda-gen1\",\n  \"components\": {{\n    \"zimage\": {{ \"path\": \"zImage\", \"kit_version\": \"ignored-nested\" }}\n  }},\n  \"kit_version\": \"{kit_ver}\",\n  \"profile\": \"{profile}\",\n  \"schema_version\": {schema_version}\n}}\n"
    );

    let z_sha = Sha256::hash_bytes(&zimage).to_hex();
    let d_sha = Sha256::hash_bytes(&dtb).to_hex();
    let i_sha = Sha256::hash_bytes(&base_cpio).to_hex();
    let m_sha = Sha256::hash_bytes(manifest_json.as_bytes()).to_hex();
    let sums = format!(
        "{d_sha}  dtb/imx6q-mazda-cmu.dtb\n{i_sha}  initramfs/base.cpio\n{m_sha}  manifest.json\n{z_sha}  zImage\n"
    );
    let prefix = format!("mzd-kit-base-{kit_ver}");
    let tar_bytes = build_ustar_tar(&[
        (&format!("{prefix}/SHA256SUMS"), sums.as_bytes()),
        (&format!("{prefix}/dtb/imx6q-mazda-cmu.dtb"), &dtb),
        (&format!("{prefix}/initramfs/base.cpio"), &base_cpio),
        (&format!("{prefix}/manifest.json"), manifest_json.as_bytes()),
        (&format!("{prefix}/zImage"), &zimage),
    ]);
    let bundle_path = dir.join(format!("mzd-kit-base-{kit_ver}.tar"));
    fs::write(&bundle_path, tar_bytes).unwrap();
    bundle_path
}

#[test]
fn explicit_manifest_binary_and_cli_override_fail_closed_when_missing() {
    let tmp = TempDir::new("binary-dx");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);

    // 1. Unsafe [guest] binary values MUST fail closed at parse time
    for bad_bin in ["../target/app", "/abs/path/app", "a\\b", ""] {
        assert!(
            parse_guest_manifest(&format!(
                "schema = 1\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{bad_bin}\"\n"
            ))
            .is_err(),
            "expected unsafe binary `{bad_bin}` rejected"
        );
    }

    // 2. Cargo-style [guest] binary = "target/armv7-unknown-linux-gnueabihf/release/amber-os"
    let guest_dir = tmp.path().join("amber-os");
    let rel_bin = "target/armv7-unknown-linux-gnueabihf/release/amber-os";
    fs::create_dir_all(guest_dir.join("target/armv7-unknown-linux-gnueabihf/release")).unwrap();
    fs::write(guest_dir.join(rel_bin), make_arm32_elf(1024)).unwrap();

    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        format!(
            "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{rel_bin}\"\n\n[runtime]\nprotocol_version = 1\n"
        ),
    )
    .unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "fastboot-emmc-boot1", &lock_path).unwrap();

    let report = pack_guest(&default_pack_opts(
        guest_dir.clone(),
        guest_toml.clone(),
        lock_path.clone(),
        base_tar.clone(),
        tmp.path().join("out-manifest-bin"),
    ))
    .expect("pack using [guest] binary");
    assert_eq!(report.guest_id, "amber-os");
    assert!(report.compat_warnings.is_empty());

    // 3. When [guest] binary is missing, MUST fail closed (never silently fall back to stale ./amber-os)
    fs::remove_file(guest_dir.join(rel_bin)).unwrap();
    fs::write(guest_dir.join("amber-os"), make_arm32_elf(512)).unwrap();
    let msg = pack_guest(&default_pack_opts(
        guest_dir.clone(),
        guest_toml.clone(),
        lock_path.clone(),
        base_tar.clone(),
        tmp.path().join("out-missing-explicit"),
    ))
    .unwrap_err()
    .to_string();
    assert!(msg.contains("Tried:"), "expected Tried list, got: {msg}");
    assert!(
        msg.contains(rel_bin),
        "expected exact path tried, got: {msg}"
    );
    assert!(
        msg.contains("--binary"),
        "expected --binary fix hint, got: {msg}"
    );

    // 4. CLI --binary override works even to an out-of-tree binary and overrides [guest] binary
    let ext_bin = tmp.path().join("external-amber-os");
    fs::write(&ext_bin, make_arm32_elf(2048)).unwrap();
    let mut ov_opts = default_pack_opts(
        guest_dir,
        guest_toml,
        lock_path,
        base_tar,
        tmp.path().join("out-cli-override"),
    );
    ov_opts.binary_override = Some(ext_bin);
    let rep_override = pack_guest(&ov_opts).expect("pack using CLI --binary override");
    assert_eq!(rep_override.guest_id, "amber-os");
}

#[test]
fn default_binary_lookup_hints_and_rootfs_conflict_fail_closed() {
    let tmp = TempDir::new("binary-dx-hints");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);

    // 1. Default lookup (no binary, no --binary) missing error lists exact tried paths + all 3 fixes
    let bare_dir = tmp.path().join("bare-guest");
    fs::create_dir_all(&bare_dir).unwrap();
    let bare_toml = bare_dir.join("mzd-guest.toml");
    fs::write(
        &bare_toml,
        "[guest]\nid = \"bare\"\nname = \"Bare\"\nentrypoint = \"/usr/bin/bare\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let bare_lock = bare_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &bare_lock).unwrap();
    let bare_err = pack_guest(&default_pack_opts(
        bare_dir.clone(),
        bare_toml,
        bare_lock,
        base_tar.clone(),
        tmp.path().join("out-bare"),
    ))
    .unwrap_err()
    .to_string();
    assert!(bare_err.contains("Tried:"), "got: {bare_err}");
    assert!(
        bare_err.contains(&bare_dir.join("bare").display().to_string()),
        "expected staged path tried, got: {bare_err}"
    );
    assert!(bare_err.contains("binary = \""), "got: {bare_err}");
    assert!(bare_err.contains("--binary "), "got: {bare_err}");

    // 2. Conflict between [guest] rootfs containing entrypoint and explicit --binary MUST fail closed
    let ext_bin = tmp.path().join("external-amber-os");
    fs::write(&ext_bin, make_arm32_elf(2048)).unwrap();
    let conflict_dir = tmp.path().join("conflict-guest");
    fs::create_dir_all(conflict_dir.join("rootfs/usr/bin")).unwrap();
    fs::write(
        conflict_dir.join("rootfs/usr/bin/demo"),
        make_arm32_elf(256),
    )
    .unwrap();
    let conflict_toml = conflict_dir.join("mzd-guest.toml");
    fs::write(
        &conflict_toml,
        "[guest]\nid = \"demo\"\nname = \"Demo\"\nentrypoint = \"/usr/bin/demo\"\nrootfs = \"rootfs\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let conflict_lock = conflict_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.2.0", "sd-only", &conflict_lock).unwrap();
    let mut conflict_opts = default_pack_opts(
        conflict_dir,
        conflict_toml,
        conflict_lock,
        base_tar,
        tmp.path().join("out-conflict"),
    );
    conflict_opts.binary_override = Some(ext_bin);
    let conflict_err = pack_guest(&conflict_opts).unwrap_err().to_string();
    assert!(
        conflict_err.contains("conflicts with explicit binary"),
        "expected rootfs/binary conflict error, got: {conflict_err}"
    );
}

#[test]
fn version_compatibility_matrix_and_lock_drift_warnings() {
    use mzd_pack::check_lock_bundle_compatibility;
    use mzd_pack::compat::parse_base_manifest_json;

    let tmp = TempDir::new("compat");

    // 1. manifest.json parser ignores nested object fields and extracts top-level metadata cleanly
    let parsed_meta = parse_base_manifest_json(
        r#"{
          "board": "mazda-gen1",
          "components": { "zimage": { "kit_version": "9.9.9", "profile": "wrong" } },
          "kit_version": "0.2.0",
          "profile": "fastboot-emmc-boot1",
          "schema_version": 1
        }"#,
    );
    assert_eq!(parsed_meta.kit_version.as_deref(), Some("0.2.0"));
    assert_eq!(parsed_meta.profile.as_deref(), Some("fastboot-emmc-boot1"));
    assert_eq!(parsed_meta.board.as_deref(), Some("mazda-gen1"));
    assert_eq!(parsed_meta.schema_version, Some(1));

    // 2. Known-good PROTOCOL_V1 matrix: mzd-kit-base 0.2.0 + mzd-protocol 0.3.0 + mzd-dmabuf-egl 0.3.0 -> ZERO warnings!
    let base_020 = make_mock_base_tar_with_manifest(tmp.path(), "0.2.0", "fastboot-emmc-boot1", 1);
    let guest_dir = tmp.path().join("good-guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("good"), make_arm32_elf(512)).unwrap();
    fs::write(
        guest_dir.join("Cargo.toml"),
        "[package]\nname = \"good\"\nversion = \"0.1.0\"\n[dependencies]\nmzd-protocol = \"0.3\"\n",
    )
    .unwrap();
    fs::write(
        guest_dir.join("Cargo.lock"),
        concat!(
            "version = 4\n\n",
            "[[package]]\nname = \"mzd-protocol\"\nversion = \"0.3.0\"\n\n",
            "[[package]]\nname = \"mzd-dmabuf-egl\"\nversion = \"0.3.0\"\n",
        ),
    )
    .unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"good\"\nname = \"Good\"\nentrypoint = \"/usr/bin/good\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock_ok = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_020, "0.2.0", "fastboot-emmc-boot1", &lock_ok).unwrap();

    let rep_ok = pack_guest(&default_pack_opts(
        guest_dir.clone(),
        guest_toml.clone(),
        lock_ok,
        base_020.clone(),
        tmp.path().join("out-ok"),
    ))
    .unwrap();
    assert!(
        rep_ok.compat_warnings.is_empty(),
        "mzd-kit-base 0.2.0 + mzd-protocol 0.3.0 MUST have 0 warnings, got: {:?}",
        rep_ok.compat_warnings
    );

    // 3. Lockfile claiming kit_version 0.3.0 & profile sd-only against 0.2.0 fastboot tarball -> warns on BOTH!
    let lock_drift = guest_dir.join("drift.lock");
    let drift_parsed = write_lock_for_bundle(&base_020, "0.3.0", "sd-only", &lock_drift).unwrap();
    let lock_warns = check_lock_bundle_compatibility(&base_020, &drift_parsed);
    assert!(
        lock_warns
            .iter()
            .any(|w| w.code == "LOCK_BASE_VERSION_MISMATCH"),
        "expected LOCK_BASE_VERSION_MISMATCH, got: {lock_warns:?}"
    );
    assert!(
        lock_warns
            .iter()
            .any(|w| w.code == "LOCK_BASE_PROFILE_MISMATCH"),
        "expected LOCK_BASE_PROFILE_MISMATCH, got: {lock_warns:?}"
    );

    let rep_drift = pack_guest(&default_pack_opts(
        guest_dir,
        guest_toml,
        lock_drift,
        base_020,
        tmp.path().join("out-drift"),
    ))
    .unwrap();
    assert!(
        rep_drift
            .compat_warnings
            .iter()
            .any(|w| w.code == "LOCK_BASE_VERSION_MISMATCH")
    );
    assert!(
        rep_drift
            .compat_warnings
            .iter()
            .any(|w| w.code == "LOCK_BASE_PROFILE_MISMATCH")
    );
}

#[test]
fn version_compatibility_policy_and_cli_stderr_warnings() {
    use mzd_pack::compat::{
        BaseManifestMeta, CargoSdkDeps, CompatCheckInput, SemVer, check_compatibility,
    };

    // 1. Direct policy unit checks: pre-v1 base/crate, newer minor, and major mismatch
    let pre_v1_base = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 3, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.1.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: None,
    });
    assert!(pre_v1_base.iter().any(|w| w.code == "BASE_PRE_PROTOCOL_V1"));

    let pre_v1_crate = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 3, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.2.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["0.1.0".to_string()],
            mzd_dmabuf_egl: vec![],
            mzd_display: vec![],
        }),
    });
    assert!(
        pre_v1_crate
            .iter()
            .any(|w| w.code == "CRATE_PRE_PROTOCOL_V1")
    );

    let future_major = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 3, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.2.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["1.0.0".to_string()],
            mzd_dmabuf_egl: vec!["0.4.0".to_string()],
            mzd_display: vec!["0.3.0".to_string()],
        }),
    });
    assert!(
        future_major
            .iter()
            .any(|w| w.code == "CRATE_MAJOR_MISMATCH")
    );
    assert!(
        future_major
            .iter()
            .any(|w| w.code == "CRATE_NEWER_THAN_TOOL")
    );
    assert!(
        !future_major
            .iter()
            .any(|w| w.message.contains("mzd-display")),
        "mzd-display 0.3.0 should not warn: {future_major:?}"
    );
}

#[test]
fn version_compatibility_cli_lock_and_pack_emit_stderr_warnings() {
    let tmp = TempDir::new("compat-cli");
    let pack_bin = env!("CARGO_BIN_EXE_mzd-pack");
    let cli_dir = tmp.path().join("cli-e2e");
    fs::create_dir_all(&cli_dir).unwrap();
    let base_for_cli =
        make_mock_base_tar_with_manifest(&cli_dir, "0.2.0", "fastboot-emmc-boot1", 1);
    let cli_lock = cli_dir.join("mzd-kit.lock");
    let lock_out = std::process::Command::new(pack_bin)
        .args([
            "lock",
            "--base",
            base_for_cli.to_str().unwrap(),
            "--kit-version",
            "0.3.0",
            "--profile",
            "fastboot-emmc-boot1",
            "--out",
            cli_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(lock_out.status.success());
    let lock_stderr = String::from_utf8_lossy(&lock_out.stderr);
    assert!(
        lock_stderr.contains("MZD_COMPAT_WARN: [LOCK_BASE_VERSION_MISMATCH]"),
        "expected lock compat warning on stderr, got: {lock_stderr}"
    );

    let cli_bin = cli_dir.join("custom-out-of-tree-guest");
    fs::write(&cli_bin, make_arm32_elf(1024)).unwrap();
    let cli_manifest = cli_dir.join("mzd-guest.toml");
    fs::write(
        &cli_manifest,
        "[guest]\nid = \"cli-guest\"\nname = \"CLI Guest\"\nentrypoint = \"/usr/bin/cli-guest\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let pack_out = std::process::Command::new(pack_bin)
        .args([
            "pack",
            "--guest",
            cli_manifest.to_str().unwrap(),
            "--lock",
            cli_lock.to_str().unwrap(),
            "--base",
            base_for_cli.to_str().unwrap(),
            "--binary",
            cli_bin.to_str().unwrap(),
            "--out",
            cli_dir.join("dist").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        pack_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    assert!(String::from_utf8_lossy(&pack_out.stdout).contains("MZD_PACK_OK:"));
    assert!(
        String::from_utf8_lossy(&pack_out.stderr)
            .contains("MZD_COMPAT_WARN: [LOCK_BASE_VERSION_MISMATCH]"),
        "stderr: {}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
}

#[test]
fn guest_launcher_execs_directly_without_sandbox_and_runtime_mzdd_controls_disable_marker() {
    let tmp = TempDir::new("mzdd-opt-out");
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app"), make_arm32_elf(256)).unwrap();

    // 1. Legacy `[permissions]` sandbox section is rejected fail-closed (full Linux root freedom).
    let raw_legacy_perms = "[guest]\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[runtime]\nprotocol_version = 1\n\n[permissions]\nsystem_time = true\n";
    assert!(
        parse_guest_manifest(raw_legacy_perms).is_err(),
        "removed [permissions] sandbox section must be rejected"
    );

    // 2. Default (`[runtime] mzdd` omitted -> true): direct `exec`, zero `mzdctl exec-guest`,
    //    and NO `etc/mzd/mzdd-disabled` marker staged.
    let raw_default = "[guest]\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[runtime]\nprotocol_version = 1\n";
    let parsed_default = parse_guest_manifest(raw_default).unwrap();
    assert!(parsed_default.mzdd_enabled);
    let cpio_default = mzd_pack::build_guest_overlay_cpio(
        &guest_dir,
        &parsed_default,
        raw_default.as_bytes(),
        false,
    )
    .unwrap();
    let entries_default = parse_newc_entries(&cpio_default).unwrap();
    assert!(
        entries_default.iter().any(|e| e.name == "bin/mzd-guest")
            && entries_default
                .iter()
                .any(|e| e.name == "etc/mzd/guest.toml"),
        "default overlay must stage bin/mzd-guest and etc/mzd/guest.toml"
    );
    assert!(
        !entries_default.iter().any(|e| e.name.ends_with(".sh")),
        "default overlay must contain zero shell launcher scripts"
    );
    assert!(
        !entries_default
            .iter()
            .any(|e| e.name == "etc/mzd/mzdd-disabled"),
        "default overlay must not stage etc/mzd/mzdd-disabled"
    );

    // 3. Explicit `[runtime] mzdd = false`: stages `etc/mzd/mzdd-disabled` regular marker file.
    let raw_disabled = "[guest]\nid = \"app\"\nname = \"App\"\nentrypoint = \"app\"\n\n[runtime]\nprotocol_version = 1\nmzdd = false\n";
    let parsed_disabled = parse_guest_manifest(raw_disabled).unwrap();
    assert!(!parsed_disabled.mzdd_enabled);
    let cpio_disabled = mzd_pack::build_guest_overlay_cpio(
        &guest_dir,
        &parsed_disabled,
        raw_disabled.as_bytes(),
        false,
    )
    .unwrap();
    let entries_disabled = parse_newc_entries(&cpio_disabled).unwrap();
    let marker = entries_disabled
        .iter()
        .find(|e| e.name == "etc/mzd/mzdd-disabled")
        .expect("mzdd = false must stage etc/mzd/mzdd-disabled");
    assert!(!marker.data.is_empty());

    // 4. Protected path guard prevents rootfs/layer spoofing of `etc/mzd/mzdd-disabled`.
    assert!(mzd_pack::validate_overlay_target_path("etc/mzd/mzdd-disabled").is_err());
}

#[test]
fn p1_6_pack_live_usb_emits_kexec_module_version_and_canonical_board() {
    let tmp = TempDir::new("p1-6-kexec-ko");
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&64u32.to_be_bytes());
    let initramfs = build_newc_archive(&[CpioEntry {
        name: "init",
        mode: CPIO_MODE_REG_EXEC,
        data: b"#!/bin/sh\n",
    }])
    .unwrap();
    let kexec_ko = make_arm32_elf(1024);
    let sums = format!(
        "{}  dtb/imx6q-mazda-cmu.dtb\n{}  initramfs/initramfs-hw11.cpio\n{}  kexec/oc_kexec_jump-hw11.ko\n{}  zImage\n",
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(&initramfs).to_hex(),
        Sha256::hash_bytes(&kexec_ko).to_hex(),
        Sha256::hash_bytes(&zimage).to_hex(),
    );
    let tar = build_ustar_tar(&[
        ("mzd-kit-base-0.4.0/zImage", &zimage),
        ("mzd-kit-base-0.4.0/dtb/imx6q-mazda-cmu.dtb", &dtb),
        (
            "mzd-kit-base-0.4.0/initramfs/initramfs-hw11.cpio",
            &initramfs,
        ),
        ("mzd-kit-base-0.4.0/kexec/oc_kexec_jump-hw11.ko", &kexec_ko),
        ("mzd-kit-base-0.4.0/SHA256SUMS", sums.as_bytes()),
    ]);
    let base_tar = tmp.path().join("mzd-kit-base-0.4.0.tar");
    fs::write(&base_tar, &tar).unwrap();

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("hello"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"hello\"\nname = \"Hello\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "sd-only", &lock).unwrap();

    let out = tmp.path().join("out-live");
    let rep = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("pack_guest with kexec_ko");

    let live_dir = rep.live_usb_dir.expect("live_usb_dir");
    assert_eq!(
        fs::read(live_dir.join("oc_kexec_jump-hw11.ko")).unwrap(),
        kexec_ko
    );
    let toml_txt = fs::read_to_string(live_dir.join("cmu-boot.toml")).unwrap();
    assert!(toml_txt.contains("board = \"mazda-gen1-imx6q\""));
    assert!(toml_txt.contains("version = \"0.5.0\""));
    assert!(toml_txt.contains("kexec_module = \"oc_kexec_jump-hw11.ko\""));
    let expected_ko_sha = Sha256::hash_bytes(&kexec_ko).to_hex();
    assert!(toml_txt.contains(&format!("kexec_module = \"{expected_ko_sha}\"")));
    let sha_txt = fs::read_to_string(live_dir.join("SHA256SUMS")).unwrap();
    assert!(sha_txt.contains("oc_kexec_jump-hw11.ko"));

    let verified = verify_live_usb_dir(&live_dir).expect("verify_live_usb_dir with kexec_module");
    assert_eq!(
        verified.kexec_module.as_deref(),
        Some(Path::new("oc_kexec_jump-hw11.ko"))
    );

    // Tampering kexec_module MUST fail verify_live_usb_dir closed!
    fs::write(live_dir.join("oc_kexec_jump-hw11.ko"), b"tampered").unwrap();
    assert!(verify_live_usb_dir(&live_dir).is_err());
}

#[test]
fn pack_guest_and_verify_single_fat32_rootfs_tar_dir_and_tar_modes() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new("pack-rootfs-tar");
    let base_tar = make_mock_base_tar(tmp.path(), 1024);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("hello"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"hello\"\nname = \"Hello\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

    // Prepare OS rootfs dir with executable /init + POSIX symlinks (preserved inside FAT32 rootfs.tar!)
    let rf_dir = tmp.path().join("os-rootfs");
    fs::create_dir_all(rf_dir.join("bin")).unwrap();
    fs::write(rf_dir.join("init"), b"#!/bin/sh\nexec /bin/busybox sh\n").unwrap();
    fs::set_permissions(rf_dir.join("init"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(rf_dir.join("bin/busybox"), b"ELF-BB").unwrap();
    symlink("busybox", rf_dir.join("bin/sh")).unwrap();

    // 1. Pack with --rootfs-dir -> emits rootfs.tar + SHA256SUMS entry & verifies cleanly!
    let out1 = tmp.path().join("out-from-dir");
    let rep1 = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out1.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: Some(rf_dir.clone()),
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("pack_guest with rootfs_dir");
    let live1 = rep1.live_usb_dir.expect("live_usb_dir");
    let packed_tar = live1.join("rootfs.tar");
    assert!(packed_tar.is_file());
    let tar_sha = rep1.rootfs_tar_sha256.expect("rootfs_tar_sha256");
    assert!(rep1.rootfs_tar_bytes.unwrap_or(0) >= 1536);
    let sums1 = fs::read_to_string(live1.join("SHA256SUMS")).unwrap();
    assert!(sums1.contains(&format!("{}  rootfs.tar", tar_sha.to_hex())));
    verify_live_usb_dir(&live1).expect("verify_live_usb_dir with rootfs.tar");

    // 2. Pack with --rootfs-tar (prebuilt tar) -> identical SHA-256 & verifies cleanly!
    let out2 = tmp.path().join("out-from-tar");
    let rep2 = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out2.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: Some(packed_tar.clone()),
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("pack_guest with rootfs_tar");
    assert_eq!(rep2.rootfs_tar_sha256, Some(tar_sha));
    let live2 = rep2.live_usb_dir.expect("live2");
    verify_live_usb_dir(&live2).expect("verify_live_usb_dir from prebuilt tar");

    // 3. Tampering rootfs.tar MUST fail verify_live_usb_dir closed!
    let mut raw = fs::read(live2.join("rootfs.tar")).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0xff;
    fs::write(live2.join("rootfs.tar"), &raw).unwrap();
    assert!(verify_live_usb_dir(&live2).is_err());

    // 4. Both --rootfs-dir and --rootfs-tar MUST fail closed!
    assert!(
        pack_guest(&PackOptions {
            guest_dir: guest_dir.clone(),
            guest_manifest_path: guest_toml.clone(),
            lock_path: lock.clone(),
            binary_override: None,
            base_bundle_override: Some(base_tar.clone()),
            layer_overrides: BTreeMap::new(),
            out_dir: tmp.path().join("out-both-err"),
            format: OutputFormat::LiveUsb,
            rootfs_dir: Some(rf_dir),
            rootfs_tar: Some(packed_tar),
            stage1_bin: None,
            stage2_overlay: None,
            slot_initramfs: None,
            allow_host_binary: false,
            allow_bench_cmdline: false,
            allow_live_only_no_rootfs: false,
        })
        .is_err()
    );
}

#[test]
fn pack_guest_never_emits_retired_mzd_boot_initramfs_and_cli_rejects_retired_flags() {
    let tmp = TempDir::new("no-mb-ir");
    let base_tar = make_mock_base_tar(tmp.path(), 1024);

    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("hello"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"hello\"\nname = \"Hello\"\nversion = \"0.5.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"hello\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

    // 1. Packing with `--rootfs-dir` MUST NOT emit any `mzd-boot-*` initramfs file (-8.35 MiB stick savings!).
    let rf_dir = tmp.path().join("os-rootfs");
    fs::create_dir_all(&rf_dir).unwrap();
    fs::write(rf_dir.join("init"), b"#!/bin/sh\n").unwrap();
    let out = tmp.path().join("out-rootfs");
    let rep = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out,
        format: OutputFormat::LiveUsb,
        rootfs_dir: Some(rf_dir),
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("pack_guest with rootfs_dir");
    let live = rep.live_usb_dir.expect("live_usb_dir");
    let verified = verify_live_usb_dir(&live).expect("verify_live_usb_dir");
    assert_eq!(verified.id.as_deref(), Some("hello"));
    assert_eq!(verified.rootfs_tar_sha256, rep.rootfs_tar_sha256);
    let toml_txt = fs::read_to_string(live.join("cmu-boot.toml")).unwrap();
    assert!(!toml_txt.contains("mzd_boot_initramfs"));
    assert!(toml_txt.contains("id = \"hello\""));
    assert!(toml_txt.contains(&format!(
        "rootfs_tar = \"{}\"",
        rep.rootfs_tar_sha256.unwrap().to_hex()
    )));
    let sums = fs::read_to_string(live.join("SHA256SUMS")).unwrap();
    assert!(!sums.contains("mzd-boot-"));
    assert!(!live.join("mzd-boot-base.cpio").exists());

    // 2. CLI MUST reject retired `--format split-toob`, `--format both`, and `--mzd-boot-initramfs` fail-closed!
    let pack_bin = env!("CARGO_BIN_EXE_mzd-pack");
    for bad_args in [
        vec!["pack", "--format", "split-toob", "--out", "/tmp/unused"],
        vec!["pack", "--format", "both", "--out", "/tmp/unused"],
        vec![
            "pack",
            "--mzd-boot-initramfs",
            "/tmp/ir.cpio.zst",
            "--out",
            "/tmp/unused",
        ],
    ] {
        let res = std::process::Command::new(pack_bin)
            .args(&bad_args)
            .output()
            .unwrap();
        assert!(
            !res.status.success(),
            "expected retired CLI args {bad_args:?} to fail closed"
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains("retired"),
            "expected explicit retirement error for {bad_args:?}, got: {stderr}"
        );
    }
}

struct TwoStageFixture {
    _tmp: TempDir,
    base_tar: PathBuf,
    guest_dir: PathBuf,
    guest_toml: PathBuf,
    lock: PathBuf,
    rootfs_dir: PathBuf,
    stage1_bytes: Vec<u8>,
    s1_path: PathBuf,
    ov_bytes: Vec<u8>,
    ov_path: PathBuf,
}

impl TwoStageFixture {
    fn new(tag: &str) -> Self {
        use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;
        let tmp = TempDir::new(tag);
        let base_tar = make_mock_base_tar(tmp.path(), 1024);
        let guest_dir = tmp.path().join("guest");
        fs::create_dir_all(&guest_dir).unwrap();
        fs::write(guest_dir.join("app.arm"), make_arm32_elf(256)).unwrap();
        let guest_toml = guest_dir.join("mzd-guest.toml");
        fs::write(
            &guest_toml,
            "[guest]\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"2.0.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"app.arm\"\n\n[runtime]\nprotocol_version = 1\n",
        )
        .unwrap();
        let lock = tmp.path().join("mzd-kit.lock");
        write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

        let stage1_bytes = build_synthetic_mzd1_image(0, 4, 0, 1, b"STAGE1_PAYLOAD_OK");
        let s1_path = tmp.path().join("mzd-stage1.bin");
        fs::write(&s1_path, &stage1_bytes).unwrap();

        let mut ov_bytes = vec![0x1f, 0x8b, 0x08, 0x00];
        ov_bytes.extend_from_slice(&[0x42u8; 256]);
        let ov_path = tmp.path().join("stage2-overlay.cpio.gz");
        fs::write(&ov_path, &ov_bytes).unwrap();

        let rootfs_dir = tmp.path().join("rootfs");
        fs::create_dir_all(rootfs_dir.join("etc")).unwrap();
        fs::write(rootfs_dir.join("etc/os-release"), b"NAME=Greenlight\n").unwrap();

        Self {
            _tmp: tmp,
            base_tar,
            guest_dir,
            guest_toml,
            lock,
            rootfs_dir,
            stage1_bytes,
            s1_path,
            ov_bytes,
            ov_path,
        }
    }

    fn base_opts(&self, out_name: &str) -> PackOptions {
        let mut opts = default_pack_opts(
            self.guest_dir.clone(),
            self.guest_toml.clone(),
            self.lock.clone(),
            self.base_tar.clone(),
            self._tmp.path().join(out_name),
        );
        opts.rootfs_dir = Some(self.rootfs_dir.clone());
        opts.stage1_bin = Some(self.s1_path.clone());
        opts.stage2_overlay = Some(self.ov_path.clone());
        opts
    }
}

#[test]
fn two_stage_pack_verifies_mzd1_stage2_overlay_and_zstd_lz4_slot_initramfs() {
    use mzd_boot_kexec::kexec::verify_os_bundle;
    use std::path::Path;

    let fx = TwoStageFixture::new("two-stage-pack");
    let mut slot_ir_bytes = vec![0x28, 0xb5, 0x2f, 0xfd];
    slot_ir_bytes.extend_from_slice(&[0x24u8; 256]);
    let si_path = fx._tmp.path().join("slot-initramfs.cpio.zst");
    fs::write(&si_path, &slot_ir_bytes).unwrap();

    let mut opts = fx.base_opts("out-two-stage");
    let out_ok = opts.out_dir.clone();
    opts.slot_initramfs = Some(si_path);
    let rep = pack_guest(&opts).expect("two-stage pack must succeed");

    assert_eq!(rep.stage1_bin_bytes, Some(fx.stage1_bytes.len()));
    assert_eq!(rep.stage1_version.as_deref(), Some("0.4.0"));
    assert_eq!(rep.stage2_overlay_bytes, Some(fx.ov_bytes.len()));
    assert_eq!(rep.slot_initramfs_bytes, Some(slot_ir_bytes.len()));
    assert!(rep.rootfs_tar_sha256.is_some());

    // Verify round-trip via BOTH mzd-pack::verify_live_usb_dir AND mzd-boot-kexec::verify_os_bundle!
    let verified = verify_live_usb_dir(&out_ok).expect("mzd-pack verify");
    assert_eq!(
        verified.stage1_bin.as_deref(),
        Some(Path::new("mzd-stage1.bin"))
    );
    assert_eq!(
        verified.stage2_overlay.as_deref(),
        Some(Path::new("stage2-overlay.cpio.gz"))
    );
    assert_eq!(
        verified.slot_initramfs.as_deref(),
        Some(Path::new("slot-initramfs.cpio.zst"))
    );
    assert_eq!(verified.mzd_boot_version.as_deref(), Some("0.4.0"));
    assert_eq!(verified.rootfs_tar_sha256, rep.rootfs_tar_sha256);

    let kexec_rep = verify_os_bundle(&out_ok).expect("mzd-boot-kexec verify_os_bundle");
    assert_eq!(kexec_rep.stage1_version.as_deref(), Some("0.4.0"));
    assert!(kexec_rep.stage1_bin_sha256.is_some());
    assert!(kexec_rep.stage2_overlay_sha256.is_some());
    assert!(kexec_rep.slot_initramfs_sha256.is_some());

    let sums = fs::read_to_string(out_ok.join("SHA256SUMS")).unwrap();
    assert!(sums.contains("  mzd-stage1.bin\n"), "{sums}");
    assert!(sums.contains("  stage2-overlay.cpio.gz\n"), "{sums}");
    assert!(sums.contains("  slot-initramfs.cpio.zst\n"), "{sums}");
    assert!(sums.contains("  rootfs.tar\n"), "{sums}");

    // Valid LZ4-legacy (`02 21 4c 18`) slot_initramfs packs to `slot-initramfs.cpio.lz4`
    let lz4_slot_ir_path = fx._tmp.path().join("slot-initramfs.cpio.lz4");
    let mut lz4_bytes = vec![0x02, 0x21, 0x4c, 0x18];
    lz4_bytes.extend_from_slice(&[0u8; 32]);
    fs::write(&lz4_slot_ir_path, &lz4_bytes).unwrap();
    let mut lz4_opts = fx.base_opts("out-lz4-slot-ir");
    let lz4_out = lz4_opts.out_dir.clone();
    lz4_opts.slot_initramfs = Some(lz4_slot_ir_path);
    let lz4_rep = pack_guest(&lz4_opts).expect("lz4-legacy slot_initramfs must pack cleanly");
    assert_eq!(lz4_rep.slot_initramfs_bytes, Some(lz4_bytes.len()));
    let lz4_verified =
        verify_live_usb_dir(&lz4_out).expect("mzd-pack verify on lz4 slot_initramfs");
    assert_eq!(
        lz4_verified.slot_initramfs.as_deref(),
        Some(Path::new("slot-initramfs.cpio.lz4"))
    );
    let lz4_kexec =
        verify_os_bundle(&lz4_out).expect("mzd-boot-kexec verify_os_bundle on lz4 slot_initramfs");
    assert!(lz4_kexec.slot_initramfs_sha256.is_some());
    let lz4_sums = fs::read_to_string(lz4_out.join("SHA256SUMS")).unwrap();
    assert!(
        lz4_sums.contains("  slot-initramfs.cpio.lz4\n"),
        "{lz4_sums}"
    );
}

#[test]
fn two_stage_pack_fails_closed_on_unpaired_tampered_and_bad_magic_inputs() {
    let fx = TwoStageFixture::new("two-stage-fail-closed");

    // 1. Unpaired --stage1-bin without --stage2-overlay MUST fail!
    let mut unpaired = fx.base_opts("out-unpaired");
    unpaired.stage2_overlay = None;
    assert!(pack_guest(&unpaired).is_err());

    // 2. Tampered MZD1 CRC in stage1_bin MUST fail!
    let mut bad_s1 = fx.stage1_bytes.clone();
    bad_s1[0x88] ^= 0xFF;
    let bad_s1_path = fx._tmp.path().join("bad-stage1.bin");
    fs::write(&bad_s1_path, &bad_s1).unwrap();
    let mut bad_s1_opts = fx.base_opts("out-bad-s1");
    bad_s1_opts.stage1_bin = Some(bad_s1_path);
    assert!(pack_guest(&bad_s1_opts).is_err());

    // 3. Bad magic in stage2_overlay MUST fail!
    let bad_ov_path = fx._tmp.path().join("bad-overlay.bin");
    fs::write(&bad_ov_path, b"NOT_GZIP_OR_CPIO_ARCHIVE").unwrap();
    let mut bad_ov_opts = fx.base_opts("out-bad-ov");
    bad_ov_opts.stage2_overlay = Some(bad_ov_path);
    assert!(pack_guest(&bad_ov_opts).is_err());

    // 4a. Standard LZ4 frame (`04 22 4d 18`) MUST fail closed (Linux CONFIG_RD_LZ4 requires legacy `02 21 4c 18`)!
    let lz4_std_path = fx._tmp.path().join("slot-initramfs-std.cpio.lz4");
    let mut lz4_std_bytes = vec![0x04, 0x22, 0x4d, 0x18];
    lz4_std_bytes.extend_from_slice(&[0u8; 32]);
    fs::write(&lz4_std_path, &lz4_std_bytes).unwrap();
    let mut std_lz4_opts = fx.base_opts("out-bad-lz4-std");
    std_lz4_opts.slot_initramfs = Some(lz4_std_path);
    pack_guest(&std_lz4_opts).expect_err("standard LZ4 frame magic must fail closed");

    // 4b. `.cpio.xz` slot_initramfs MUST fail closed (Stage 1 only supports lz4-legacy/zstd/gzip/newc)!
    let xz_slot_ir_path = fx._tmp.path().join("slot-initramfs.cpio.xz");
    let mut xz_bytes = vec![0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
    xz_bytes.extend_from_slice(&[0u8; 32]);
    fs::write(&xz_slot_ir_path, &xz_bytes).unwrap();
    let mut xz_opts = fx.base_opts("out-bad-xz-slot-ir");
    xz_opts.slot_initramfs = Some(xz_slot_ir_path);
    let xz_err = pack_guest(&xz_opts).expect_err("xz-compressed slot_initramfs must fail closed");
    assert!(xz_err.to_string().contains("xz is unsupported"), "{xz_err}");
}

#[test]
fn pack_emits_optional_install_tips_in_sha256sums_and_validates_strictly() {
    let tmp = TempDir::new("install-tips");
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    let guest_bin = guest_dir.join("hello-guest");
    fs::write(&guest_bin, make_arm32_elf(256)).unwrap();

    // Multi-line TOML array with all 4 Greenlight tips + trailing comma
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        r#"
[guest]
id = "hello"
name = "HelloOS"
version = "2.0.0"
board = "mazda-gen1"
entrypoint = "hello-guest"
install_tips = [
  "Dual-boot anytime: hold Back at boot, or switch in Settings.",
  "Restore to stock removes everything like it was never there.",
  "Touchscreen unlocked, right alongside the Commander knob.",
  "Wireless CarPlay on stock hardware. No dongles or hub swap.",
]

[runtime]
protocol_version = 1
"#,
    )
    .unwrap();

    let base_tar = make_mock_base_tar(tmp.path(), 1024);
    let lock = guest_dir.join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.4.0", "fastboot-emmc-boot1", &lock).unwrap();

    let out_dir = tmp.path().join("out-tips");
    let rep = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock.clone(),
        binary_override: None,
        base_bundle_override: Some(base_tar.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("pack_guest with multi-line install_tips");

    let live_dir = rep.live_usb_dir.expect("live_usb_dir");
    let tips_path = live_dir.join(mzd_pack::INSTALL_TIPS_REL_PATH);
    let tips_txt = fs::read_to_string(&tips_path).expect("boot/install-tips.txt emitted");
    assert_eq!(tips_txt.lines().count(), 4);
    assert!(
        fs::read_to_string(live_dir.join("SHA256SUMS"))
            .unwrap()
            .contains("boot/install-tips.txt"),
        "SHA256SUMS must record boot/install-tips.txt"
    );
    verify_live_usb_dir(&live_dir).expect("verify_live_usb_dir accepts boot/install-tips.txt");

    // Tampering boot/install-tips.txt MUST fail verify_live_usb_dir closed!
    fs::write(&tips_path, "Tampered tip\n").unwrap();
    let tamper_err = verify_live_usb_dir(&live_dir).expect_err("tampered tips must fail closed");
    assert!(
        tamper_err.to_string().contains("SHA-256 mismatch"),
        "{tamper_err}"
    );

    // Fail-loud validation on > 72-byte tip, non-ASCII tip, and > 8 tips
    let bad_len_toml = r#"
[guest]
id = "hello"
name = "HelloOS"
entrypoint = "/usr/bin/hello-guest"
install_tips = ["01234567890123456789012345678901234567890123456789012345678901234567890123"]
[runtime]
protocol_version = 1
"#;
    assert!(mzd_pack::manifest::parse_guest_manifest(bad_len_toml).is_err());

    let bad_ascii_toml = r#"
[guest]
id = "hello"
name = "HelloOS"
entrypoint = "/usr/bin/hello-guest"
install_tips = ["Non-ASCII café tip"]
[runtime]
protocol_version = 1
"#;
    assert!(mzd_pack::manifest::parse_guest_manifest(bad_ascii_toml).is_err());

    let bad_count_toml = r#"
[guest]
id = "hello"
name = "HelloOS"
entrypoint = "/usr/bin/hello-guest"
install_tips = ["1", "2", "3", "4", "5", "6", "7", "8", "9"]
[runtime]
protocol_version = 1
"#;
    assert!(mzd_pack::manifest::parse_guest_manifest(bad_count_toml).is_err());
}

#[test]
fn version_compatibility_050_matrix() {
    use mzd_pack::compat::{
        BaseManifestMeta, CargoSdkDeps, CompatCheckInput, SemVer, check_compatibility,
    };

    // 0.5.2 tool + 0.5.x/0.4.9 base + 0.5.x/0.4.9 crates -> 0 warnings!
    for (base_ver, crate_ver) in [
        ("0.5.2", "0.5.2"),
        ("0.5.2", "0.5.1"),
        ("0.5.1", "0.5.2"),
        ("0.5.1", "0.5.1"),
        ("0.5.0", "0.5.0"),
        ("0.5.0", "0.4.9"),
        ("0.4.9", "0.5.0"),
    ] {
        let ok_05x = check_compatibility(&CompatCheckInput {
            tool_version: SemVer::new(0, 5, 2),
            guest: None,
            lock: None,
            base_meta: Some(&BaseManifestMeta {
                kit_version: Some(base_ver.to_string()),
                ..BaseManifestMeta::default()
            }),
            cargo_deps: Some(&CargoSdkDeps {
                source_path: Some(PathBuf::from("Cargo.lock")),
                mzd_protocol: vec![crate_ver.to_string()],
                mzd_dmabuf_egl: vec![crate_ver.to_string()],
                mzd_display: vec![crate_ver.to_string()],
            }),
        });
        assert!(
            ok_05x.is_empty(),
            "expected 0 warnings for base {base_ver} + crate {crate_ver} under tool 0.5.2: {ok_05x:?}"
        );
    }

    // mzd-protocol 0.5.0 against pre-0.4.0 base -> CRATE_BASE_MINOR_DRIFT; 0.6.0 -> NEWER_THAN_TOOL
    let drift_050 = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 5, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.2.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["0.5.0".to_string()],
            mzd_dmabuf_egl: vec!["0.5.0".to_string()],
            mzd_display: vec!["0.5.0".to_string()],
        }),
    });
    assert!(
        drift_050.iter().any(|w| w.code == "CRATE_BASE_MINOR_DRIFT"),
        "expected CRATE_BASE_MINOR_DRIFT for 0.5.0 crate + 0.2.0 base: {drift_050:?}"
    );

    let future_060 = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 5, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.6.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["0.6.0".to_string()],
            mzd_dmabuf_egl: vec![],
            mzd_display: vec![],
        }),
    });
    assert!(
        future_060.iter().any(|w| w.code == "BASE_NEWER_THAN_TOOL")
            && future_060.iter().any(|w| w.code == "CRATE_NEWER_THAN_TOOL"),
        "expected BASE/CRATE_NEWER_THAN_TOOL for 0.6.0 under tool 0.5.0: {future_060:?}"
    );
}

#[test]
fn crate_base_minor_drift_warns_for_040_protocol_against_pre_040_base_and_missing_layer_hint() {
    use mzd_pack::compat::{
        BaseManifestMeta, CargoSdkDeps, CompatCheckInput, SemVer, check_compatibility,
    };

    // mzd-protocol 0.4.0 against mzd-kit-base 0.2.0 or 0.3.1 -> CRATE_BASE_MINOR_DRIFT!
    for base_ver in ["0.2.0", "0.3.1"] {
        let warns = check_compatibility(&CompatCheckInput {
            tool_version: SemVer::new(0, 4, 0),
            guest: None,
            lock: None,
            base_meta: Some(&BaseManifestMeta {
                kit_version: Some(base_ver.to_string()),
                ..BaseManifestMeta::default()
            }),
            cargo_deps: Some(&CargoSdkDeps {
                source_path: Some(PathBuf::from("Cargo.lock")),
                mzd_protocol: vec!["0.4.0".to_string()],
                mzd_dmabuf_egl: vec!["0.4.0".to_string()],
                mzd_display: vec!["0.4.0".to_string()],
            }),
        });
        assert!(
            warns.iter().any(|w| w.code == "CRATE_BASE_MINOR_DRIFT"),
            "expected CRATE_BASE_MINOR_DRIFT for base {base_ver}, got: {warns:?}"
        );
    }

    // mzd-protocol 0.4.0 against mzd-kit-base 0.4.0 -> 0 warnings!
    let ok_040 = check_compatibility(&CompatCheckInput {
        tool_version: SemVer::new(0, 4, 0),
        guest: None,
        lock: None,
        base_meta: Some(&BaseManifestMeta {
            kit_version: Some("0.4.0".to_string()),
            ..BaseManifestMeta::default()
        }),
        cargo_deps: Some(&CargoSdkDeps {
            source_path: Some(PathBuf::from("Cargo.lock")),
            mzd_protocol: vec!["0.4.0".to_string()],
            mzd_dmabuf_egl: vec!["0.4.0".to_string()],
            mzd_display: vec!["0.4.0".to_string()],
        }),
    });
    assert!(
        ok_040.is_empty(),
        "expected 0 warnings for 0.4.0+0.4.0: {ok_040:?}"
    );

    // Missing pinned layer archive produces actionable `--layer <id>=<PATH>` error.
    let tmp = TempDir::new("missing-layer-hint");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("carplay-os"), make_arm32_elf(1024)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"carplay-os\"\nname = \"CarPlay OS\"\nentrypoint = \"/usr/bin/carplay-os\"\n\n[runtime]\nprotocol_version = 1\n\n[[layers]]\nid = \"cprxd\"\n",
    )
    .unwrap();
    let lock_path = guest_dir.join("mzd-kit.lock");
    let fake_layer = tmp.path().join("cprxd-0.4.0.tar");
    fs::write(&fake_layer, b"not-used-after-removal").unwrap();
    write_lock_for_bundle_and_layers(
        &base_tar,
        "0.4.0",
        "fastboot-emmc-boot1",
        &[("cprxd".to_string(), fake_layer.clone())],
        &lock_path,
    )
    .unwrap();
    fs::remove_file(&fake_layer).unwrap();

    let err = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml,
        lock_path,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: tmp.path().join("out"),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect_err("missing layer archive must fail");
    let msg = err.to_string();
    assert!(msg.contains("--layer cprxd=<PATH>"), "got: {msg}");
    assert!(msg.contains("beside `mzd-kit.lock`"), "got: {msg}");
}

fn make_mock_two_stage_base_tar_with_initramfs(
    dir: &Path,
    filename: &str,
    ir_name: &str,
    base_ir: &[u8],
    stage1: &[u8],
    stage2_ov: &[u8],
) -> PathBuf {
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let mut dtb = vec![0u8; 64];
    let dtb_len = dtb.len() as u32;
    dtb[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
    dtb[4..8].copy_from_slice(&dtb_len.to_be_bytes());
    dtb[8..12].copy_from_slice(&40u32.to_be_bytes());
    dtb[12..16].copy_from_slice(&56u32.to_be_bytes());
    dtb[16..20].copy_from_slice(&40u32.to_be_bytes());
    dtb[20..24].copy_from_slice(&17u32.to_be_bytes());
    dtb[24..28].copy_from_slice(&16u32.to_be_bytes());
    dtb[32..36].copy_from_slice(&0u32.to_be_bytes());
    dtb[36..40].copy_from_slice(&16u32.to_be_bytes());
    dtb[40..44].copy_from_slice(&1u32.to_be_bytes());
    dtb[48..52].copy_from_slice(&2u32.to_be_bytes());
    dtb[52..56].copy_from_slice(&9u32.to_be_bytes());
    let z_sha = Sha256::hash_bytes(&zimage).to_hex();
    let d_sha = Sha256::hash_bytes(&dtb).to_hex();
    let i_sha = Sha256::hash_bytes(base_ir).to_hex();
    let s1_sha = Sha256::hash_bytes(stage1).to_hex();
    let ov_sha = Sha256::hash_bytes(stage2_ov).to_hex();
    let ir_member = format!("initramfs/{ir_name}");
    let sums = format!(
        "{d_sha}  dtb/imx6q-mazda-cmu-fastboot.dtb\n{i_sha}  {ir_member}\n{s1_sha}  stage1/mzd-stage1.bin\n{ov_sha}  stage2/stage2-overlay.cpio.gz\n{z_sha}  zImage\n"
    );
    let ir_tar_path = format!("mzd-kit-base-0.4.5/{ir_member}");
    let tar_bytes = build_ustar_tar(&[
        ("mzd-kit-base-0.4.5/SHA256SUMS", sums.as_bytes()),
        ("mzd-kit-base-0.4.5/dtb/imx6q-mazda-cmu-fastboot.dtb", &dtb),
        (ir_tar_path.as_str(), base_ir),
        ("mzd-kit-base-0.4.5/stage1/mzd-stage1.bin", stage1),
        (
            "mzd-kit-base-0.4.5/stage2/stage2-overlay.cpio.gz",
            stage2_ov,
        ),
        ("mzd-kit-base-0.4.5/zImage", &zimage),
    ]);
    let bundle_path = dir.join(filename);
    fs::write(&bundle_path, tar_bytes).unwrap();
    bundle_path
}

fn make_mock_two_stage_base_tar(dir: &Path, stage1: &[u8], stage2_ov: &[u8]) -> PathBuf {
    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: &[0x5Au8; 512],
    }])
    .unwrap();
    make_mock_two_stage_base_tar_with_initramfs(
        dir,
        "mzd-kit-base-0.4.5-twostage.tar",
        "base.cpio",
        &base_cpio,
        stage1,
        stage2_ov,
    )
}

fn setup_two_stage_fixture(
    tmp: &Path,
) -> (
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    use mzd_boot_layout::mzd1::build_synthetic_mzd1_image;

    let guest_dir = tmp.join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("app.arm"), make_arm32_elf(256)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"greenlight\"\nname = \"Greenlight\"\nversion = \"2.0.0\"\nboard = \"mazda-gen1\"\nentrypoint = \"app.arm\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();

    let stage1_bytes = build_synthetic_mzd1_image(0, 4, 5, 2, b"STAGE1_ROOTFS_GATE");
    let mut ov_bytes = vec![0x1f, 0x8b, 0x08, 0x00];
    ov_bytes.extend_from_slice(&[0x42u8; 128]);
    let s1_path = tmp.join("mzd-stage1.bin");
    let ov_path = tmp.join("stage2-overlay.cpio.gz");
    fs::write(&s1_path, &stage1_bytes).unwrap();
    fs::write(&ov_path, &ov_bytes).unwrap();

    let base_plain = make_mock_base_tar(tmp, 512);
    let base_ts = make_mock_two_stage_base_tar(tmp, &stage1_bytes, &ov_bytes);
    (
        guest_dir,
        guest_toml,
        s1_path,
        ov_path,
        base_plain,
        base_ts,
        tmp.join("rootfs"),
    )
}

#[test]
fn two_stage_unified_newc_packs_and_verifies_without_rootfs_tar() {
    let tmp = TempDir::new("two-stage-unified-newc");
    let (guest_dir, guest_toml, _, _, _base_plain, base_ts_newc, _) =
        setup_two_stage_fixture(tmp.path());

    let lock_newc = tmp.path().join("ts-newc.lock");
    write_lock_for_bundle(&base_ts_newc, "0.4.5", "fastboot-emmc-boot1", &lock_newc).unwrap();

    // Unified newc Two-Stage bundle packs WITHOUT `--rootfs-dir`/`--rootfs-tar`, emits zero
    // `rootfs.tar` and zero new `cmu-boot.toml` keys, and passes default `verify_live_usb_dir`.
    let out_unified = tmp.path().join("out-unified-newc");
    let rep_unified = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock_newc,
        binary_override: None,
        base_bundle_override: Some(base_ts_newc),
        layer_overrides: BTreeMap::new(),
        out_dir: out_unified.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("unified newc Two-Stage pack without rootfs.tar must succeed");
    assert!(rep_unified.rootfs_tar_sha256.is_none());
    assert!(!out_unified.join("rootfs.tar").exists());
    let toml_text = fs::read_to_string(out_unified.join("cmu-boot.toml")).unwrap();
    assert!(!toml_text.contains("rootfs_tar"));
    let ver_unified =
        verify_live_usb_dir(&out_unified).expect("unified Two-Stage verify must succeed");
    assert!(ver_unified.rootfs_tar_sha256.is_none());
    let kexec_rep = mzd_boot_kexec::kexec::verify_os_bundle(&out_unified)
        .expect("v0.4.5-compatible verify_os_bundle must pass without rootfs.tar");
    assert!(kexec_rep.rootfs_tar_sha256.is_none());
    assert!(kexec_rep.initramfs_sha256.is_some());

    // Removing the unified initramfs from SHA256SUMS MUST fail closed in default verify.
    let sums_orig = fs::read_to_string(out_unified.join("SHA256SUMS")).unwrap();
    let sums_no_ir: String = sums_orig
        .lines()
        .filter(|l| !l.ends_with("  guest-base.cpio"))
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(out_unified.join("SHA256SUMS"), &sums_no_ir).unwrap();
    assert!(verify_live_usb_dir(&out_unified).is_err());
    fs::write(out_unified.join("SHA256SUMS"), &sums_orig).unwrap();
}

#[test]
fn two_stage_zero_gap_multiframe_zstd_packs_verifies_and_extracts() {
    use option_a2_ffx00::tar_stream::{
        TarWritebackMode, extract_cpio_zst_to_dir_with_writeback, verify_cpio_zst_file,
    };

    let tmp = TempDir::new("two-stage-unified-zstd");
    let (guest_dir, guest_toml, s1_path, ov_path, _, _, _) = setup_two_stage_fixture(tmp.path());

    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: &[0x5Au8; 4096],
    }])
    .unwrap();
    let Ok(base_zst) = mzd_pack::archive::compress_zstd_wlog21(&base_cpio) else {
        return;
    };
    let stage1_bytes = fs::read(&s1_path).unwrap();
    let ov_bytes = fs::read(&ov_path).unwrap();
    let base_ts_zst = make_mock_two_stage_base_tar_with_initramfs(
        tmp.path(),
        "mzd-kit-base-0.4.5-zst.tar",
        "initramfs-hw11-fastboot.cpio.zst",
        &base_zst,
        &stage1_bytes,
        &ov_bytes,
    );
    let lock_zst = tmp.path().join("ts-zst.lock");
    write_lock_for_bundle(&base_ts_zst, "0.4.5", "fastboot-emmc-boot1", &lock_zst).unwrap();

    let out_zst = tmp.path().join("out-unified-zst");
    let rep_zst = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock_zst,
        binary_override: None,
        base_bundle_override: Some(base_ts_zst),
        layer_overrides: BTreeMap::new(),
        out_dir: out_zst.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("unified zstd Two-Stage pack must succeed");
    assert!(rep_zst.rootfs_tar_sha256.is_none());
    assert!(!out_zst.join("rootfs.tar").exists());
    let guest_ir_path = out_zst.join("guest-initramfs-hw11-fastboot.cpio.zst");
    let guest_ir = fs::read(&guest_ir_path).unwrap();
    assert!(guest_ir.starts_with(&base_zst));
    // Strictly ZERO gap bytes between Frame 1 end and Frame 2 RFC 8878 Zstd magic!
    assert_eq!(
        &guest_ir[base_zst.len()..base_zst.len() + 4],
        &[0x28, 0xB5, 0x2F, 0xFD],
        "overlay frame must start immediately at base_zst.len() with zero NUL gap"
    );
    verify_live_usb_dir(&out_zst).expect("unified zstd Two-Stage verify must succeed");
    let vrep = verify_cpio_zst_file(&guest_ir_path, None).unwrap();
    assert_eq!(vrep.frame_count, 2);
    let extract_dir = tmp.path().join("extracted-zst");
    extract_cpio_zst_to_dir_with_writeback(
        &guest_ir_path,
        &extract_dir,
        None,
        TarWritebackMode::Disabled,
        |_, _| {},
    )
    .expect("extract zero-gap multi-frame zstd bundle");
    assert_eq!(
        fs::read(extract_dir.join("etc/mzd/base-marker")).unwrap(),
        vec![0x5Au8; 4096]
    );
    assert!(extract_dir.join("bin/mzd-guest").is_file());
    assert!(extract_dir.join("etc/mzd/guest.toml").is_file());
    assert!(!extract_dir.join("etc/mzd/guest-start.sh").exists());
    let zstd_test = std::process::Command::new("zstd")
        .args(["-t", "-q"])
        .arg(&guest_ir_path)
        .status()
        .expect("spawn zstd -t");
    assert!(
        zstd_test.success(),
        "zstd -t must accept zero-gap multi-frame zstd"
    );
}

#[test]
fn two_stage_non_extractable_gzip_base_requires_rootfs_tar_or_opt_out() {
    let tmp = TempDir::new("two-stage-gz-optout");
    let (guest_dir, guest_toml, s1_path, ov_path, _, _, _) = setup_two_stage_fixture(tmp.path());

    let mut fake_gz = vec![0x1f, 0x8b, 0x08, 0x00];
    fake_gz.extend_from_slice(&[0x33u8; 256]);
    let base_ts_gz = make_mock_two_stage_base_tar_with_initramfs(
        tmp.path(),
        "mzd-kit-base-0.4.5-gz.tar",
        "base.cpio.gz",
        &fake_gz,
        &fs::read(&s1_path).unwrap(),
        &fs::read(&ov_path).unwrap(),
    );
    let lock_gz = tmp.path().join("ts-gz.lock");
    write_lock_for_bundle(&base_ts_gz, "0.4.5", "fastboot-emmc-boot1", &lock_gz).unwrap();

    let out_denied = tmp.path().join("out-denied-gz");
    let err_gz = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_gz.clone(),
        binary_override: None,
        base_bundle_override: Some(base_ts_gz.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out_denied.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect_err("non-zstd/non-newc Two-Stage pack without rootfs must fail closed");
    assert!(
        err_gz.to_string().contains("--rootfs-dir or --rootfs-tar"),
        "got: {err_gz}"
    );
    assert!(!out_denied.join("cmu-boot.toml").exists());

    let out_live_only = tmp.path().join("out-live-only-gz");
    let rep_live = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock_gz,
        binary_override: None,
        base_bundle_override: Some(base_ts_gz),
        layer_overrides: BTreeMap::new(),
        out_dir: out_live_only.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: true,
    })
    .expect("live-only opt-in pack must succeed");
    assert!(rep_live.rootfs_tar_sha256.is_none());
    let verify_err = verify_live_usb_dir(&out_live_only)
        .expect_err("default verify must reject gzip Two-Stage bundle without rootfs.tar");
    assert!(
        verify_err.to_string().contains("--allow-no-rootfs"),
        "got: {verify_err}"
    );
    verify_live_usb_dir_with_options(&out_live_only, true)
        .expect("explicit allow_no_rootfs opt-in must accept live-only Two-Stage bundle");
}

#[test]
fn two_stage_verify_requires_rootfs_tar_and_sha256sums() {
    let tmp = TempDir::new("two-stage-verify-rootfs-gate");
    let (guest_dir, guest_toml, _, _, _, base_ts, rootfs_dir) = setup_two_stage_fixture(tmp.path());
    let lock_ts = tmp.path().join("ts.lock");
    write_lock_for_bundle(&base_ts, "0.4.5", "fastboot-emmc-boot1", &lock_ts).unwrap();

    fs::create_dir_all(rootfs_dir.join("etc")).unwrap();
    fs::write(rootfs_dir.join("etc/os-release"), b"NAME=Greenlight\n").unwrap();

    let out_dir_mode = tmp.path().join("out-rootfs-dir");
    let rep_dir = pack_guest(&PackOptions {
        guest_dir: guest_dir.clone(),
        guest_manifest_path: guest_toml.clone(),
        lock_path: lock_ts.clone(),
        binary_override: None,
        base_bundle_override: Some(base_ts.clone()),
        layer_overrides: BTreeMap::new(),
        out_dir: out_dir_mode.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: Some(rootfs_dir),
        rootfs_tar: None,
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("Two-Stage pack with rootfs_dir must succeed");
    let rf_sha = rep_dir.rootfs_tar_sha256.expect("rootfs_tar_sha256");
    let ver_dir = verify_live_usb_dir(&out_dir_mode).expect("verify Two-Stage rootfs_dir bundle");
    assert_eq!(ver_dir.rootfs_tar_sha256, Some(rf_sha));

    let out_tar_mode = tmp.path().join("out-rootfs-tar");
    let rep_tar = pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock_ts,
        binary_override: None,
        base_bundle_override: Some(base_ts),
        layer_overrides: BTreeMap::new(),
        out_dir: out_tar_mode.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: Some(out_dir_mode.join("rootfs.tar")),
        stage1_bin: None,
        stage2_overlay: None,
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("Two-Stage pack with rootfs_tar must succeed");
    assert_eq!(rep_tar.rootfs_tar_sha256, Some(rf_sha));
    verify_live_usb_dir(&out_tar_mode).expect("verify Two-Stage rootfs_tar bundle");

    // Removing `rootfs.tar` from SHA256SUMS MUST fail closed on Two-Stage verify.
    let sums_orig = fs::read_to_string(out_tar_mode.join("SHA256SUMS")).unwrap();
    let sums_no_rf: String = sums_orig
        .lines()
        .filter(|l| !l.ends_with("  rootfs.tar"))
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(out_tar_mode.join("SHA256SUMS"), &sums_no_rf).unwrap();
    let no_sum_err = verify_live_usb_dir(&out_tar_mode)
        .expect_err("Two-Stage verify must fail when rootfs.tar is missing from SHA256SUMS");
    assert!(
        no_sum_err.to_string().contains("SHA256SUMS"),
        "got: {no_sum_err}"
    );
    fs::write(out_tar_mode.join("SHA256SUMS"), &sums_orig).unwrap();

    // Deleting `rootfs.tar` when `[sha256].rootfs_tar` is declared MUST fail closed (even with allow_no_rootfs).
    fs::remove_file(out_tar_mode.join("rootfs.tar")).unwrap();
    assert!(verify_live_usb_dir(&out_tar_mode).is_err());
    assert!(verify_live_usb_dir_with_options(&out_tar_mode, true).is_err());
}

#[test]
fn two_stage_cli_live_only_opt_out_round_trip() {
    use std::process::Command;

    let tmp = TempDir::new("two-stage-cli-optout");
    let (_, guest_toml, s1_path, ov_path, _, _, _) = setup_two_stage_fixture(tmp.path());

    let mut fake_gz = vec![0x1f, 0x8b, 0x08, 0x00];
    fake_gz.extend_from_slice(&[0x44u8; 128]);
    let base_ts_gz = make_mock_two_stage_base_tar_with_initramfs(
        tmp.path(),
        "mzd-kit-base-0.4.5-cli-gz.tar",
        "base.cpio.gz",
        &fake_gz,
        &fs::read(&s1_path).unwrap(),
        &fs::read(&ov_path).unwrap(),
    );
    let lock_gz = tmp.path().join("ts-cli-gz.lock");
    write_lock_for_bundle(&base_ts_gz, "0.4.5", "fastboot-emmc-boot1", &lock_gz).unwrap();

    let bin = env!("CARGO_BIN_EXE_mzd-pack");
    let out_cli_live = tmp.path().join("out-cli-live");
    let pack_out = Command::new(bin)
        .args([
            "pack",
            "--guest",
            guest_toml.to_str().unwrap(),
            "--lock",
            lock_gz.to_str().unwrap(),
            "--base",
            base_ts_gz.to_str().unwrap(),
            "--out",
            out_cli_live.to_str().unwrap(),
            "--live-only-no-rootfs",
        ])
        .output()
        .expect("spawn mzd-pack pack");
    assert!(
        pack_out.status.success(),
        "{}",
        String::from_utf8_lossy(&pack_out.stderr)
    );
    let ver_fail = Command::new(bin)
        .args(["verify", "--dir", out_cli_live.to_str().unwrap()])
        .output()
        .expect("spawn mzd-pack verify");
    assert!(!ver_fail.status.success());
    let ver_ok = Command::new(bin)
        .args([
            "verify",
            "--dir",
            out_cli_live.to_str().unwrap(),
            "--allow-no-rootfs",
        ])
        .output()
        .expect("spawn mzd-pack verify --allow-no-rootfs");
    assert!(
        ver_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ver_ok.stderr)
    );
}

#[test]
fn unified_rootfs_tar_less_bundle_passes_v045_usb_reexec_upgrade_contract() {
    use option_a2_ffx00::pid1_helper::{UsbReexecDecision, stage_verified_usb_mzd_boot_for_reexec};

    let tmp = TempDir::new("usb-reexec-unified");
    let (guest_dir, guest_toml, s1_path, _, _, _, _) = setup_two_stage_fixture(tmp.path());

    // Build a valid static ARMv7 ELF32 (ET_EXEC, EM_ARM, 1 PT_LOAD, 0 PT_INTERP) for `/mzd-boot`.
    let make_static_arm32 = |tag: &[u8]| -> Vec<u8> {
        let mut elf = vec![0u8; 52 + 32 + tag.len()];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 1; // ELFCLASS32
        elf[5] = 1; // ELFDATA2LSB
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        elf[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
        elf[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
        elf[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        elf[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        let total = elf.len() as u32;
        elf[52..56].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        elf[56..60].copy_from_slice(&0u32.to_le_bytes()); // p_offset
        elf[68..72].copy_from_slice(&total.to_le_bytes()); // p_filesz
        elf[72..76].copy_from_slice(&total.to_le_bytes()); // p_memsz
        elf[84..].copy_from_slice(tag);
        elf
    };
    let old_mzd_boot = make_static_arm32(b"MZD_BOOT_V045_OLD");
    let new_mzd_boot = make_static_arm32(b"MZD_BOOT_NEW_ZSTD");
    let stage2_cpio = build_newc_archive(&[CpioEntry {
        name: "mzd-boot",
        mode: CPIO_MODE_REG_EXEC,
        data: &new_mzd_boot,
    }])
    .unwrap();
    let stage2_path = tmp.path().join("stage2-overlay.cpio");
    fs::write(&stage2_path, &stage2_cpio).unwrap();

    let base_cpio = build_newc_archive(&[CpioEntry {
        name: "etc/mzd/base-marker",
        mode: CPIO_MODE_REG_RO,
        data: b"unified-base\n",
    }])
    .unwrap();
    let base_ir = mzd_pack::archive::compress_zstd_wlog21(&base_cpio).unwrap_or(base_cpio);
    let base_tar = make_mock_two_stage_base_tar_with_initramfs(
        tmp.path(),
        "mzd-kit-base-0.4.5-reexec.tar",
        "initramfs-hw11-fastboot.cpio.zst",
        &base_ir,
        &fs::read(&s1_path).unwrap(),
        &stage2_cpio,
    );
    let lock = tmp.path().join("reexec.lock");
    write_lock_for_bundle(&base_tar, "0.4.5", "fastboot-emmc-boot1", &lock).unwrap();

    let out_usb = tmp.path().join("usb-unified");
    pack_guest(&PackOptions {
        guest_dir,
        guest_manifest_path: guest_toml,
        lock_path: lock,
        binary_override: None,
        base_bundle_override: Some(base_tar),
        layer_overrides: BTreeMap::new(),
        out_dir: out_usb.clone(),
        format: OutputFormat::LiveUsb,
        rootfs_dir: None,
        rootfs_tar: None,
        stage1_bin: Some(s1_path),
        stage2_overlay: Some(stage2_path),
        slot_initramfs: None,
        allow_host_binary: false,
        allow_bench_cmdline: false,
        allow_live_only_no_rootfs: false,
    })
    .expect("pack unified rootfs.tar-less Two-Stage bundle");

    assert!(!out_usb.join("rootfs.tar").exists());
    let self_exe = tmp.path().join("old-mzd-boot");
    let staged = tmp.path().join("staged-mzd-boot");
    let sentinel = tmp.path().join("reexec-sentinel");
    fs::write(&self_exe, &old_mzd_boot).unwrap();

    let decision = stage_verified_usb_mzd_boot_for_reexec(
        &out_usb,
        &self_exe,
        &staged,
        &sentinel,
        &["/mzd-boot".to_string()],
    )
    .expect("v0.4.5 usb_reexec must accept rootfs.tar-less unified Two-Stage bundle");
    match decision {
        UsbReexecDecision::ReadyToExec {
            staged_path,
            size_bytes,
            ..
        } => {
            assert_eq!(staged_path, staged);
            assert_eq!(size_bytes, new_mzd_boot.len());
            assert_eq!(fs::read(&staged).unwrap(), new_mzd_boot);
        }
        other => panic!("expected ReadyToExec, got {other:?}"),
    }
}

#[test]
fn verify_cli_and_dir_enforce_require_initramfs_file() {
    let tmp = TempDir::new("require-initramfs-file");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(guest_dir.join("rootfs/etc/mzd/services.d")).unwrap();
    fs::write(guest_dir.join("demo"), make_arm32_elf(1024)).unwrap();
    fs::write(
        guest_dir.join("rootfs/etc/mzd/services.d/demo.toml"),
        b"[service]\nname = \"demo\"\nexec = \"/usr/bin/demo\"\n",
    )
    .unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"demo\"\nname = \"Demo\"\nentrypoint = \"/usr/bin/demo\"\nrootfs = \"rootfs\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = tmp.path().join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.5.2", "fastboot-emmc-boot1", &lock).unwrap();

    let usb_dir = tmp.path().join("usb");
    pack_guest(&default_pack_opts(
        guest_dir,
        guest_toml,
        lock,
        base_tar,
        usb_dir.clone(),
    ))
    .expect("pack live-usb");

    let bin = env!("CARGO_BIN_EXE_mzd-pack");
    for strict in [false, true] {
        let mut ok_cmd = std::process::Command::new(bin);
        ok_cmd.args(["verify", "--dir"]).arg(&usb_dir).args([
            "--require-initramfs-file",
            "bin/mzd-guest",
            "--require-initramfs-file",
            "/etc/mzd/services.d/demo.toml",
        ]);
        if strict {
            ok_cmd.arg("--strict-consumer");
        }
        let ok = ok_cmd.output().expect("run mzd-pack verify");
        assert!(
            ok.status.success(),
            "expected pass (strict={strict}): {}",
            String::from_utf8_lossy(&ok.stderr)
        );

        let mut fail_cmd = std::process::Command::new(bin);
        fail_cmd.args(["verify", "--dir"]).arg(&usb_dir).args([
            "--require-initramfs-file",
            "bin/mzd-guest",
            "--require-initramfs-file",
            "etc/mzd/services.d/missing.toml",
        ]);
        if strict {
            fail_cmd.arg("--strict-consumer");
        }
        let fail = fail_cmd.output().expect("run mzd-pack verify fail");
        assert!(!fail.status.success(), "expected failure (strict={strict})");
        let stderr = String::from_utf8_lossy(&fail.stderr);
        assert!(
            stderr.contains("missing required regular file `/etc/mzd/services.d/missing.toml`"),
            "unexpected stderr: {stderr}"
        );
    }

    // Bundle without an `initramfs` entry in cmu-boot.toml must fail closed when required files are requested.
    let no_ir_dir = tmp.path().join("no-initramfs");
    fs::create_dir_all(&no_ir_dir).unwrap();
    fs::write(no_ir_dir.join("zImage"), b"kernel").unwrap();
    fs::write(no_ir_dir.join("board.dtb"), b"dtb").unwrap();
    let k_sha = Sha256::hash_bytes(b"kernel").to_hex();
    let d_sha = Sha256::hash_bytes(b"dtb").to_hex();
    fs::write(
        no_ir_dir.join("cmu-boot.toml"),
        format!(
            "schema = 1\nid = \"demo\"\nname = \"Demo\"\nboard = \"mazda-gen1-imx6q\"\nkernel = \"zImage\"\ndtb = \"board.dtb\"\n\n[sha256]\nkernel = \"{k_sha}\"\ndtb = \"{d_sha}\"\n"
        ),
    )
    .unwrap();
    let err = mzd_pack::verify_live_usb_dir_with_required_files(
        &no_ir_dir,
        true,
        false,
        &["usr/bin/demo"],
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("has no initramfs entry"),
        "expected missing-initramfs error, got: {err}"
    );
}

fn assert_mzd_zip_layout(mzd_path: &Path) {
    use zip::{CompressionMethod, ZipArchive};

    let mut za = ZipArchive::new(fs::File::open(mzd_path).unwrap()).unwrap();
    let names: Vec<(String, CompressionMethod)> = (0..za.len())
        .map(|i| {
            let e = za.by_index(i).unwrap();
            (e.name().to_string(), e.compression())
        })
        .collect();
    assert!(
        names
            .iter()
            .any(|(n, c)| n == "README.txt" && *c == CompressionMethod::Deflated)
    );
    assert!(
        names
            .iter()
            .any(|(n, c)| n == "manifest.toml" && *c == CompressionMethod::Deflated)
    );
    assert!(
        names
            .iter()
            .any(|(n, c)| n == "os/zImage" && *c == CompressionMethod::Stored)
    );
    assert!(names.iter().any(|(n, _)| n == "os/board.dtb"));
    assert!(
        names
            .iter()
            .any(|(n, _)| n.starts_with("os/initramfs.cpio"))
    );
    assert!(
        !names
            .iter()
            .any(|(n, _)| n == "SHA256SUMS" || n == "cmu-boot.toml")
    );
    assert!(!names.iter().any(|(n, _)| n.contains("install-tips.txt")));
}

#[test]
fn packs_and_verifies_single_file_mzd_bundle() {
    use mzd_boot_kexec::kexec::verify_mzd_bundle;
    use mzd_pack::{
        PackExtras, pack_guest_with_extras, verify_mzd_bundle_file_with_required_files,
    };

    let tmp = TempDir::new("mzd-bundle-e2e");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(guest_dir.join("rootfs/etc/mzd/services.d")).unwrap();
    fs::write(guest_dir.join("demo"), make_arm32_elf(1024)).unwrap();
    fs::write(
        guest_dir.join("rootfs/etc/mzd/services.d/demo.toml"),
        b"[service]\nname = \"demo\"\nexec = \"/usr/bin/demo\"\n",
    )
    .unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"demo\"\nname = \"Demo OS\"\nversion = \"2.0.0\"\nentrypoint = \"/usr/bin/demo\"\nrootfs = \"rootfs\"\ninstall_tips = [\"Hold Back on startup for Boot Menu\", \"Keep ignition ON during install\"]\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = tmp.path().join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.5.2", "fastboot-emmc-boot1", &lock).unwrap();

    // Direct `--format mzd` emits a single `.mzd` archive with zero loose directory.
    let mzd_path = tmp.path().join("demo-2.0.0.mzd");
    let mut mzd_opts = default_pack_opts(
        guest_dir.clone(),
        guest_toml.clone(),
        lock.clone(),
        base_tar.clone(),
        mzd_path.clone(),
    );
    mzd_opts.format = OutputFormat::Mzd;
    let rep = pack_guest(&mzd_opts).expect("pack --format mzd");
    assert!(rep.live_usb_dir.is_none());
    assert_eq!(rep.mzd_bundle.as_deref(), Some(mzd_path.as_path()));
    assert_mzd_zip_layout(&mzd_path);

    let kexec_rep = verify_mzd_bundle(&mzd_path).expect("mzd-boot-kexec verify_mzd_bundle");
    assert_eq!(kexec_rep.schema, 2);
    assert_eq!(kexec_rep.display_name, "Demo OS 2.0.0");
    assert_eq!(
        kexec_rep.install_tips,
        vec![
            "Hold Back on startup for Boot Menu",
            "Keep ignition ON during install"
        ]
    );
    assert_eq!(
        verify_mzd_bundle_file_with_required_files(
            &mzd_path,
            false,
            true,
            &["bin/mzd-guest", "/etc/mzd/services.d/demo.toml"],
        )
        .expect("strict-consumer verify_mzd_bundle_file")
        .schema,
        2
    );

    let bin = env!("CARGO_BIN_EXE_mzd-pack");
    let cli_ok = std::process::Command::new(bin)
        .args(["verify", "--strict-consumer", "--bundle"])
        .arg(&mzd_path)
        .args(["--require-initramfs-file", "etc/mzd/services.d/demo.toml"])
        .output()
        .expect("run mzd-pack verify --bundle");
    assert!(
        cli_ok.status.success(),
        "expected CLI verify --bundle pass: {}",
        String::from_utf8_lossy(&cli_ok.stderr)
    );
    assert!(
        !std::process::Command::new(bin)
            .args(["verify", "--bundle"])
            .arg(&mzd_path)
            .args(["--require-initramfs-file", "etc/mzd/services.d/nope.toml"])
            .output()
            .unwrap()
            .status
            .success()
    );

    let diag_err = pack_guest_with_extras(
        &mzd_opts,
        &PackExtras {
            diag: true,
            ..PackExtras::default()
        },
    )
    .unwrap_err()
    .to_string();
    assert!(diag_err.contains("--diag"), "got: {diag_err}");
}

#[test]
fn packs_and_verifies_two_stage_mzd_bundle() {
    use mzd_boot_kexec::kexec::verify_mzd_bundle;

    let tmp = TempDir::new("mzd-bundle-twostage");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("demo"), make_arm32_elf(1024)).unwrap();
    let guest_toml = guest_dir.join("mzd-guest.toml");
    fs::write(
        &guest_toml,
        "[guest]\nid = \"demo\"\nname = \"Demo OS\"\nversion = \"2.0.0\"\nentrypoint = \"demo\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let lock = tmp.path().join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.5.2", "fastboot-emmc-boot1", &lock).unwrap();

    let s1_path = tmp.path().join("mzd-stage1.bin");
    let ov_path = tmp.path().join("stage2-overlay.cpio.gz");
    let si_path = tmp.path().join("slot-initramfs.cpio.lz4");
    fs::write(
        &s1_path,
        mzd_boot_layout::mzd1::build_synthetic_mzd1_image(2, 0, 1, 2, &[0xEA; 64]),
    )
    .unwrap();
    fs::write(
        &ov_path,
        [
            0x1fu8, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x03, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ],
    )
    .unwrap();
    fs::write(
        &si_path,
        [
            0x02u8, 0x21, 0x4c, 0x18, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ],
    )
    .unwrap();
    let ts_mzd = tmp.path().join("demo-twostage.mzd");
    let mut ts_opts = default_pack_opts(guest_dir, guest_toml, lock, base_tar, ts_mzd.clone());
    ts_opts.format = OutputFormat::Mzd;
    ts_opts.stage1_bin = Some(s1_path);
    ts_opts.stage2_overlay = Some(ov_path);
    ts_opts.slot_initramfs = Some(si_path);
    pack_guest(&ts_opts).expect("pack Two-Stage --format mzd");
    let ts_rep = verify_mzd_bundle(&ts_mzd).expect("verify Two-Stage .mzd");
    assert_eq!(ts_rep.stage1_version.as_deref(), Some("2.0.1"));
    assert_eq!(
        ts_rep.stage1_bin_path.as_deref(),
        Some(Path::new("boot/loader.bin"))
    );
    assert_eq!(
        ts_rep.stage2_overlay_path.as_deref(),
        Some(Path::new("boot/recovery.cpio.gz"))
    );
    assert_eq!(
        ts_rep.slot_initramfs_path.as_deref(),
        Some(Path::new("boot/early-init.cpio.lz4"))
    );
    mzd_pack::verify_mzd_bundle_file(&ts_mzd).expect("mzd-pack verify Two-Stage .mzd");
}

#[test]
fn mzd_bundle_pack_and_verify_fail_closed_regressions() {
    use mzd_pack::archive::write_entries_to_zip;

    let tmp = TempDir::new("mzd-bundle-regressions");

    // P2-3: write_entries_to_zip rejects duplicate entry paths fail-closed.
    let dup_zip = tmp.path().join("dup.mzd");
    let dup_err = write_entries_to_zip(&[("os/zImage", b"a"), ("os/zImage", b"b")], &dup_zip)
        .unwrap_err()
        .to_string();
    assert!(dup_err.contains("duplicate"), "got: {dup_err}");

    // P2-2: parse_guest_manifest rejects control chars and Unicode whitespace before trim.
    for bad_tip in ["\\tTabTip", "\\u00a0NbspTip", "Tip\\nLine"] {
        let toml = format!(
            "[guest]\nid = \"demo\"\nname = \"Demo\"\nentrypoint = \"demo\"\ninstall_tips = [\"{bad_tip}\"]\n[runtime]\nprotocol_version = 1\n"
        );
        assert!(
            parse_guest_manifest(&toml).is_err(),
            "expected `{bad_tip}` rejected"
        );
    }

    // P2-1: write_mzd_bundle fails loud on invalid guest.version and unknown initramfs magic.
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("demo"), make_arm32_elf(512)).unwrap();
    let lock = tmp.path().join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.5.2", "fastboot-emmc-boot1", &lock).unwrap();

    for (bad_ver, expected_substr) in [
        ("0123456789012345678901234", "invalid guest version"),
        ("1.0-β", "invalid guest version"),
        ("1.0 rc1", "version"),
    ] {
        let gtoml = guest_dir.join("bad-ver.toml");
        fs::write(
            &gtoml,
            format!(
                "[guest]\nid = \"demo\"\nname = \"Demo\"\nversion = \"{bad_ver}\"\nentrypoint = \"demo\"\n[runtime]\nprotocol_version = 1\n"
            ),
        )
        .unwrap();
        let mut opts = default_pack_opts(
            guest_dir.clone(),
            gtoml,
            lock.clone(),
            base_tar.clone(),
            tmp.path().join("bad-ver.mzd"),
        );
        opts.format = OutputFormat::Mzd;
        let err = pack_guest(&opts)
            .expect_err("invalid version must fail loud")
            .to_string();
        assert!(err.contains(expected_substr), "got: {err}");
    }
}

#[test]
fn mzd_bundle_rejects_unknown_initramfs_magic_and_bench_dtb_token() {
    use mzd_pack::verify_mzd_bundle_file_strict;

    let tmp = TempDir::new("mzd-bundle-magic-dtb");
    let base_tar = make_mock_base_tar(tmp.path(), 4096);
    let guest_dir = tmp.path().join("guest");
    fs::create_dir_all(&guest_dir).unwrap();
    fs::write(guest_dir.join("demo"), make_arm32_elf(512)).unwrap();
    let lock = tmp.path().join("mzd-kit.lock");
    write_lock_for_bundle(&base_tar, "0.5.2", "fastboot-emmc-boot1", &lock).unwrap();

    // Unknown initramfs magic must fail closed instead of defaulting to `os/initramfs.cpio`.
    let bad_ir = b"NOT_A_VALID_INITRAMFS_MAGIC_PAYLOAD";
    let mut zimage = vec![0xA5u8; 4096];
    zimage[36..40].copy_from_slice(&0x016F_2818u32.to_le_bytes());
    let dtb = {
        let mut d = vec![0u8; 64];
        d[0..4].copy_from_slice(&0xD00D_FEEDu32.to_be_bytes());
        d[4..8].copy_from_slice(&64u32.to_be_bytes());
        d[8..12].copy_from_slice(&40u32.to_be_bytes());
        d[12..16].copy_from_slice(&56u32.to_be_bytes());
        d[16..20].copy_from_slice(&40u32.to_be_bytes());
        d[20..24].copy_from_slice(&17u32.to_be_bytes());
        d[24..28].copy_from_slice(&16u32.to_be_bytes());
        d[36..40].copy_from_slice(&16u32.to_be_bytes());
        d[40..44].copy_from_slice(&1u32.to_be_bytes());
        d[48..52].copy_from_slice(&2u32.to_be_bytes());
        d[52..56].copy_from_slice(&9u32.to_be_bytes());
        d
    };
    let sums = format!(
        "{}  dtb/board.dtb\n{}  initramfs/base.bin\n{}  zImage\n",
        Sha256::hash_bytes(&dtb).to_hex(),
        Sha256::hash_bytes(bad_ir).to_hex(),
        Sha256::hash_bytes(&zimage).to_hex(),
    );
    let bad_base = tmp.path().join("bad-magic-base.tar");
    fs::write(
        &bad_base,
        build_ustar_tar(&[
            ("base/SHA256SUMS", sums.as_bytes()),
            ("base/dtb/board.dtb", &dtb),
            ("base/initramfs/base.bin", bad_ir),
            ("base/zImage", &zimage),
        ]),
    )
    .unwrap();
    let bad_lock = tmp.path().join("bad-magic.lock");
    write_lock_for_bundle(&bad_base, "0.5.2", "fastboot-emmc-boot1", &bad_lock).unwrap();
    let ok_gtoml = guest_dir.join("ok.toml");
    fs::write(
        &ok_gtoml,
        "[guest]\nid = \"demo\"\nname = \"Demo\"\nentrypoint = \"demo\"\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let mut bad_ir_opts = default_pack_opts(
        guest_dir.clone(),
        ok_gtoml.clone(),
        bad_lock,
        bad_base,
        tmp.path().join("bad-magic.mzd"),
    );
    bad_ir_opts.format = OutputFormat::Mzd;
    let err = pack_guest(&bad_ir_opts)
        .expect_err("unrecognized initramfs magic must fail closed")
        .to_string();
    assert!(err.contains("unrecognized initramfs magic"), "got: {err}");

    // P1-3: Single-pass strict verify rejects forbidden bench token inside verified DTB.
    let bench_dtb_path = tmp.path().join("bench.dtb");
    let mut bench_dtb = dtb;
    // Inject `mzd.bench=1` in FDT strings section (valid FDT v17 structure + bench token).
    let tok = b"mzd.bench=1\0";
    let new_total = (bench_dtb.len() + tok.len() + 3) & !3;
    bench_dtb.extend_from_slice(tok);
    bench_dtb.resize(new_total, 0);
    bench_dtb[4..8].copy_from_slice(&(new_total as u32).to_be_bytes());
    bench_dtb[32..36].copy_from_slice(&(tok.len() as u32).to_be_bytes());
    fs::write(&bench_dtb_path, &bench_dtb).unwrap();

    let bench_mzd = tmp.path().join("bench-dtb.mzd");
    let mut bench_opts = default_pack_opts(guest_dir, ok_gtoml, lock, base_tar, bench_mzd.clone());
    bench_opts.format = OutputFormat::Mzd;
    mzd_pack::pack_guest_with_extras(
        &bench_opts,
        &mzd_pack::PackExtras {
            override_dtb: Some(bench_dtb_path),
            ..mzd_pack::PackExtras::default()
        },
    )
    .expect("pack bench-dtb .mzd");
    let err = verify_mzd_bundle_file_strict(&bench_mzd, false, true)
        .expect_err("strict verify must reject mzd.bench=1 in retained DTB")
        .to_string();
    assert!(err.contains("mzd.bench=1"), "got: {err}");
}
