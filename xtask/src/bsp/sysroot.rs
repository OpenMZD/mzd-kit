// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-sysroot`: Debian 12 Bookworm `armhf` sysroot, BusyBox base initramfs,
//! deterministic Mozilla CA bundle, and pinned public runtime firmware builder.

use crate::bsp::cpio_pack::write_reproducible_newc_cpio;
use crate::bsp::{
    chown_from_env, copy_file_mode, ensure_container_xtask, ensure_kernel_builder_image,
    ensure_safe_out_dir, fetch_verified_tarball, host_uid_gid, resolve_jailed_file, run_capture,
    run_status, sha256_file, symlink_force, verify_busybox_elf_and_applets,
    verify_elf_dt_needed_closure,
};
use clap::Args;
use flate2::read::GzDecoder;
use mzd_pack::archive::compress_gzip_deterministic;
use mzd_pack::parse_all_newc_entries;
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const WL128X_SR_FW_SHA256: &str =
    "b1981c5f9448a71ff9854b1057efb86eae56749cb69195a3506c6e74f7c00fa6";
pub const WL128X_NVS_BYTES: usize = 1113;
/// Byte offset of `struct wl128x_nvs_file.general_params.dual_mode_select`
/// (`WL1271_INI_NVS_SECTION_SIZE` 468 + `offsetof(wl128x_ini_general_params, dual_mode_select)` 9 = 477),
/// verified against Linux 7.3.7 `drivers/net/wireless/ti/wlcore/ini.h` (packed struct, zero NVS CRC).
pub const WL128X_NVS_DUAL_MODE_SELECT_OFFSET: usize = 468 + 9;

/// Enforce 2.4 GHz-only RF operation (`dual_mode_select = 0x00`, disabling dead 5 GHz `enable_11a`
/// on Mazda Connect Gen-1's 2.4 GHz-only `WL1285Q` PCB) on a 1,113-byte `wl128x-nvs.bin` buffer.
/// Preserves every other calibration byte verbatim (idempotent on factory `mtd5` NVS dumps).
pub fn enforce_wl128x_nvs_24ghz_only(nvs: &mut [u8]) -> Result<bool, String> {
    if nvs.len() != WL128X_NVS_BYTES {
        return Err(format!(
            "wl128x-nvs.bin size mismatch: got {} B, expected {WL128X_NVS_BYTES} B",
            nvs.len()
        ));
    }
    let prev = nvs[WL128X_NVS_DUAL_MODE_SELECT_OFFSET];
    nvs[WL128X_NVS_DUAL_MODE_SELECT_OFFSET] = 0x00;
    Ok(prev != 0x00)
}

/// Stage `src` to `dst` (`0o644`), enforcing exact `1,113 B` length and `dual_mode_select = 0x00`
/// so `wlcore` boots with `enable_11a = 0` and zero dead 5 GHz scan channels on Mazda Gen-1.
pub fn stage_wl128x_nvs_24ghz_only(src: &Path, dst: &Path) -> Result<bool, String> {
    let mut data = fs::read(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let patched = enforce_wl128x_nvs_24ghz_only(&mut data)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let _ = fs::remove_file(dst);
    fs::write(dst, &data).map_err(|e| format!("write {}: {e}", dst.display()))?;
    fs::set_permissions(dst, fs::Permissions::from_mode(0o644))
        .map_err(|e| format!("chmod {}: {e}", dst.display()))?;
    Ok(patched)
}

/// Verify a staged `wl128x-nvs.bin` file is exactly `1,113 B` with `dual_mode_select == 0x00`.
pub fn verify_wl128x_nvs_24ghz_only(path: &Path) -> Result<(), String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if data.len() != WL128X_NVS_BYTES {
        return Err(format!(
            "{} size mismatch: got {} B, expected {WL128X_NVS_BYTES} B",
            path.display(),
            data.len()
        ));
    }
    let dms = data[WL128X_NVS_DUAL_MODE_SELECT_OFFSET];
    if dms != 0x00 {
        return Err(format!(
            "{} has dual_mode_select=0x{dms:02x} at offset {WL128X_NVS_DUAL_MODE_SELECT_OFFSET} (expected 0x00 for 2.4 GHz-only Mazda Gen-1 WL1285Q)",
            path.display()
        ));
    }
    Ok(())
}

/// Upstream linux-firmware release that [`USB_WIFI_FW`] is pinned to. Debian 12 predates several of
/// these files.
const LINUX_FIRMWARE_TAG: &str = "20261224";

/// USB Wi-Fi dongle firmware (#60): `(SHA-256, path in linux-firmware, path under /lib/firmware)`.
pub const USB_WIFI_FW: &[(&str, &str, &str)] = &[
    // Realtek rtw88 (802.11ac)
    (
        "abdcca4e8bf76ebfba23d433de310ffefebd0ff9d01990639d4cd9602b32b71a",
        "rtw88/rtw8812a_fw.bin",
        "rtw88/rtw8812a_fw.bin",
    ),
    (
        "aa6bf9d62b2d2d8a37254fd6d917ba2839888cdedc21850d4481874cb1d3d7cb",
        "rtw88/rtw8814a_fw.bin",
        "rtw88/rtw8814a_fw.bin",
    ),
    (
        "4693ece655044d96f81bd3f3e8db14dc352b493219c4fd0a75788a6fbd9eac3c",
        "rtw88/rtw8821a_fw.bin",
        "rtw88/rtw8821a_fw.bin",
    ),
    (
        "2ef409bc418549fcf294061dd0cae1fc22fd9da79b60524950b25de18732f3f0",
        "rtw88/rtw8821c_fw.bin",
        "rtw88/rtw8821c_fw.bin",
    ),
    (
        "a72da690597bfa99d8eb6fc2ab090d18d8ad92ac2befd35db1c9e3662d8d8418",
        "rtw88/rtw8822b_fw.bin",
        "rtw88/rtw8822b_fw.bin",
    ),
    (
        "3deecb31210986d98cdbfb000391e08d602a6eee4ffc883969faa2b907ab03ba",
        "rtw88/rtw8822c_fw.bin",
        "rtw88/rtw8822c_fw.bin",
    ),
    // With CONFIG_PM=y the RTL8822C driver refuses to bring the link up without this one too.
    (
        "6717fc6ff426a74571ac4f04cd9698fb2f356012c05c58aa64cf21ceb6b958a2",
        "rtw88/rtw8822c_wow_fw.bin",
        "rtw88/rtw8822c_wow_fw.bin",
    ),
    // Realtek rtw89 (802.11ax/be), newest format Linux 7.3.7 loads
    (
        "1c4ccb5fa06bf5649146025e95993db66876a1fbc0bd766ec05686587f69c1b7",
        "rtw89/rtw8851b_fw-1.bin",
        "rtw89/rtw8851b_fw-1.bin",
    ),
    (
        "fdb5513cf7372440d7980a61aa4b753b192b056734a978458ae4a4ef7f4b2c1e",
        "rtw89/rtw8852a_fw-1.bin",
        "rtw89/rtw8852a_fw-1.bin",
    ),
    (
        "24b336d8fba537487748d2504e951dcb6da18854de61e265ec893e00d200a678",
        "rtw89/rtw8852b_fw-2.bin",
        "rtw89/rtw8852b_fw-2.bin",
    ),
    (
        "e988277807b3b5e7e9c695bad12c5c6a08488f3d787091208c680813585845f3",
        "rtw89/rtw8852c_fw-2.bin",
        "rtw89/rtw8852c_fw-2.bin",
    ),
    (
        "d11927f593c82879bd0437435475d7915a60932374747984b3dc906a23009dea",
        "rtw89/rtw8922a_fw-4.bin",
        "rtw89/rtw8922a_fw-4.bin",
    ),
    // MediaTek mt76x0u / mt7921u / mt7925u
    (
        "538d08c08f8fb5aa05cacf34e49aeb307e8b2dc094407fc655fbf3580c893953",
        "mediatek/mt7610e.bin",
        "mediatek/mt7610e.bin",
    ),
    (
        "66adf9aef58a44ae8d3b572f81eb8d9c7ca7a67e72d2367ae9c2972a080d7935",
        "mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin",
        "mediatek/WIFI_MT7961_patch_mcu_1_2_hdr.bin",
    ),
    (
        "2a4718927c29a557463a42b7cb79172dac985bf4a2d9889c61c8c1defece48b8",
        "mediatek/WIFI_RAM_CODE_MT7961_1.bin",
        "mediatek/WIFI_RAM_CODE_MT7961_1.bin",
    ),
    (
        "c880a125a2928087fe3ac8a57798aff22a26ea2c57cf55f8c8cea4f1410354e5",
        "mediatek/mt7925/WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
        "mediatek/mt7925/WIFI_MT7925_PATCH_MCU_1_1_hdr.bin",
    ),
    (
        "968a760775503fdc695b8e62b8a82251feb3fa791b9feda38486b6c6a6c24a07",
        "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
        "mediatek/mt7925/WIFI_RAM_CODE_MT7925_1_1.bin",
    ),
    // MediaTek mt76x2u (loaded without the mediatek/ prefix)
    (
        "f7e52492f58088cae50e51a54cca68e4abc5b74f7d0b6b731dbb4c04465a94b6",
        "mediatek/mt7662.bin",
        "mt7662.bin",
    ),
    (
        "6f0e871268f6e4d99196d90d89bcc09fe493d010366260a2cfcaa5dd66095f8c",
        "mediatek/mt7662_rom_patch.bin",
        "mt7662_rom_patch.bin",
    ),
    // License texts that must travel with the binaries
    (
        "a61351665b4f264f6c631364f85b907d8f8f41f8b369533ef4021765f9f3b62e",
        "LICENSES/LICENCE.rtlwifi-firmware.txt",
        "LICENCE.rtlwifi-firmware.txt",
    ),
    (
        "a90d3f66704d85889945fec5525ea77622549da83aced1aac99828383f8f1805",
        "LICENSES/LICENCE.mediatek",
        "LICENCE.mediatek",
    ),
    (
        "8568352b57f3574f9d5b2753cdb7c6e5eb2b79e82fbb9c9ba6566947467ef508",
        "LICENSES/LICENCE.ralink-a-mediatek-company-firmware",
        "LICENCE.ralink-a-mediatek-company-firmware",
    ),
];

pub const REQUIRED_BUSYBOX_APPLETS: &[&str] = &[
    "ash",
    "switch_root",
    "sha256sum",
    "udhcpc",
    "dumpleases",
    "renice",
];

#[derive(Args)]
pub struct BuildSysrootArgs {
    /// Destination sysroot directory (default: work/sysroot)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Debian Bookworm Docker image (default: content-hashed mzd-kernel-builder:<sha12>)
    #[arg(long)]
    pub image: Option<String>,
    /// Optional Bookworm Rust builder image used to compile container xtask binary
    #[arg(long)]
    pub rust_image: Option<String>,
    /// Optional proprietary blobs directory (TI128x_INIT.bts + optional 1113B wl128x-nvs.bin)
    #[arg(long)]
    pub blobs_dir: Option<PathBuf>,
    /// Execute directly inside the Linux kernel-builder container
    #[arg(long)]
    pub in_container: bool,
}

const SEEDS: &[&str] = &[
    "libc6:armhf",
    "libstdc++6:armhf",
    "libgcc-s1:armhf",
    "libdrm2:armhf",
    "libexpat1:armhf",
    "zlib1g:armhf",
    "bluez:armhf",
    "dbus-daemon:armhf",
    "dbus-system-bus-common",
    "dbus-session-bus-common",
    "hostapd:armhf",
    "wpasupplicant:armhf",
    "iw:armhf",
    "iptables:armhf",
    "ca-certificates",
    "libcrypt1:armhf",
    "alsa-utils:armhf",
    "libasound2-data",
    "v4l-utils:armhf",
];

fn skip_base_pkg(base: &str) -> bool {
    const EXACT: &[&str] = &[
        "debconf",
        "dpkg",
        "perl",
        "init-system-helpers",
        "sysvinit",
        "systemd",
        "udev",
        "kmod",
        "adduser",
        "passwd",
        "base-passwd",
        "media-types",
        "openssl",
        "sensible-utils",
        "whiptail",
        "dialog",
        "lsof",
        "procps",
        "psmisc",
        "netbase",
        "lsb-base",
    ];
    const PREFIXES: &[&str] = &[
        "debconf-",
        "dpkg-",
        "perl-",
        "init-system-helpers-",
        "sysvinit-",
        "systemd-",
        "udev-",
        "kmod-",
        "adduser-",
        "passwd-",
        "openssl-",
    ];
    EXACT.contains(&base) || PREFIXES.iter().any(|p| base.starts_with(p))
}

fn apt_candidate(pkg: &str) -> Option<String> {
    let out = run_capture(
        Command::new("apt-cache").args(["policy", pkg]),
        "apt-cache policy",
    )
    .ok()?;
    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Candidate:") {
            let cand = rest.trim();
            if !cand.is_empty() && cand != "(none)" {
                return Some(cand.to_string());
            }
        }
    }
    None
}

fn resolve_apt_packages() -> Result<BTreeSet<String>, String> {
    let mut seen = BTreeSet::new();
    let mut resolved = BTreeSet::new();
    let mut queue: VecDeque<String> = SEEDS.iter().map(|s| (*s).to_string()).collect();

    while let Some(mut pkg) = queue.pop_front() {
        if !seen.insert(pkg.clone()) {
            continue;
        }
        let base = pkg.split(':').next().unwrap_or(&pkg);
        if skip_base_pkg(base) && !SEEDS.contains(&pkg.as_str()) {
            continue;
        }
        if apt_candidate(&pkg).is_none() {
            if pkg.ends_with(":armhf") && apt_candidate(base).is_some() {
                pkg = base.to_string();
            } else {
                continue;
            }
        }
        resolved.insert(pkg.clone());
        let deps = run_capture(
            Command::new("apt-cache").args([
                "depends",
                "--no-recommends",
                "--no-suggests",
                "--no-conflicts",
                "--no-breaks",
                "--no-replaces",
                "--no-enhances",
                &pkg,
            ]),
            "apt-cache depends",
        )
        .unwrap_or_default();
        for line in deps.lines() {
            let trimmed = line.trim();
            let raw_dep = trimmed
                .strip_prefix("Depends:")
                .or_else(|| trimmed.strip_prefix("PreDepends:"));
            if let Some(rest) = raw_dep {
                let d = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c| c == '<' || c == '>');
                if d.is_empty() {
                    continue;
                }
                let dep = if d.contains(':') {
                    d.to_string()
                } else {
                    format!("{d}:armhf")
                };
                if !seen.contains(&dep) {
                    queue.push_back(dep);
                }
            }
        }
    }
    Ok(resolved)
}

fn enable_debian_nonfree_apt_sources() -> Result<(), String> {
    let deb822 = Path::new("/etc/apt/sources.list.d/debian.sources");
    if deb822.is_file() {
        let txt = fs::read_to_string(deb822).map_err(|e| format!("read debian.sources: {e}"))?;
        let updated: String = txt
            .lines()
            .map(|l| {
                if l.trim() == "Components: main" {
                    "Components: main non-free-firmware non-free".to_string()
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(deb822, updated).map_err(|e| format!("write debian.sources: {e}"))?;
        return Ok(());
    }
    let list = Path::new("/etc/apt/sources.list");
    if list.is_file() {
        let txt = fs::read_to_string(list).map_err(|e| format!("read sources.list: {e}"))?;
        let updated: String = txt
            .lines()
            .map(|l| {
                if let Some(prefix) = l.strip_suffix(" main") {
                    format!("{prefix} main non-free-firmware non-free")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(list, updated).map_err(|e| format!("write sources.list: {e}"))?;
    }
    Ok(())
}

fn extract_debs_in_dir(deb_dir: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("mkdir {}: {e}", dest.display()))?;
    let mut debs: Vec<PathBuf> = fs::read_dir(deb_dir)
        .map_err(|e| format!("read_dir {}: {e}", deb_dir.display()))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("deb"))
        .collect();
    debs.sort();
    for deb in debs {
        run_status(
            Command::new("dpkg-deb").arg("-x").arg(&deb).arg(dest),
            &format!("dpkg-deb -x {}", deb.display()),
        )?;
    }
    Ok(())
}

fn stage_busybox_and_firmware(out_dir: &Path) -> Result<(), String> {
    let bb_debs = Path::new("/tmp/bb-debs");
    let bb_extract = Path::new("/tmp/bb-extract");
    let bb_stage = Path::new("/tmp/bb-stage");
    for d in [bb_debs, bb_extract, bb_stage] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
    }
    run_status(
        Command::new("apt-get")
            .args(["download", "-qq", "busybox-static:armhf"])
            .current_dir(bb_debs),
        "apt-get download busybox-static:armhf",
    )?;
    extract_debs_in_dir(bb_debs, bb_extract)?;
    let bb_src = [
        bb_extract.join("bin/busybox"),
        bb_extract.join("usr/bin/busybox"),
    ]
    .into_iter()
    .find(|p| fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()))
    .ok_or_else(|| "busybox missing from busybox-static:armhf".to_string())?;
    let bb_bytes = fs::read(&bb_src).map_err(|e| format!("read busybox: {e}"))?;
    verify_busybox_elf_and_applets(&bb_bytes, REQUIRED_BUSYBOX_APPLETS)?;
    copy_file_mode(&bb_src, &bb_stage.join("bin/busybox"), 0o755)?;
    let cpio = write_reproducible_newc_cpio(bb_stage, &[])?;
    let gz = compress_gzip_deterministic(&cpio).map_err(|e| format!("gzip busybox cpio: {e}"))?;
    fs::write(out_dir.join("initramfs.cpio.gz"), gz)
        .map_err(|e| format!("write initramfs.cpio.gz: {e}"))?;

    let fw_debs = Path::new("/tmp/fw-debs");
    let fw_extract = Path::new("/tmp/fw-extract");
    for d in [fw_debs, fw_extract] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
    }
    run_status(
        Command::new("apt-get")
            .args([
                "download",
                "-qq",
                "firmware-ti-connectivity",
                "firmware-misc-nonfree",
                "wireless-regdb",
            ])
            .current_dir(fw_debs),
        "apt-get download firmware debs",
    )?;
    extract_debs_in_dir(fw_debs, fw_extract)?;
    let fw_canon = fs::canonicalize(fw_extract).map_err(|e| format!("canon fw_extract: {e}"))?;

    let sr_src = resolve_jailed_file(
        &fw_canon,
        Path::new("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin"),
    )
    .ok_or_else(|| "wl128x-fw-5-sr.bin missing from firmware-ti-connectivity".to_string())?;
    copy_file_mode(
        &sr_src,
        &out_dir.join("wl128x-fw5/wl128x-fw-5-sr.bin"),
        0o644,
    )?;

    let nvs1271_src = resolve_jailed_file(
        &fw_canon,
        Path::new("lib/firmware/ti-connectivity/wl1271-nvs.bin"),
    )
    .ok_or_else(|| "wl1271-nvs.bin missing from firmware-ti-connectivity".to_string())?;
    copy_file_mode(
        &nvs1271_src,
        &out_dir.join("cmu-bins/lib/firmware/ti-connectivity/wl1271-nvs.bin"),
        0o644,
    )?;
    let nvs128x_src = resolve_jailed_file(
        &fw_canon,
        Path::new("lib/firmware/ti-connectivity/wl128x-nvs.bin"),
    )
    .ok_or_else(|| "wl128x-nvs.bin missing from firmware-ti-connectivity".to_string())?;
    stage_wl128x_nvs_24ghz_only(
        &nvs128x_src,
        &out_dir.join("cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin"),
    )?;
    let sdma = resolve_jailed_file(&fw_canon, Path::new("lib/firmware/imx/sdma/sdma-imx6q.bin"))
        .ok_or_else(|| "sdma-imx6q.bin missing from firmware-misc-nonfree".to_string())?;
    copy_file_mode(&sdma, &out_dir.join("sdma-imx6q.bin"), 0o644)?;

    let (reg_db, reg_p7s) =
        if resolve_jailed_file(&fw_canon, Path::new("lib/firmware/regulatory.db-upstream"))
            .is_some()
        {
            (
                "lib/firmware/regulatory.db-upstream",
                "lib/firmware/regulatory.db.p7s-upstream",
            )
        } else {
            (
                "lib/firmware/regulatory.db",
                "lib/firmware/regulatory.db.p7s",
            )
        };
    let db_src = resolve_jailed_file(&fw_canon, Path::new(reg_db))
        .ok_or_else(|| format!("{reg_db} missing"))?;
    let p7s_src = resolve_jailed_file(&fw_canon, Path::new(reg_p7s))
        .ok_or_else(|| format!("{reg_p7s} missing"))?;
    copy_file_mode(&db_src, &out_dir.join("regulatory.db"), 0o644)?;
    copy_file_mode(&p7s_src, &out_dir.join("regulatory.db.p7s"), 0o644)?;
    Ok(())
}

fn fetch_usb_wifi_firmware(fw_dir: &Path) -> Result<(), String> {
    for &(sha, src, dst) in USB_WIFI_FW {
        fetch_verified_tarball(
            &fw_dir.join(dst),
            sha,
            &[
                &format!("https://gitlab.com/kernel-firmware/linux-firmware/-/raw/{LINUX_FIRMWARE_TAG}/{src}"),
                &format!("https://git.kernel.org/pub/scm/linux/kernel/git/firmware/linux-firmware.git/plain/{src}?h={LINUX_FIRMWARE_TAG}"),
            ],
        )?;
    }
    Ok(())
}

fn build_sysroot_inner(out_dir: &Path) -> Result<(), String> {
    enable_debian_nonfree_apt_sources()?;
    run_status(
        Command::new("dpkg").args(["--add-architecture", "armhf"]),
        "dpkg --add-architecture armhf",
    )?;
    run_status(
        Command::new("apt-get")
            .args(["update", "-qq"])
            .env("DEBIAN_FRONTEND", "noninteractive"),
        "apt-get update",
    )?;

    let resolved = resolve_apt_packages()?;
    let debs_dir = Path::new("/tmp/debs");
    let stage_root = Path::new("/tmp/stage-root");
    for d in [debs_dir, stage_root] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
    }
    let mut dl = Command::new("apt-get");
    dl.args(["download", "-qq"]).current_dir(debs_dir);
    for pkg in &resolved {
        dl.arg(pkg);
    }
    run_status(&mut dl, "apt-get download armhf sysroot packages")?;
    extract_debs_in_dir(debs_dir, stage_root)?;

    if stage_root.join("usr/lib/arm-linux-gnueabihf").is_dir()
        && fs::symlink_metadata(stage_root.join("lib/arm-linux-gnueabihf")).is_err()
    {
        symlink_force(
            "../usr/lib/arm-linux-gnueabihf",
            &stage_root.join("lib/arm-linux-gnueabihf"),
        )?;
    }
    for (dst, cands) in [
        ("usr/bin/iw", &["sbin/iw", "usr/sbin/iw", "bin/iw"][..]),
        ("usr/sbin/wpa_supplicant", &["sbin/wpa_supplicant"][..]),
        (
            "usr/sbin/xtables-legacy-multi",
            &["sbin/xtables-legacy-multi"][..],
        ),
    ] {
        if fs::symlink_metadata(stage_root.join(dst)).is_err() {
            for &c in cands {
                let p = stage_root.join(c);
                if p.is_file() {
                    copy_file_mode(&p, &stage_root.join(dst), 0o755)?;
                    break;
                }
            }
        }
    }

    stage_busybox_and_firmware(out_dir)?;
    fetch_usb_wifi_firmware(&out_dir.join("usb-wifi-fw"))?;

    fs::create_dir_all(stage_root.join("etc")).map_err(|e| format!("mkdir etc: {e}"))?;
    fs::write(
        stage_root.join("etc/greenlight-sysroot-profile"),
        "suite=bookworm\narch=armhf\n",
    )
    .map_err(|e| format!("write sysroot profile: {e}"))?;

    let arm_tools = out_dir.join("arm-tools");
    fs::create_dir_all(&arm_tools).map_err(|e| format!("mkdir arm-tools: {e}"))?;
    let final_rootfs = arm_tools.join("rootfs");
    let _ = fs::remove_dir_all(&final_rootfs);
    run_status(
        Command::new("mv").arg(stage_root).arg(&final_rootfs),
        "move stage-root to /out/arm-tools/rootfs",
    )?;
    chown_from_env(&[
        &out_dir.join("arm-tools"),
        &out_dir.join("initramfs.cpio.gz"),
        &out_dir.join("wl128x-fw5"),
        &out_dir.join("cmu-bins"),
        &out_dir.join("sdma-imx6q.bin"),
        &out_dir.join("regulatory.db"),
        &out_dir.join("regulatory.db.p7s"),
        &out_dir.join("usb-wifi-fw"),
    ]);
    Ok(())
}

fn assemble_deterministic_ca_bundle(rootfs: &Path) -> Result<usize, String> {
    let moz_dir = rootfs.join("usr/share/ca-certificates/mozilla");
    if !moz_dir.is_dir() {
        return Err(format!("missing mozilla CA dir: {}", moz_dir.display()));
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&moz_dir)
        .map_err(|e| format!("read_dir {}: {e}", moz_dir.display()))?
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("crt"))
        .collect();
    entries.sort();

    let mut parts = Vec::new();
    for p in entries {
        let meta = fs::symlink_metadata(&p).map_err(|e| format!("stat {}: {e}", p.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
        let norm = raw.replace("\r\n", "\n");
        let trimmed = norm.trim();
        if !trimmed.contains("-----BEGIN CERTIFICATE-----")
            || !trimmed.contains("-----END CERTIFICATE-----")
        {
            return Err(format!("malformed PEM cert in {}", p.display()));
        }
        parts.push(trimmed.to_string());
    }
    if parts.len() < 50 {
        return Err(format!(
            "expected >= 50 Mozilla root CAs, got {}",
            parts.len()
        ));
    }
    let out_dir = rootfs.join("etc/ssl/certs");
    fs::create_dir_all(&out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
    let out_path = out_dir.join("ca-certificates.crt");
    let _ = fs::remove_file(&out_path);
    fs::write(&out_path, format!("{}\n", parts.join("\n")))
        .map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(parts.len())
}

pub fn verify_busybox_initramfs(initramfs_gz: &Path) -> Result<Vec<u8>, String> {
    let raw =
        fs::read(initramfs_gz).map_err(|e| format!("read {}: {e}", initramfs_gz.display()))?;
    let mut dec = GzDecoder::new(raw.as_slice());
    let mut cpio = Vec::new();
    dec.read_to_end(&mut cpio)
        .map_err(|e| format!("gunzip {}: {e}", initramfs_gz.display()))?;
    let entries = parse_all_newc_entries(&cpio)
        .map_err(|e| format!("parse {}: {e}", initramfs_gz.display()))?;
    let bb = entries
        .into_iter()
        .find(|e| {
            let n = e.name.trim_start_matches("./").trim_start_matches('/');
            n == "bin/busybox" && (e.mode & 0o170_000) == 0o100_000
        })
        .ok_or_else(|| "initramfs.cpio.gz missing regular bin/busybox entry".to_string())?
        .data;
    verify_busybox_elf_and_applets(&bb, REQUIRED_BUSYBOX_APPLETS)?;
    Ok(bb)
}

fn verify_sysroot_outputs(
    out_canon: &Path,
    blobs_dir: Option<&Path>,
) -> Result<(usize, usize), String> {
    let rootfs = out_canon.join("arm-tools/rootfs");
    let ca_count = assemble_deterministic_ca_bundle(&rootfs)?;
    let sr_sha = sha256_file(&out_canon.join("wl128x-fw5/wl128x-fw-5-sr.bin"))?;
    if sr_sha != WL128X_SR_FW_SHA256 {
        return Err(format!(
            "wl128x-fw-5-sr.bin SHA-256 mismatch: expected {WL128X_SR_FW_SHA256}, got {sr_sha}"
        ));
    }
    let nvs_path = out_canon.join("cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin");
    verify_wl128x_nvs_24ghz_only(&nvs_path)?;
    verify_busybox_initramfs(&out_canon.join("initramfs.cpio.gz"))?;

    let rootfs_canon =
        fs::canonicalize(&rootfs).map_err(|e| format!("canonicalize rootfs: {e}"))?;
    let req_bins = [
        "usr/bin/amixer",
        "usr/bin/aplay",
        "usr/bin/media-ctl",
        "usr/bin/v4l2-ctl",
        "usr/bin/dbus-daemon",
        "usr/bin/iw",
        "usr/sbin/hostapd",
        "usr/sbin/wpa_supplicant",
        "usr/sbin/xtables-legacy-multi",
        "usr/libexec/bluetooth/bluetoothd",
    ];
    let mut resolved_bins = Vec::new();
    for rel in req_bins {
        let p = resolve_jailed_file(&rootfs_canon, Path::new(rel))
            .ok_or_else(|| format!("required Bookworm armhf binary missing: {rel}"))?;
        resolved_bins.push(p);
    }
    for xt in [
        "libxt_standard.so",
        "libxt_conntrack.so",
        "libxt_state.so",
        "libxt_udp.so",
        "libxt_tcp.so",
    ] {
        let ok = resolve_jailed_file(
            &rootfs_canon,
            &Path::new("usr/lib/arm-linux-gnueabihf/xtables").join(xt),
        )
        .or_else(|| {
            resolve_jailed_file(
                &rootfs_canon,
                &Path::new("lib/arm-linux-gnueabihf/xtables").join(xt),
            )
        });
        if ok.is_none() {
            return Err(format!("required xtables plugin missing: {xt}"));
        }
    }
    let lib_dirs = vec![
        rootfs_canon.join("lib/arm-linux-gnueabihf"),
        rootfs_canon.join("usr/lib/arm-linux-gnueabihf"),
    ];
    let elf_count =
        verify_elf_dt_needed_closure(&rootfs_canon, &lib_dirs, &resolved_bins, &BTreeSet::new())?;

    if let Some(bdir) = blobs_dir {
        let bt = bdir.join("TI128x_INIT.bts");
        if bt.is_file() {
            copy_file_mode(
                &bt,
                &out_canon.join("cmu-bins/lib/firmware/TI128x_INIT.bts"),
                0o644,
            )?;
        }
        let nvs = bdir.join("wl128x-nvs.bin");
        if nvs.is_file() {
            stage_wl128x_nvs_24ghz_only(&nvs, &nvs_path)?;
            verify_wl128x_nvs_24ghz_only(&nvs_path)?;
        }
    }
    Ok((ca_count, elf_count))
}

pub fn run(repo: &Path, args: &BuildSysrootArgs) -> Result<(), String> {
    if args.in_container {
        let out_dir = args.out.clone().unwrap_or_else(|| PathBuf::from("/out"));
        return build_sysroot_inner(&out_dir);
    }

    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("work/sysroot"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", true)?;
    let (uid, gid) = host_uid_gid();
    let xtask_bin = ensure_container_xtask(repo, args.rust_image.as_deref(), false)?;
    let image = ensure_kernel_builder_image(repo, args.image.as_deref())?;

    run_status(
        Command::new("docker")
            .args(["run", "--rm"])
            .args(["-v", &format!("{}:/out", out_canon.display())])
            .args([
                "-v",
                &format!("{}:/usr/local/bin/xtask:ro", xtask_bin.display()),
            ])
            .args(["-e", &format!("HOST_UID={uid}")])
            .args(["-e", &format!("HOST_GID={gid}")])
            .arg(&image)
            .args([
                "/usr/local/bin/xtask",
                "build-sysroot",
                "--in-container",
                "--out",
                "/out",
            ]),
        "build-sysroot docker",
    )?;

    let (ca_count, elf_count) = verify_sysroot_outputs(&out_canon, args.blobs_dir.as_deref())?;

    println!(
        "SYSROOT_BUILD_OK: {} ({ca_count} Mozilla CAs, {elf_count} armhf ELFs DT_NEEDED PASS, wl128x-fw-5-sr SHA-256 PASS)",
        out_canon.display()
    );
    Ok(())
}
