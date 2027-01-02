// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-pack` CLI: single-pass guest, BSP, and sidecar packer/verifier powered by `clap`.

#![forbid(unsafe_code)]

use clap::{Args, Parser, Subcommand};
use mzd_boot_layout::mzd1::{MZD1_CAPS_DEFAULT, MZD1_STAGE1_BUDGET_BYTES};
use mzd_pack::manifest::parse_kit_lock;
use mzd_pack::{
    BaseBundleOptions, OutputFormat, PackExtras, PackOptions, SlotInitramfsOptions,
    Stage1PackOptions, check_lock_bundle_compatibility, pack_base_bundle, pack_guest_with_extras,
    pack_layer_tarball, pack_slot_initramfs, pack_stage1_bin, pack_stage2_overlay,
    verify_live_usb_dir_with_required_files, verify_mzd_bundle_file_with_required_files,
    verify_stage1_bin, write_lock_for_bundle_and_layers,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "mzd-pack",
    version,
    about = "Zero-kernel-compile guest, sidecar, and BSP packer/verifier for Mazda Connect Gen-1"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pack a guest OS + optional sidecar layers onto mzd-kit-base into a Live-USB bundle
    Pack(Box<PackArgs>),
    /// Generate a pinned mzd-kit.lock file for a base bundle and optional layers
    Lock(LockArgs),
    /// Inspect mzd-kit.lock and print JSON metadata (or a single field value)
    LockInfo(LockInfoArgs),
    /// Verify a Live-USB directory using Stage 2 mzd-boot-kexec & mzd-boot-layout directly
    Verify(VerifyArgs),
    /// Pack or verify a Stage 1 bare-metal MZD1 image (mzd-stage1.bin)
    Stage1(Stage1Args),
    /// Pack deterministic Pure-Stock-3.0.35 stage2-overlay.cpio.gz
    Stage2Overlay(Stage2OverlayArgs),
    /// Pack deterministic minimal Stage 1 slot-initramfs.cpio.{lz4,zst,gz,}
    SlotInitramfs(SlotInitramfsArgs),
    /// Pack reproducible mzd-kit-base-<ver>.tar.{zst,gz,} bundle
    BaseBundle(BaseBundleArgs),
    /// Pack a deterministic composable sidecar layer tarball
    Layer(LayerArgs),
}

#[derive(Args)]
struct PackPolicyFlags {
    #[arg(long)]
    allow_host_binary: bool,
    #[arg(long)]
    allow_bench_cmdline: bool,
    #[arg(long)]
    live_only_no_rootfs: bool,
}

#[derive(Args)]
struct PackArgs {
    #[arg(long, default_value = "mzd-guest.toml")]
    guest: PathBuf,
    #[arg(long, default_value = "mzd-kit.lock")]
    lock: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    binary: Option<PathBuf>,
    #[arg(long)]
    base: Option<PathBuf>,
    #[arg(long = "layer", value_parser = parse_kv_path)]
    layers: Vec<(String, PathBuf)>,
    #[arg(long, default_value = "live-usb")]
    format: String,
    #[arg(long)]
    rootfs_dir: Option<PathBuf>,
    #[arg(long)]
    rootfs_tar: Option<PathBuf>,
    #[arg(long)]
    stage1_bin: Option<PathBuf>,
    #[arg(long)]
    stage2_overlay: Option<PathBuf>,
    #[arg(long)]
    slot_initramfs: Option<PathBuf>,
    #[arg(long, hide = true)]
    mzd_boot_initramfs: Option<PathBuf>,
    #[arg(long)]
    out_zip: Option<PathBuf>,
    #[arg(long)]
    out_tar_zst: Option<PathBuf>,
    #[arg(long)]
    version: Option<String>,
    #[arg(long)]
    diag: bool,
    #[arg(long)]
    fast: bool,
    #[arg(long = "override-layer1-bin", value_parser = parse_kv_path)]
    override_layer1_bin: Vec<(String, PathBuf)>,
    #[arg(long)]
    override_init_dir: Option<PathBuf>,
    #[arg(long)]
    override_kernel: Option<PathBuf>,
    #[arg(long)]
    override_dtb: Option<PathBuf>,
    #[command(flatten)]
    policy: PackPolicyFlags,
}

#[derive(Args)]
struct LockArgs {
    #[arg(long)]
    base: PathBuf,
    #[arg(long, default_value = "0.2.0")]
    kit_version: String,
    #[arg(long, default_value = "fastboot-emmc-boot1")]
    profile: String,
    #[arg(long = "layer", value_parser = parse_kv_path)]
    layers: Vec<(String, PathBuf)>,
    #[arg(long, default_value = "mzd-kit.lock")]
    out: PathBuf,
}

#[derive(Args)]
struct LockInfoArgs {
    #[arg(long, default_value = "mzd-kit.lock")]
    lock: PathBuf,
    /// Optional single field to print raw: kit_version, profile, base_bundle, base_sha256, or layer.<id>.<bundle|sha256>
    #[arg(long)]
    field: Option<String>,
}

#[derive(Args)]
#[command(group(
    clap::ArgGroup::new("verify_target")
        .required(true)
        .args(["dir", "bundle"])
))]
struct VerifyArgs {
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Verify a single-file .mzd OS bundle archive instead of a loose USB directory
    #[arg(long)]
    bundle: Option<PathBuf>,
    #[arg(long)]
    allow_no_rootfs: bool,
    #[arg(long)]
    strict_consumer: bool,
    /// Fail closed unless the packed guest initramfs contains this non-empty regular file path (repeatable)
    #[arg(long = "require-initramfs-file")]
    require_initramfs_files: Vec<String>,
}

#[derive(Args)]
struct Stage1Args {
    /// Verify an existing mzd-stage1.bin instead of packing
    #[arg(long)]
    verify: Option<PathBuf>,
    #[arg(long)]
    stub: Option<PathBuf>,
    #[arg(long)]
    uboot: Option<PathBuf>,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long, default_value = "2.0.0")]
    semver: String,
    #[arg(long, default_value_t = 2)]
    abi: u16,
    #[arg(long, value_parser = parse_u32_radix, default_value_t = MZD1_CAPS_DEFAULT)]
    caps: u32,
    #[arg(long, default_value_t = MZD1_STAGE1_BUDGET_BYTES)]
    max_bytes: usize,
    #[arg(long)]
    epoch: Option<u64>,
}

#[derive(Args)]
struct Stage2OverlayArgs {
    #[arg(long)]
    option_a2_bin: PathBuf,
    #[arg(long)]
    carrier_bin: PathBuf,
    #[arg(long)]
    kexec_ko: PathBuf,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Args)]
struct SlotInitramfsArgs {
    #[arg(long)]
    base_initramfs: Option<PathBuf>,
    #[arg(long)]
    busybox_bin: Option<PathBuf>,
    #[arg(long)]
    firmware_dir: Option<PathBuf>,
    #[arg(long)]
    slot_init: PathBuf,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Args)]
struct BaseBundleArgs {
    #[arg(long)]
    kit_version: String,
    #[arg(long, default_value = "fastboot-emmc-boot1")]
    profile: String,
    #[arg(long)]
    zimage: PathBuf,
    #[arg(long)]
    dtb: PathBuf,
    #[arg(long)]
    initramfs: PathBuf,
    #[arg(long)]
    kexec_ko: Option<PathBuf>,
    #[arg(long)]
    stage1_bin: Option<PathBuf>,
    #[arg(long)]
    stage2_overlay: Option<PathBuf>,
    #[arg(long)]
    slot_initramfs: Option<PathBuf>,
    #[arg(long)]
    allow_no_proprietary_firmware: bool,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Args)]
struct LayerArgs {
    #[arg(long)]
    dir: PathBuf,
    #[arg(long)]
    id: String,
    #[arg(long)]
    version: Option<String>,
    #[arg(long)]
    out: PathBuf,
}

fn parse_kv_path(raw: &str) -> Result<(String, PathBuf), String> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| format!("invalid `{raw}` (expected `<key>=<path>`)"))?;
    if k.is_empty() || v.is_empty() {
        return Err(format!(
            "invalid `{raw}` (expected non-empty `<key>=<path>`)"
        ));
    }
    Ok((k.to_string(), PathBuf::from(v)))
}

fn parse_u32_radix(raw: &str) -> Result<u32, String> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|e| format!("invalid hex `{raw}`: {e}"))
    } else {
        s.parse::<u32>()
            .map_err(|e| format!("invalid u32 `{raw}`: {e}"))
    }
}

fn run_pack(a: PackArgs) -> i32 {
    if a.mzd_boot_initramfs.is_some() {
        eprintln!(
            "error: --mzd-boot-initramfs was retired in Two-Stage (#37/#38); pass --slot-initramfs instead"
        );
        return 2;
    }
    let format = match a.format.as_str() {
        "live-usb" => OutputFormat::LiveUsb,
        "mzd" => OutputFormat::Mzd,
        "split-toob" | "both" => {
            eprintln!(
                "error: --format `{}` was retired; use `--format mzd` or `--format live-usb`",
                a.format
            );
            return 2;
        }
        other => {
            eprintln!("error: invalid --format `{other}` (expected `mzd` or `live-usb`)");
            return 2;
        }
    };
    let guest_dir = a
        .guest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let opts = PackOptions {
        guest_dir,
        guest_manifest_path: a.guest,
        lock_path: a.lock,
        binary_override: a.binary,
        base_bundle_override: a.base,
        layer_overrides: a.layers.into_iter().collect::<BTreeMap<_, _>>(),
        out_dir: a.out,
        format,
        rootfs_dir: a.rootfs_dir,
        rootfs_tar: a.rootfs_tar,
        stage1_bin: a.stage1_bin,
        stage2_overlay: a.stage2_overlay,
        slot_initramfs: a.slot_initramfs,
        allow_host_binary: a.policy.allow_host_binary,
        allow_bench_cmdline: a.policy.allow_bench_cmdline,
        allow_live_only_no_rootfs: a.policy.live_only_no_rootfs,
    };
    let extras = PackExtras {
        version_override: a.version,
        diag: a.diag,
        fast: a.fast,
        out_zip: a.out_zip,
        out_tar_zst: a.out_tar_zst,
        override_layer1_bins: a.override_layer1_bin.into_iter().collect(),
        override_init_dir: a.override_init_dir,
        override_kernel: a.override_kernel,
        override_dtb: a.override_dtb,
    };
    match pack_guest_with_extras(&opts, &extras) {
        Ok(rep) => {
            for w in &rep.compat_warnings {
                eprintln!("MZD_COMPAT_WARN: {w}");
            }
            println!(
                "MZD_PACK_OK: guest={} kit={} profile={} layers={} initramfs={}B elapsed_ms={}",
                rep.guest_id,
                rep.kit_version,
                rep.profile,
                rep.layers_applied.len(),
                rep.final_initramfs_bytes,
                rep.elapsed.as_millis()
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_PACK_FAIL: {e}");
            1
        }
    }
}

#[derive(Serialize)]
struct LockInfoJson {
    schema: u32,
    kit_version: String,
    profile: String,
    base_bundle: String,
    base_sha256: String,
    layers: Vec<LockLayerJson>,
}

#[derive(Serialize)]
struct LockLayerJson {
    id: String,
    bundle: String,
    sha256: String,
}

fn run_lock_info(a: LockInfoArgs) -> i32 {
    let text = match fs::read_to_string(&a.lock) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("MZD_LOCK_INFO_FAIL: read {}: {e}", a.lock.display());
            return 1;
        }
    };
    let lock = match parse_kit_lock(&text) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("MZD_LOCK_INFO_FAIL: {e}");
            return 1;
        }
    };
    if let Some(ref field) = a.field {
        let val = match field.as_str() {
            "kit_version" => Some(lock.kit_version),
            "profile" => Some(lock.profile),
            "base_bundle" => Some(lock.base_bundle.display().to_string()),
            "base_sha256" => Some(lock.base_sha256.to_hex()),
            other => other.strip_prefix("layer.").and_then(|rest| {
                let (id, key) = rest.split_once('.')?;
                let layer = lock.layers.iter().find(|l| l.id == id)?;
                match key {
                    "bundle" => Some(layer.bundle.display().to_string()),
                    "sha256" => Some(layer.sha256.to_hex()),
                    _ => None,
                }
            }),
        };
        match val {
            Some(v) => {
                println!("{v}");
                return 0;
            }
            None => {
                eprintln!("MZD_LOCK_INFO_FAIL: unknown field `{field}`");
                return 2;
            }
        }
    }
    let out = LockInfoJson {
        schema: lock.schema,
        kit_version: lock.kit_version,
        profile: lock.profile,
        base_bundle: lock.base_bundle.display().to_string(),
        base_sha256: lock.base_sha256.to_hex(),
        layers: lock
            .layers
            .into_iter()
            .map(|l| LockLayerJson {
                id: l.id,
                bundle: l.bundle.display().to_string(),
                sha256: l.sha256.to_hex(),
            })
            .collect(),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&out).expect("serialize LockInfoJson")
    );
    0
}

fn run_stage1(a: Stage1Args) -> i32 {
    if let Some(bin) = a.verify {
        return match verify_stage1_bin(&bin, a.max_bytes) {
            Ok(rep) => {
                println!(
                    "MZD1_VERIFY_OK: bytes={} semver={} abi={} caps=0x{:x} hdr_crc=0x{:08x} pay_crc=0x{:08x} sha256={}",
                    rep.total_bytes,
                    rep.header.semver_string(),
                    rep.header.abi_ver,
                    rep.header.caps_bitmap,
                    rep.header.hdr_crc32,
                    rep.header.payload_crc32,
                    rep.sha256
                );
                0
            }
            Err(e) => {
                eprintln!("MZD1_VERIFY_FAIL: {e}");
                1
            }
        };
    }
    let (Some(stub), Some(uboot), Some(out)) = (a.stub, a.uboot, a.out) else {
        eprintln!(
            "error: stage1 pack requires --stub, --uboot, and --out (or pass --verify <BIN>)"
        );
        return 2;
    };
    let epoch = a.epoch.unwrap_or_else(|| {
        std::env::var("SOURCE_DATE_EPOCH")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    });
    match pack_stage1_bin(&Stage1PackOptions {
        stub_path: &stub,
        uboot_path: &uboot,
        out_path: &out,
        semver: &a.semver,
        abi_ver: a.abi,
        caps: a.caps,
        max_bytes: a.max_bytes,
        epoch_s: epoch,
    }) {
        Ok(rep) => {
            println!(
                "MZD1_PACKED_OK: out={} bytes={} semver={} abi={} hdr_crc=0x{:08x} pay_crc=0x{:08x} sha256={}",
                out.display(),
                rep.total_bytes,
                rep.header.semver_string(),
                rep.header.abi_ver,
                rep.header.hdr_crc32,
                rep.header.payload_crc32,
                rep.sha256
            );
            0
        }
        Err(e) => {
            eprintln!("MZD1_PACK_FAIL: {e}");
            1
        }
    }
}

fn run_lock(a: LockArgs) -> i32 {
    match write_lock_for_bundle_and_layers(&a.base, &a.kit_version, &a.profile, &a.layers, &a.out) {
        Ok(lock) => {
            for w in check_lock_bundle_compatibility(&a.base, &lock) {
                eprintln!("MZD_COMPAT_WARN: {w}");
            }
            println!(
                "MZD_LOCK_OK: out={} sha256={} layers={}",
                a.out.display(),
                lock.base_sha256.to_hex(),
                lock.layers.len()
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_LOCK_FAIL: {e}");
            1
        }
    }
}

fn run_verify(a: VerifyArgs) -> i32 {
    let res = if let Some(ref bundle) = a.bundle {
        verify_mzd_bundle_file_with_required_files(
            bundle,
            a.allow_no_rootfs,
            a.strict_consumer,
            &a.require_initramfs_files,
        )
    } else if let Some(ref dir) = a.dir {
        verify_live_usb_dir_with_required_files(
            dir,
            a.allow_no_rootfs,
            a.strict_consumer,
            &a.require_initramfs_files,
        )
    } else {
        unreachable!("clap ArgGroup enforces --dir or --bundle");
    };
    match res {
        Ok(m) => {
            println!(
                "MZD_VERIFY_OK: name={} board={} kernel={} dtb={} initramfs={}",
                m.name,
                m.board,
                m.kernel.display(),
                m.dtb.display(),
                m.initramfs
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<none>".to_string())
            );
            0
        }
        Err(e) => {
            eprintln!("MZD_VERIFY_FAIL: {e}");
            1
        }
    }
}

fn print_artifact_result(
    tag: &str,
    res: Result<mzd_pack::ArtifactReport, mzd_pack::PackError>,
) -> i32 {
    match res {
        Ok(rep) => {
            if let Some(raw) = rep.raw_bytes {
                println!(
                    "{tag}_OK: out={} bytes={} raw_cpio={} sha256={}",
                    rep.out_path.display(),
                    rep.bytes,
                    raw,
                    rep.sha256
                );
            } else {
                println!(
                    "{tag}_OK: out={} bytes={} sha256={}",
                    rep.out_path.display(),
                    rep.bytes,
                    rep.sha256
                );
            }
            0
        }
        Err(e) => {
            eprintln!("{tag}_FAIL: {e}");
            1
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.cmd {
        Cmd::Pack(a) => run_pack(*a),
        Cmd::Lock(a) => run_lock(a),
        Cmd::LockInfo(a) => run_lock_info(a),
        Cmd::Verify(a) => run_verify(a),
        Cmd::Stage1(a) => run_stage1(a),
        Cmd::Stage2Overlay(a) => print_artifact_result(
            "MZD_STAGE2_OVERLAY",
            pack_stage2_overlay(&a.option_a2_bin, &a.carrier_bin, &a.kexec_ko, &a.out),
        ),
        Cmd::SlotInitramfs(a) => print_artifact_result(
            "MZD_SLOT_INITRAMFS",
            pack_slot_initramfs(&SlotInitramfsOptions {
                base_initramfs: a.base_initramfs,
                busybox_bin: a.busybox_bin,
                firmware_dir: a.firmware_dir,
                slot_init: a.slot_init,
                out_path: a.out,
            }),
        ),
        Cmd::BaseBundle(a) => print_artifact_result(
            "MZD_KIT_BASE_BUNDLE",
            pack_base_bundle(&BaseBundleOptions {
                kit_version: a.kit_version,
                profile: a.profile,
                zimage: a.zimage,
                dtb: a.dtb,
                initramfs: a.initramfs,
                kexec_ko: a.kexec_ko,
                stage1_bin: a.stage1_bin,
                stage2_overlay: a.stage2_overlay,
                slot_initramfs: a.slot_initramfs,
                proprietary_firmware_included: !a.allow_no_proprietary_firmware,
                out_bundle: a.out,
            }),
        ),
        Cmd::Layer(a) => print_artifact_result(
            "MZD_LAYER",
            pack_layer_tarball(&a.dir, &a.id, a.version.as_deref(), &a.out),
        ),
    };
    ExitCode::from(code as u8)
}
