// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-base`: reproducible Linux 7.3.7 + Bookworm RAM initramfs + Two-Stage
//! `mzd-kit-base-<ver>.tar.zst` builder (100% pure Rust, zero embedded host shell scripts).

use crate::bsp::armhf::{self, ArmhfModeFlags, BuildArmhfArgs};
use crate::bsp::base_verify::{
    populate_and_verify_initramfs_elfs, verify_compiled_dtb_and_pack_zimage,
};
use crate::bsp::cpio_pack::write_reproducible_newc_cpio;
use crate::bsp::sysroot::{verify_busybox_initramfs, WL128X_MR_FW_SHA256, WL128X_NVS_BYTES};
use crate::bsp::{
    chown_from_env, copy_file_mode, ensure_container_xtask, ensure_safe_out_dir, host_uid_gid,
    nproc_str, resolve_jailed_file, run_status, sha256_file, symlink_force,
};
use clap::Args;
use mzd_check::check_static_arm32_elf_file;
use mzd_pack::archive::{compress_gzip_deterministic, compress_zstd_wlog21};
use mzd_pack::{
    pack_base_bundle, pack_slot_initramfs, pack_stage2_overlay, BaseBundleOptions,
    SlotInitramfsOptions,
};
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use walkdir::WalkDir;

#[derive(Args)]
pub struct BaseProfileFlags {
    /// Enable canonical Two-Stage fastboot-emmc-boot1 profile (external Zstd initramfs + LZ4 zImage)
    #[arg(long)]
    pub fastboot_emmc_boot1: bool,
    /// Dry-run ONLY: allow omitting proprietary VPU/BT firmware blobs
    #[arg(long)]
    pub allow_no_proprietary_firmware: bool,
    /// Pass --offline to ARMv7 Cargo daemon build
    #[arg(long)]
    pub offline: bool,
    /// Execute directly inside the Linux kernel-builder container
    #[arg(long)]
    pub in_container: bool,
}

#[derive(Args)]
pub struct BuildBaseArgs {
    /// Kit semver string (e.g. 0.4.9) for manifest.json and base bundle prefix
    #[arg(long, default_value = "0.4.9")]
    pub kit_version: String,
    /// Output artifact tag (default: hw11)
    #[arg(long, default_value = "hw11")]
    pub image_tag: String,
    /// Output directory for built zImage, DTB, initramfs, kexec .ko, and daemons
    #[arg(long)]
    pub out_dir: Option<PathBuf>,
    /// Bookworm armhf sysroot directory
    #[arg(long)]
    pub sysroot_dir: Option<PathBuf>,
    /// Lean Mesa etnaviv overlay directory
    #[arg(long)]
    pub etnaviv_dir: Option<PathBuf>,
    /// Slim radio/dbus/OpenSSH overlay directory
    #[arg(long)]
    pub slim_radio_dir: Option<PathBuf>,
    /// Optional proprietary blobs directory (vpu_fw_imx6q_311.bin + TI128x_INIT.bts)
    #[arg(long)]
    pub blobs_dir: Option<PathBuf>,
    /// Optional Stage 1 mzd-stage1.bin (pairs with Two-Stage stage2-overlay + slot-initramfs)
    #[arg(long)]
    pub stage1_bin: Option<PathBuf>,
    /// Optional output path for reproducible mzd-kit-base-<ver>.tar.{zst,gz,}
    #[arg(long)]
    pub emit_base_tarball: Option<PathBuf>,
    /// Docker volume or host path holding extracted Linux 7.3.7 tree at `<vol>/linux`
    #[arg(long)]
    pub kernel_vol: Option<String>,
    /// ARMv7 Rust cross-builder Docker image
    #[arg(long)]
    pub rust_image: Option<String>,
    /// ARMv7 Linux kernel builder Docker image
    #[arg(long)]
    pub kernel_image: Option<String>,
    #[command(flatten)]
    pub flags: BaseProfileFlags,
}

/// Target runtime BusyBox `udhcpc` hook script staged inside the CMU initramfs.
const UDHCPC_DEFAULT_SCRIPT: &str = "\
#!/bin/sh
set -u
[ -n \"${1:-}\" ] && [ -n \"${interface:-}\" ] || exit 0
case \"$interface\" in *[!A-Za-z0-9_.-]*) exit 1 ;; esac
rc_path=\"${MZD_UDHCPC_RESOLV_CONF:-/run/mzd-init/resolv.conf}\"
rc_dir=\"$(dirname \"$rc_path\")\"
clear_rc() { [ -e \"$rc_path\" ] && [ ! -L \"$rc_path\" ] && rm -f \"$rc_path\" 2>/dev/null || true; }
case \"$1\" in
  deconfig)
    i=0; while [ \"$i\" -lt 8 ] && ip -4 route del default dev \"$interface\" 2>/dev/null; do i=$((i + 1)); done
    ip -4 addr flush dev \"$interface\" 2>/dev/null || true
    ip link set dev \"$interface\" up 2>/dev/null || true
    clear_rc
    ;;
  bound|renew)
    [ -n \"${ip:-}\" ] || exit 1
    case \"$ip\" in *[!0-9.]*) exit 1 ;; esac
    ip -4 addr flush dev \"$interface\" 2>/dev/null || true
    cidr=\"${mask:-}\"; case \"$cidr\" in *[!0-9]*) cidr=\"\" ;; esac
    bcast=\"${broadcast:-}\"; case \"$bcast\" in *[!0-9.]*) bcast=\"\" ;; esac
    if [ -n \"$cidr\" ]; then
      if [ -n \"$bcast\" ]; then ip -4 addr add \"${ip}/${cidr}\" broadcast \"$bcast\" dev \"$interface\"
      else ip -4 addr add \"${ip}/${cidr}\" dev \"$interface\"; fi
    elif [ -n \"${subnet:-}\" ]; then
      case \"$subnet\" in *[!0-9.]*) exit 1 ;; esac
      if [ -n \"$bcast\" ]; then ifconfig \"$interface\" \"$ip\" netmask \"$subnet\" broadcast \"$bcast\" up
      else ifconfig \"$interface\" \"$ip\" netmask \"$subnet\" up; fi
    else
      ip -4 addr add \"${ip}/24\" dev \"$interface\"
    fi
    if [ -n \"${router:-}\" ]; then
      i=0; while [ \"$i\" -lt 8 ] && ip -4 route del default dev \"$interface\" 2>/dev/null; do i=$((i + 1)); done
      for r in $router; do
        case \"$r\" in *[!0-9.]*) continue ;; esac
        ip -4 route add default via \"$r\" dev \"$interface\" 2>/dev/null && break
      done
    fi
    if [ -n \"${dns:-}\" ]; then
      mkdir -p \"$rc_dir\" 2>/dev/null || true
      if [ -d \"$rc_dir\" ] && [ ! -L \"$rc_dir\" ] && [ ! -L \"$rc_path\" ]; then
        tmp_rc=\"${rc_path}.udhcpc.$$\"; : > \"$tmp_rc\"; cnt=0
        for ns in $dns; do
          case \"$ns\" in *[!0-9.]*) continue ;; esac
          printf 'nameserver %s\\n' \"$ns\" >> \"$tmp_rc\"; cnt=$((cnt + 1)); [ \"$cnt\" -ge 3 ] && break
        done
        if [ \"$cnt\" -gt 0 ]; then chmod 644 \"$tmp_rc\" 2>/dev/null || true; mv -f \"$tmp_rc\" \"$rc_path\"
        else rm -f \"$tmp_rc\"; clear_rc; fi
      fi
    else clear_rc; fi
    ;;
esac
exit 0
";

const BUSYBOX_LINK_APPLETS: &[&str] = &[
    "[",
    "sh",
    "ash",
    "ls",
    "cat",
    "echo",
    "printf",
    "date",
    "mount",
    "umount",
    "mkdir",
    "rm",
    "cp",
    "mv",
    "chmod",
    "chown",
    "ln",
    "sleep",
    "usleep",
    "dmesg",
    "ps",
    "kill",
    "killall",
    "pidof",
    "grep",
    "head",
    "tail",
    "sed",
    "awk",
    "tr",
    "cut",
    "wc",
    "sort",
    "uniq",
    "sync",
    "dd",
    "hwclock",
    "timeout",
    "touch",
    "stat",
    "readlink",
    "basename",
    "dirname",
    "env",
    "mktemp",
    "test",
    "ip",
    "ifconfig",
    "route",
    "ping",
    "udhcpd",
    "udhcpc",
    "dumpleases",
    "telnetd",
    "wget",
    "gunzip",
    "gzip",
    "zcat",
    "cpio",
    "httpd",
    "uname",
    "devmem",
    "i2cdetect",
    "i2cget",
    "i2cset",
    "i2cdump",
    "poweroff",
    "reboot",
    "mknod",
    "df",
    "free",
    "top",
    "seq",
    "find",
    "strings",
    "xargs",
    "od",
    "renice",
    "switch_root",
    "sha256sum",
];

fn copy_tree_jailed(root_canon: &Path, rel_dir: &str, dst_dir: &Path) -> Result<(), String> {
    let src_dir = root_canon.join(rel_dir);
    if !src_dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst_dir).map_err(|e| format!("mkdir {}: {e}", dst_dir.display()))?;
    for ent in WalkDir::new(&src_dir).follow_links(false) {
        let ent = ent.map_err(|e| format!("walk {}: {e}", src_dir.display()))?;
        if ent.path() == src_dir {
            continue;
        }
        let sub = ent
            .path()
            .strip_prefix(&src_dir)
            .map_err(|e| format!("strip_prefix: {e}"))?;
        let dst = dst_dir.join(sub);
        if ent.file_type().is_dir() {
            fs::create_dir_all(&dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
        } else if ent.file_type().is_file() || ent.file_type().is_symlink() {
            let rel_from_root = ent
                .path()
                .strip_prefix(root_canon)
                .map_err(|e| format!("strip_prefix root: {e}"))?;
            if let Some(real) = resolve_jailed_file(root_canon, rel_from_root) {
                let perm = fs::metadata(&real)
                    .map(|m| m.permissions().mode() & 0o777)
                    .unwrap_or(0o644);
                copy_file_mode(&real, &dst, perm)?;
            }
        }
    }
    Ok(())
}

fn stage_ovl_userspace(root_canon: &Path, ovl: &Path) -> Result<(), String> {
    for sub in [
        "usr/bin",
        "usr/sbin",
        "usr/libexec/bluetooth",
        "usr/libexec/openssh",
        "usr/share/udhcpc",
        "lib/arm-linux-gnueabihf",
        "usr/lib/arm-linux-gnueabihf/xtables",
        "etc/dbus-1/system.d",
        "etc/ssl/certs",
    ] {
        fs::create_dir_all(ovl.join(sub)).map_err(|e| format!("mkdir {sub}: {e}"))?;
    }

    for rel in [
        "usr/bin/amixer",
        "usr/bin/aplay",
        "usr/bin/media-ctl",
        "usr/bin/v4l2-ctl",
        "usr/bin/dbus-daemon",
        "usr/bin/iw",
        "usr/sbin/hostapd",
        "usr/sbin/wpa_supplicant",
        "usr/libexec/bluetooth/bluetoothd",
    ] {
        let src = resolve_jailed_file(root_canon, Path::new(rel))
            .ok_or_else(|| format!("missing jailed Bookworm binary: {rel}"))?;
        copy_file_mode(&src, &ovl.join(rel), 0o755)?;
    }

    let xt_multi = resolve_jailed_file(root_canon, Path::new("usr/sbin/xtables-legacy-multi"))
        .or_else(|| resolve_jailed_file(root_canon, Path::new("sbin/xtables-legacy-multi")))
        .ok_or_else(|| "missing xtables-legacy-multi in Bookworm sysroot".to_string())?;
    copy_file_mode(&xt_multi, &ovl.join("usr/sbin/xtables-legacy-multi"), 0o755)?;

    for xt in [
        "libxt_standard.so",
        "libxt_conntrack.so",
        "libxt_state.so",
        "libxt_udp.so",
        "libxt_tcp.so",
    ] {
        let src = resolve_jailed_file(
            root_canon,
            &Path::new("usr/lib/arm-linux-gnueabihf/xtables").join(xt),
        )
        .or_else(|| {
            resolve_jailed_file(
                root_canon,
                &Path::new("lib/arm-linux-gnueabihf/xtables").join(xt),
            )
        })
        .ok_or_else(|| format!("missing xtables plugin {xt}"))?;
        copy_file_mode(
            &src,
            &ovl.join("usr/lib/arm-linux-gnueabihf/xtables").join(xt),
            0o755,
        )?;
    }

    let ca_src = resolve_jailed_file(root_canon, Path::new("etc/ssl/certs/ca-certificates.crt"))
        .ok_or_else(|| "missing ca-certificates.crt in sysroot".to_string())?;
    copy_file_mode(
        &ca_src,
        &ovl.join("etc/ssl/certs/ca-certificates.crt"),
        0o644,
    )?;

    for sb in [
        "usr/bin/dbus-daemon",
        "usr/libexec/bluetooth/bluetoothd",
        "usr/sbin/hostapd",
        "lib/arm-linux-gnueabihf/libdbus-1.so.3",
        "usr/sbin/wpa_supplicant",
        "usr/sbin/sshd",
        "usr/libexec/openssh/sshd-session",
        "usr/libexec/openssh/sshd-auth",
        "usr/libexec/openssh/sftp-server",
        "usr/bin/ssh-keygen",
        "usr/bin/scp",
    ] {
        let p = Path::new("/slim-radio").join(sb);
        let meta =
            fs::symlink_metadata(&p).map_err(|_| format!("missing required /slim-radio/{sb}"))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "/slim-radio/{sb} must be a regular non-symlink file"
            ));
        }
        copy_file_mode(&p, &ovl.join(sb), 0o755)?;
    }

    for d in ["etc/dbus-1", "usr/share/dbus-1", "usr/share/alsa"] {
        copy_tree_jailed(root_canon, d, &ovl.join(d))?;
    }
    for nss in ["libnss_files.so.2", "libnss_dns.so.2"] {
        if let Some(src) =
            resolve_jailed_file(root_canon, &Path::new("lib/arm-linux-gnueabihf").join(nss))
                .or_else(|| {
                    resolve_jailed_file(
                        root_canon,
                        &Path::new("usr/lib/arm-linux-gnueabihf").join(nss),
                    )
                })
        {
            copy_file_mode(&src, &ovl.join("lib/arm-linux-gnueabihf").join(nss), 0o755)?;
        }
    }
    for b in ["mzd-vpu", "mzd-cam", "mzd-persist", "mzdctl"] {
        copy_file_mode(
            &Path::new("/preview").join(b),
            &ovl.join("usr/bin").join(b),
            0o755,
        )?;
    }
    let udhcpc_dst = ovl.join("usr/share/udhcpc/default.script");
    fs::write(&udhcpc_dst, UDHCPC_DEFAULT_SCRIPT)
        .map_err(|e| format!("write udhcpc default.script: {e}"))?;
    fs::set_permissions(&udhcpc_dst, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod udhcpc default.script: {e}"))
}

fn stage_initramfs_skeleton_and_runtime(root_canon: &Path, stage: &Path) -> Result<(), String> {
    for d in [
        "bin",
        "sbin",
        "usr/bin",
        "usr/sbin",
        "usr/libexec/bluetooth",
        "usr/libexec/openssh",
        "etc/dbus-1",
        "etc/bluetooth",
        "etc/mzd/init",
        "etc/mzd/services.d",
        "etc/ssl/certs",
        "etc/udhcpc",
        "usr/share/udhcpc",
        "lib/arm-linux-gnueabihf",
        "usr/lib/arm-linux-gnueabihf/xtables",
        "usr/lib/arm-linux-gnueabihf/dri",
        "usr/share/mzd",
        "run/dbus",
        "run/mzd",
        "run/mzd-init",
        "run/sshd",
        "var/run/hostapd",
        "var/lib/bluetooth",
        "var/lib/mzd/guest",
        "var/lib/mzd/diag-queue",
        "var/lib/misc",
        "dev/shm",
        "proc",
        "sys/kernel/debug",
        "tmp",
        "mnt/cmuboot",
        "mnt/liveusb",
        "mnt/usb",
        "lib/firmware/ti-connectivity",
        "lib/firmware/vpu",
        "lib/firmware/imx/sdma",
    ] {
        fs::create_dir_all(stage.join(d)).map_err(|e| format!("mkdir stage/{d}: {e}"))?;
    }
    for (dir, mode) in [
        ("run/mzd", 0o750),
        ("run/sshd", 0o755),
        ("run/mzd-init", 0o700),
        ("var/lib/mzd", 0o700),
        ("var/lib/mzd/guest", 0o700),
        ("var/lib/mzd/diag-queue", 0o700),
    ] {
        fs::set_permissions(stage.join(dir), fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {dir}: {e}"))?;
    }
    symlink_force("../../run/dbus", &stage.join("var/run/dbus"))?;
    symlink_force("../run/mzd-init/timezone", &stage.join("etc/TZ"))?;
    symlink_force(
        "../run/mzd-init/resolv.conf",
        &stage.join("etc/resolv.conf"),
    )?;

    let bb_bytes = verify_busybox_initramfs(Path::new("/scratch/initramfs.cpio.gz"))?;
    let bb_dst = stage.join("bin/busybox");
    fs::write(&bb_dst, &bb_bytes).map_err(|e| format!("write stage/bin/busybox: {e}"))?;
    fs::set_permissions(&bb_dst, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod busybox: {e}"))?;
    for &app in BUSYBOX_LINK_APPLETS {
        symlink_force("busybox", &stage.join("bin").join(app))?;
    }

    let ld_src = resolve_jailed_file(
        root_canon,
        Path::new("lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"),
    )
    .or_else(|| {
        resolve_jailed_file(
            root_canon,
            Path::new("usr/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"),
        )
    })
    .ok_or_else(|| "missing ld-linux-armhf.so.3 in jailed Bookworm sysroot".to_string())?;
    copy_file_mode(
        &ld_src,
        &stage.join("lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"),
        0o755,
    )?;
    symlink_force(
        "arm-linux-gnueabihf/ld-linux-armhf.so.3",
        &stage.join("lib/ld-linux-armhf.so.3"),
    )?;
    for lib in [
        "libc.so.6",
        "libm.so.6",
        "libgcc_s.so.1",
        "libstdc++.so.6",
        "libdl.so.2",
        "libpthread.so.0",
        "librt.so.1",
    ] {
        let src = resolve_jailed_file(root_canon, &Path::new("lib/arm-linux-gnueabihf").join(lib))
            .or_else(|| {
                resolve_jailed_file(
                    root_canon,
                    &Path::new("usr/lib/arm-linux-gnueabihf").join(lib),
                )
            })
            .ok_or_else(|| format!("missing core runtime lib {lib} in jailed sysroot"))?;
        copy_file_mode(
            &src,
            &stage.join("lib/arm-linux-gnueabihf").join(lib),
            0o755,
        )?;
    }
    Ok(())
}

fn stage_initramfs_dirs_and_bins(
    root_canon: &Path,
    ovl: &Path,
    stage: &Path,
) -> Result<(), String> {
    stage_initramfs_skeleton_and_runtime(root_canon, stage)?;
    for b in ["mzdd", "mzd-carrier", "mzd-boot"] {
        copy_file_mode(
            &Path::new("/preview").join(b),
            &stage.join("bin").join(b),
            0o755,
        )?;
    }
    for rel in [
        "usr/sbin/hostapd",
        "usr/sbin/wpa_supplicant",
        "usr/sbin/sshd",
        "usr/sbin/xtables-legacy-multi",
        "usr/libexec/openssh/sshd-session",
        "usr/libexec/openssh/sshd-auth",
        "usr/libexec/openssh/sftp-server",
        "usr/bin/ssh-keygen",
        "usr/bin/scp",
        "usr/bin/dbus-daemon",
        "usr/libexec/bluetooth/bluetoothd",
        "usr/bin/amixer",
        "usr/bin/aplay",
        "usr/bin/iw",
        "usr/bin/media-ctl",
        "usr/bin/mzd-vpu",
        "usr/bin/mzd-cam",
        "usr/bin/mzd-persist",
        "usr/bin/mzdctl",
    ] {
        copy_file_mode(&ovl.join(rel), &stage.join(rel), 0o755)?;
    }
    symlink_force("aplay", &stage.join("usr/bin/arecord"))?;
    symlink_force(
        "../libexec/bluetooth/bluetoothd",
        &stage.join("usr/sbin/bluetoothd"),
    )?;
    symlink_force(
        "xtables-legacy-multi",
        &stage.join("usr/sbin/iptables-legacy"),
    )?;
    symlink_force("xtables-legacy-multi", &stage.join("usr/sbin/iptables"))?;

    let ovl_canon = fs::canonicalize(ovl).map_err(|e| format!("canon ovl: {e}"))?;
    copy_tree_jailed(
        &ovl_canon,
        "usr/lib/arm-linux-gnueabihf/xtables",
        &stage.join("usr/lib/arm-linux-gnueabihf/xtables"),
    )?;
    copy_file_mode(
        &ovl.join("etc/ssl/certs/ca-certificates.crt"),
        &stage.join("etc/ssl/certs/ca-certificates.crt"),
        0o644,
    )?;
    copy_file_mode(
        &ovl.join("usr/share/udhcpc/default.script"),
        &stage.join("usr/share/udhcpc/default.script"),
        0o755,
    )?;
    symlink_force(
        "../../usr/share/udhcpc/default.script",
        &stage.join("etc/udhcpc/default.script"),
    )?;
    copy_tree_jailed(&ovl_canon, "etc/dbus-1", &stage.join("etc/dbus-1"))?;
    copy_tree_jailed(
        &ovl_canon,
        "usr/share/dbus-1",
        &stage.join("usr/share/dbus-1"),
    )?;
    copy_file_mode(
        Path::new("/slim-radio/lib/arm-linux-gnueabihf/libdbus-1.so.3"),
        &stage.join("lib/arm-linux-gnueabihf/libdbus-1.so.3"),
        0o755,
    )?;
    for nss in ["libnss_files.so.2", "libnss_dns.so.2"] {
        let p = ovl.join("lib/arm-linux-gnueabihf").join(nss);
        if p.is_file() {
            copy_file_mode(&p, &stage.join("lib/arm-linux-gnueabihf").join(nss), 0o755)?;
        }
    }
    for alsa_rel in [
        "usr/share/alsa/alsa.conf",
        "usr/share/alsa/cards/aliases.conf",
        "usr/share/alsa/ctl/default.conf",
    ] {
        let p = ovl.join(alsa_rel);
        if p.is_file() {
            copy_file_mode(&p, &stage.join(alsa_rel), 0o644)?;
        }
    }
    copy_tree_jailed(
        &ovl_canon,
        "usr/share/alsa/pcm",
        &stage.join("usr/share/alsa/pcm"),
    )?;
    Ok(())
}

fn stage_runtime_firmware(stage: &Path, allow_no_fw: bool) -> Result<(), String> {
    let ti_fw = stage.join("lib/firmware/ti-connectivity");
    let mr_dst = ti_fw.join("wl128x-fw-5-mr.bin");
    copy_file_mode(
        Path::new("/scratch/wl128x-fw5/wl128x-fw-5-mr.bin"),
        &mr_dst,
        0o644,
    )?;
    let mr_sha = sha256_file(&mr_dst)?;
    if mr_sha != WL128X_MR_FW_SHA256 {
        return Err(format!(
            "wl128x-fw-5-mr.bin SHA-256 mismatch: got {mr_sha}, expected {WL128X_MR_FW_SHA256}"
        ));
    }
    copy_file_mode(
        Path::new("/scratch/cmu-bins/lib/firmware/ti-connectivity/wl1271-nvs.bin"),
        &ti_fw.join("wl1271-nvs.bin"),
        0o644,
    )?;
    let nvs_dst = ti_fw.join("wl128x-nvs.bin");
    copy_file_mode(
        Path::new("/scratch/cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin"),
        &nvs_dst,
        0o644,
    )?;
    let nvs_len = fs::metadata(&nvs_dst)
        .map_err(|e| format!("stat wl128x-nvs.bin: {e}"))?
        .len() as usize;
    if nvs_len != WL128X_NVS_BYTES {
        return Err(format!(
            "wl128x-nvs.bin is {nvs_len} bytes, expected {WL128X_NVS_BYTES}"
        ));
    }
    symlink_force("wl1271-nvs.bin", &ti_fw.join("wl127x-nvs.bin"))?;

    let bt_src = Path::new("/scratch/cmu-bins/lib/firmware/TI128x_INIT.bts");
    if bt_src.is_file() {
        copy_file_mode(bt_src, &ti_fw.join("TI128x_INIT.bts"), 0o644)?;
        for sym in [
            "TIInit_10.6.15.bts",
            "TIInit_7.6.15.bts",
            "TIInit_7.2.31.bts",
            "TIInit_6.0.15.bts",
            "TIInit_11.8.32.bts",
        ] {
            symlink_force("TI128x_INIT.bts", &ti_fw.join(sym))?;
        }
    } else if !allow_no_fw {
        return Err("missing required /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts".to_string());
    }

    let vpu_src = Path::new("/preview/vpu_fw_imx6q_311.bin");
    if vpu_src.is_file() {
        copy_file_mode(vpu_src, &stage.join("lib/firmware/vpu_fw_imx6q.bin"), 0o644)?;
        symlink_force(
            "../vpu_fw_imx6q.bin",
            &stage.join("lib/firmware/vpu/vpu_fw_imx6q.bin"),
        )?;
    } else if !allow_no_fw {
        return Err("missing required /preview/vpu_fw_imx6q_311.bin".to_string());
    }
    copy_file_mode(
        Path::new("/scratch/sdma-imx6q.bin"),
        &stage.join("lib/firmware/imx/sdma/sdma-imx6q.bin"),
        0o644,
    )?;
    copy_file_mode(
        Path::new("/scratch/regulatory.db"),
        &stage.join("lib/firmware/regulatory.db"),
        0o644,
    )?;
    copy_file_mode(
        Path::new("/scratch/regulatory.db.p7s"),
        &stage.join("lib/firmware/regulatory.db.p7s"),
        0o644,
    )
}

fn stage_mesa_config_firmware_and_init(stage: &Path, allow_no_fw: bool) -> Result<(), String> {
    let etna_canon = fs::canonicalize("/etnaviv").map_err(|e| format!("canon /etnaviv: {e}"))?;
    copy_tree_jailed(
        &etna_canon,
        "usr/lib/arm-linux-gnueabihf",
        &stage.join("usr/lib/arm-linux-gnueabihf"),
    )?;
    let etna_dri = stage.join("usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so");
    let imx_dri = stage.join("usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so");
    let _ = fs::remove_file(&imx_dri);
    fs::hard_link(&etna_dri, &imx_dri).map_err(|e| format!("hard_link imx-drm_dri.so: {e}"))?;

    let mesa_prof_src = Path::new("/etnaviv/usr/share/greenlight/mesa-profile.txt");
    let prof_meta = fs::symlink_metadata(mesa_prof_src).map_err(|_| {
        "missing required /etnaviv/usr/share/greenlight/mesa-profile.txt".to_string()
    })?;
    if prof_meta.file_type().is_symlink() || !prof_meta.is_file() {
        return Err("mesa-profile.txt must be a regular non-symlink file".to_string());
    }
    let prof_txt =
        fs::read_to_string(mesa_prof_src).map_err(|e| format!("read mesa-profile.txt: {e}"))?;
    if !prof_txt.lines().any(|l| l.trim() == "shader_cache=enabled") {
        return Err("etnaviv mesa-profile.txt missing shader_cache=enabled".to_string());
    }
    copy_file_mode(
        mesa_prof_src,
        &stage.join("usr/share/mzd/mesa-profile.txt"),
        0o644,
    )?;

    fs::write(
        stage.join("etc/bluetooth/main.conf"),
        "[General]\nName = Mazda Connect\nClass = 0x200408\nControllerMode = bredr\nDiscoverableTimeout = 120\nPairableTimeout = 0\nFastConnectable = true\nJustWorksRepairing = always\n\n[Policy]\nAutoEnable = true\n",
    )
    .map_err(|e| format!("write bluetooth main.conf: {e}"))?;
    fs::write(
        stage.join("etc/passwd"),
        "root:x:0:0:root:/root:/bin/sh\nmessagebus:x:101:101:D-Bus:/run/dbus:/bin/false\nbluetooth:x:102:102:Bluetooth:/var/lib/bluetooth:/bin/false\nsshd:x:103:103:OpenSSH:/run/sshd:/bin/false\n",
    )
    .map_err(|e| format!("write passwd: {e}"))?;
    fs::write(
        stage.join("etc/group"),
        "root:x:0:\nmessagebus:x:101:\nbluetooth:x:102:root\nsshd:x:103:\n",
    )
    .map_err(|e| format!("write group: {e}"))?;
    fs::write(
        stage.join("etc/nsswitch.conf"),
        "passwd: files\ngroup: files\nhosts: files dns\n",
    )
    .map_err(|e| format!("write nsswitch.conf: {e}"))?;
    fs::write(
        stage.join("etc/udhcpd.conf"),
        "interface wlan0\nstart 192.168.100.100\nend 192.168.100.200\nopt subnet 255.255.255.0\nopt lease 86400\nauto_time 15\npidfile /run/mzd-init/udhcpd.pid\nlease_file /var/lib/misc/udhcpd.leases\n",
    )
    .map_err(|e| format!("write udhcpd.conf: {e}"))?;
    fs::write(stage.join("var/lib/misc/udhcpd.leases"), b"")
        .map_err(|e| format!("touch udhcpd.leases: {e}"))?;

    stage_runtime_firmware(stage, allow_no_fw)?;

    // Stage /init + bsp/mazda-gen1/init/*.sh + calibration/allowlist JSONs
    copy_file_mode(
        Path::new("/gl/bsp/mazda-gen1/init/init"),
        &stage.join("init"),
        0o755,
    )?;
    let mut sh_files: Vec<PathBuf> = fs::read_dir("/gl/bsp/mazda-gen1/init")
        .map_err(|e| format!("read init dir: {e}"))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("sh"))
        .collect();
    sh_files.sort();
    for f in sh_files {
        let bn = f.file_name().unwrap();
        copy_file_mode(&f, &stage.join("etc/mzd/init").join(bn), 0o755)?;
    }
    symlink_force(
        "../../etc/mzd/init/mzd-wifi-ap.sh",
        &stage.join("usr/sbin/mzd-wifi-ap"),
    )?;
    copy_file_mode(
        Path::new("/gl/bsp/mazda-gen1/atod-calibration.json"),
        &stage.join("etc/mzd/atod-calibration.json"),
        0o644,
    )?;
    copy_file_mode(
        Path::new("/gl/bsp/mazda-gen1/mtd-allowlist.json"),
        &stage.join("etc/mzd/mtd-allowlist.json"),
        0o644,
    )?;
    Ok(())
}

fn apply_kernel_patches_and_build_slot_init(linux_dir: &Path) -> Result<(), String> {
    copy_file_mode(
        Path::new("/gl/bsp/mazda-gen1/imx6q-mazda-cmu.dts"),
        &linux_dir.join("arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu.dts"),
        0o644,
    )?;
    copy_file_mode(
        Path::new("/gl/bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts"),
        &linux_dir.join("arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu-fastboot.dts"),
        0o644,
    )?;

    let mut patches: Vec<PathBuf> = fs::read_dir("/gl/bsp/mazda-gen1/patches")
        .map_err(|e| format!("read kernel patches: {e}"))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("patch"))
        .collect();
    patches.sort();
    for p in patches {
        let already = File::open(&p)
            .ok()
            .and_then(|f| {
                Command::new("patch")
                    .current_dir(linux_dir)
                    .args(["-p1", "-R", "-f", "--fuzz=0", "--dry-run", "--silent"])
                    .stdin(Stdio::from(f))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .ok()
            })
            .is_some_and(|s| s.success());
        if !already {
            let f = File::open(&p).map_err(|e| format!("open {}: {e}", p.display()))?;
            run_status(
                Command::new("patch")
                    .current_dir(linux_dir)
                    .args(["-p1", "-f", "--fuzz=0"])
                    .stdin(Stdio::from(f)),
                &format!("apply kernel patch {}", p.display()),
            )?;
        }
    }

    let slot_c = Path::new("/gl/bsp/mazda-gen1/init/slot-init-c/slot-init.c");
    if !slot_c.is_file() {
        return Err(format!("missing mandatory {}", slot_c.display()));
    }
    let slot_elf = Path::new("/preview/slot-init.elf");
    run_status(
        Command::new("arm-linux-gnueabihf-gcc")
            .args([
                "-DMZD_SLOT_INIT_FREESTANDING",
                "-static",
                "-no-pie",
                "-nostdlib",
                "-ffreestanding",
                "-fno-builtin",
                "-Os",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fno-stack-protector",
                "-fno-asynchronous-unwind-tables",
                "-ffunction-sections",
                "-fdata-sections",
                "-Wl,--gc-sections,-z,noexecstack,-z,max-page-size=4096,--build-id=none",
                "-s",
                "-o",
            ])
            .arg(slot_elf)
            .arg(slot_c),
        "compile slot-init.elf",
    )?;
    let slot_rep = check_static_arm32_elf_file(slot_elf, true, Some(16_384))?;
    if !slot_rep.is_ok() {
        return Err(format!(
            "slot-init.elf check failed: {:?}",
            slot_rep.violations
        ));
    }
    Ok(())
}

fn build_kexec_jump_ko(image_tag: &str) -> Result<(), String> {
    run_status(
        Command::new("arm-linux-gnueabihf-gcc").args([
            "-O2",
            "-Wall",
            "-fno-PIC",
            "-fno-PIE",
            "-ffreestanding",
            "-nostdlib",
            "-march=armv7-a",
            "-marm",
            "-mfloat-abi=soft",
            "-ffile-prefix-map=/gl=/mzd-kit",
            "-c",
            "/gl/bsp/mazda-gen1/kexec/oc_kexec_jump.c",
            "-o",
            "/tmp/oc_kexec_jump.o",
        ]),
        "compile oc_kexec_jump.c",
    )?;
    run_status(
        Command::new("arm-linux-gnueabihf-gcc").args([
            "-march=armv7-a",
            "-marm",
            "-mfloat-abi=soft",
            "-ffile-prefix-map=/gl=/mzd-kit",
            "-c",
            "/gl/bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S",
            "-o",
            "/tmp/oc_kexec_jump_tramp.o",
        ]),
        "assemble oc_kexec_jump_tramp.S",
    )?;
    let ko_out = Path::new("/preview").join(format!("oc_kexec_jump-{image_tag}.ko"));
    run_status(
        Command::new("arm-linux-gnueabihf-ld")
            .args([
                "-r",
                "/tmp/oc_kexec_jump.o",
                "/tmp/oc_kexec_jump_tramp.o",
                "-o",
            ])
            .arg(&ko_out),
        "link oc_kexec_jump.ko",
    )?;
    let ko_sz = fs::metadata(&ko_out)
        .map_err(|e| format!("stat oc_kexec_jump.ko: {e}"))?
        .len();
    if ko_sz > 65_536 {
        let _ = fs::remove_file(&ko_out);
        return Err(format!(
            "JUMP_MODULE_SIZE_VIOLATION: {} is {ko_sz} B (> 64 KiB cap)",
            ko_out.display()
        ));
    }
    Ok(())
}

fn build_kernel_slot_init_and_kexec(
    image_tag: &str,
    fastboot: bool,
    initramfs_kernel_src: Option<&Path>,
) -> Result<(), String> {
    let linux_dir = Path::new("/build/linux");
    apply_kernel_patches_and_build_slot_init(linux_dir)?;

    let kbuild_make = |args: &[&str]| {
        let mut cmd = Command::new("make");
        cmd.current_dir(linux_dir)
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("SOURCE_DATE_EPOCH", "0")
            .env("KBUILD_BUILD_TIMESTAMP", "1970-01-01 00:00:00 UTC")
            .env("KBUILD_BUILD_USER", "mzd-kit")
            .env("KBUILD_BUILD_HOST", "mzd-kit")
            .env("KBUILD_BUILD_VERSION", "1")
            .args(["ARCH=arm", "CROSS_COMPILE=arm-linux-gnueabihf-"])
            .args(args);
        cmd
    };
    run_status(
        &mut kbuild_make(&["imx_v6_v7_defconfig"]),
        "kernel defconfig",
    )?;
    run_status(
        Command::new("scripts/kconfig/merge_config.sh")
            .current_dir(linux_dir)
            .args(["-m", ".config", "/gl/bsp/mazda-gen1/kernel.fragment"]),
        "merge kernel.fragment",
    )?;
    let (dtb_target, dtb_basename, zimg_prefix) = if fastboot {
        run_status(
            Command::new("scripts/kconfig/merge_config.sh")
                .current_dir(linux_dir)
                .args([
                    "-m",
                    ".config",
                    "/gl/bsp/mazda-gen1/kernel-fastboot.fragment",
                ]),
            "merge kernel-fastboot.fragment",
        )?;
        run_status(
            Command::new("scripts/config").current_dir(linux_dir).args([
                "--enable",
                "CONFIG_KERNEL_LZ4",
                "--disable",
                "CONFIG_KERNEL_GZIP",
                "--set-str",
                "CONFIG_INITRAMFS_SOURCE",
                "",
            ]),
            "configure fastboot lz4 kernel",
        )?;
        (
            "nxp/imx/imx6q-mazda-cmu-fastboot.dtb",
            "imx6q-mazda-cmu-fastboot.dtb",
            format!("zImage-7.3.7-greenlight-{image_tag}-fastboot-lz4"),
        )
    } else {
        let ir_src = initramfs_kernel_src
            .and_then(|p| p.to_str())
            .ok_or_else(|| "sd-only build missing initramfs cpio source path".to_string())?;
        run_status(
            Command::new("scripts/config").current_dir(linux_dir).args([
                "--set-str",
                "CONFIG_INITRAMFS_SOURCE",
                ir_src,
            ]),
            "configure embedded initramfs",
        )?;
        (
            "nxp/imx/imx6q-mazda-cmu.dtb",
            "imx6q-mazda-cmu.dtb",
            format!("zImage-7.3.7-greenlight-{image_tag}"),
        )
    };
    run_status(&mut kbuild_make(&["olddefconfig"]), "kernel olddefconfig")?;
    let jobs = format!("-j{}", nproc_str(None));
    run_status(
        &mut kbuild_make(&[&jobs, "zImage", dtb_target]),
        "build zImage + dtb",
    )?;

    let compiled_dtb = linux_dir.join("arch/arm/boot/dts").join(dtb_target);
    let zimage_src = linux_dir.join("arch/arm/boot/zImage");
    copy_file_mode(
        &zimage_src,
        &Path::new("/preview").join(&zimg_prefix),
        0o644,
    )?;
    verify_compiled_dtb_and_pack_zimage(
        &compiled_dtb,
        &zimage_src,
        &Path::new("/preview").join(dtb_basename),
        &Path::new("/preview").join(format!("{zimg_prefix}-dtb")),
        fastboot,
    )?;
    build_kexec_jump_ko(image_tag)
}

fn build_base_inner(image_tag: &str, fastboot: bool, allow_no_fw: bool) -> Result<(), String> {
    let root_canon = fs::canonicalize("/scratch/arm-tools/rootfs")
        .map_err(|e| format!("canonicalize /scratch/arm-tools/rootfs: {e}"))?;
    let ovl = Path::new("/tmp/ovl-stage");
    let stage = Path::new("/tmp/initramfs-stage");
    let _ = fs::remove_dir_all(ovl);
    let _ = fs::remove_dir_all(stage);
    fs::create_dir_all(ovl).map_err(|e| format!("mkdir ovl: {e}"))?;
    fs::create_dir_all(stage).map_err(|e| format!("mkdir stage: {e}"))?;

    stage_ovl_userspace(&root_canon, ovl)?;
    stage_initramfs_dirs_and_bins(&root_canon, ovl, stage)?;
    stage_mesa_config_firmware_and_init(stage, allow_no_fw)?;

    let bench_mode = std::env::var("GREENLIGHT_BENCH_MODE").ok().as_deref() == Some("1");
    populate_and_verify_initramfs_elfs(stage, ovl, &root_canon, true, bench_mode)?;

    let cpio_bytes = write_reproducible_newc_cpio(
        stage,
        &[
            ("dev/console", 0o020_600, 5, 1),
            ("dev/null", 0o020_666, 1, 3),
        ],
    )?;
    let ir_kernel_src = if fastboot {
        let zst = compress_zstd_wlog21(&cpio_bytes)
            .map_err(|e| format!("zstd compress initramfs: {e}"))?;
        fs::write(
            format!("/preview/initramfs-{image_tag}-fastboot.cpio.zst"),
            zst,
        )
        .map_err(|e| format!("write initramfs .cpio.zst: {e}"))?;
        None
    } else {
        let raw_cpio = PathBuf::from(format!("/tmp/initramfs-{image_tag}.cpio"));
        fs::write(&raw_cpio, &cpio_bytes).map_err(|e| format!("write raw cpio: {e}"))?;
        let gz = compress_gzip_deterministic(&cpio_bytes)
            .map_err(|e| format!("gzip compress initramfs: {e}"))?;
        fs::write(format!("/preview/initramfs-{image_tag}.cpio.gz"), gz)
            .map_err(|e| format!("write initramfs .cpio.gz: {e}"))?;
        Some(raw_cpio)
    };

    build_kernel_slot_init_and_kexec(image_tag, fastboot, ir_kernel_src.as_deref())?;
    chown_from_env(&[Path::new("/preview")]);
    Ok(())
}

fn env_or(opt: &Option<PathBuf>, key: &str, fallback: PathBuf) -> PathBuf {
    opt.clone()
        .or_else(|| {
            std::env::var(key)
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or(fallback)
}

fn finalize_base_artifacts(
    out_dir: &Path,
    args: &BuildBaseArgs,
    allow_no_fw: bool,
) -> Result<(), String> {
    let slot_elf = out_dir.join("slot-init.elf");
    if !slot_elf.is_file() {
        return Err(format!("missing required {}", slot_elf.display()));
    }
    let rep = check_static_arm32_elf_file(&slot_elf, true, Some(16_384))?;
    if !rep.is_ok() {
        return Err(format!("slot-init.elf check failed: {:?}", rep.violations));
    }

    let (zimage, dtb, initramfs, profile) = if args.flags.fastboot_emmc_boot1 {
        (
            out_dir.join(format!(
                "zImage-7.3.7-greenlight-{}-fastboot-lz4",
                args.image_tag
            )),
            out_dir.join("imx6q-mazda-cmu-fastboot.dtb"),
            out_dir.join(format!("initramfs-{}-fastboot.cpio.zst", args.image_tag)),
            "fastboot-emmc-boot1",
        )
    } else {
        (
            out_dir.join(format!("zImage-7.3.7-greenlight-{}", args.image_tag)),
            out_dir.join("imx6q-mazda-cmu.dtb"),
            out_dir.join(format!("initramfs-{}.cpio.gz", args.image_tag)),
            "sd-only",
        )
    };
    let kexec_ko = out_dir.join(format!("oc_kexec_jump-{}.ko", args.image_tag));

    let (stage1_opt, stage2_opt, slot_opt) = if let Some(ref s1) = args.stage1_bin {
        let s2_out = out_dir.join("stage2-overlay.cpio.gz");
        pack_stage2_overlay(
            &out_dir.join("option-a2-ffx00"),
            &out_dir.join("mzd-carrier"),
            &kexec_ko,
            &s2_out,
        )
        .map_err(|e| format!("pack_stage2_overlay: {e}"))?;
        let slot_out = out_dir.join("slot-initramfs.cpio.lz4");
        pack_slot_initramfs(&SlotInitramfsOptions {
            base_initramfs: Some(initramfs.clone()),
            busybox_bin: None,
            firmware_dir: None,
            slot_init: slot_elf,
            out_path: slot_out.clone(),
        })
        .map_err(|e| format!("pack_slot_initramfs: {e}"))?;
        (Some(s1.clone()), Some(s2_out), Some(slot_out))
    } else {
        (None, None, None)
    };

    if let Some(ref out_bundle) = args.emit_base_tarball {
        let rep = pack_base_bundle(&BaseBundleOptions {
            kit_version: args.kit_version.clone(),
            profile: profile.to_string(),
            zimage,
            dtb,
            initramfs,
            kexec_ko: Some(kexec_ko),
            stage1_bin: stage1_opt,
            stage2_overlay: stage2_opt,
            slot_initramfs: slot_opt,
            proprietary_firmware_included: !allow_no_fw,
            out_bundle: out_bundle.clone(),
        })
        .map_err(|e| format!("pack_base_bundle: {e}"))?;
        println!(
            "MZD_KIT_BASE_BUNDLE_OK: out={} bytes={} sha256={}",
            rep.out_path.display(),
            rep.bytes,
            rep.sha256
        );
    }
    Ok(())
}

struct DockerKernelInputs<'a> {
    repo: &'a Path,
    out_dir: &'a Path,
    sysroot_dir: &'a Path,
    etnaviv_dir: &'a Path,
    slim_radio_dir: &'a Path,
    xtask_bin: &'a Path,
    args: &'a BuildBaseArgs,
    allow_no_fw: bool,
}

fn launch_base_kernel_docker(inp: &DockerKernelInputs<'_>) -> Result<(), String> {
    let kernel_image = inp
        .args
        .kernel_image
        .clone()
        .or_else(|| {
            std::env::var("GREENLIGHT_KERNEL_IMAGE")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "mzd-kernel-builder:release".to_string());
    let kernel_vol = inp
        .args
        .kernel_vol
        .clone()
        .or_else(|| {
            std::env::var("GREENLIGHT_KERNEL_VOL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "linux7-build".to_string());
    let (uid, gid) = host_uid_gid();

    let mut inner: Vec<String> = vec![
        "/usr/local/bin/xtask".into(),
        "build-base".into(),
        "--in-container".into(),
        "--image-tag".into(),
        inp.args.image_tag.clone(),
    ];
    if inp.args.flags.fastboot_emmc_boot1 {
        inner.push("--fastboot-emmc-boot1".into());
    }
    if inp.allow_no_fw {
        inner.push("--allow-no-proprietary-firmware".into());
    }

    let mut cmd = Command::new("docker");
    cmd.args(["run", "--rm"])
        .args(["-v", &format!("{kernel_vol}:/build")])
        .args(["-v", &format!("{}:/gl:ro", inp.repo.display())])
        .args(["-v", &format!("{}:/scratch:ro", inp.sysroot_dir.display())])
        .args(["-v", &format!("{}:/etnaviv:ro", inp.etnaviv_dir.display())])
        .args([
            "-v",
            &format!("{}:/slim-radio:ro", inp.slim_radio_dir.display()),
        ])
        .args(["-v", &format!("{}:/preview", inp.out_dir.display())])
        .args([
            "-v",
            &format!("{}:/usr/local/bin/xtask:ro", inp.xtask_bin.display()),
        ])
        .args(["-e", &format!("HOST_UID={uid}")])
        .args(["-e", &format!("HOST_GID={gid}")]);
    for passthrough in [
        "GREENLIGHT_BENCH_MODE",
        "GREENLIGHT_BENCH_ETH0_IP",
        "GREENLIGHT_BENCH_ETH0_GW",
        "GREENLIGHT_CMDLINE_EXTRA",
    ] {
        if let Ok(v) = std::env::var(passthrough) {
            if !v.is_empty() {
                cmd.args(["-e", &format!("{passthrough}={v}")]);
            }
        }
    }
    cmd.arg(&kernel_image).args(&inner);
    run_status(&mut cmd, "build-base kernel+initramfs docker")
}

pub fn run(repo: &Path, args: &BuildBaseArgs) -> Result<(), String> {
    let allow_no_fw = args.flags.allow_no_proprietary_firmware
        || std::env::var("MZD_ALLOW_NO_PROPRIETARY_FIRMWARE")
            .ok()
            .as_deref()
            == Some("1");
    if args.flags.in_container {
        return build_base_inner(&args.image_tag, args.flags.fastboot_emmc_boot1, allow_no_fw);
    }

    let out_dir = ensure_safe_out_dir(
        &env_or(&args.out_dir, "GREENLIGHT_OUT_DIR", repo.join("build/out")),
        "--out-dir",
        true,
    )?;
    let sysroot_dir = fs::canonicalize(env_or(
        &args.sysroot_dir,
        "GREENLIGHT_SYSROOT_DIR",
        repo.join("work/sysroot"),
    ))
    .map_err(|e| format!("sysroot dir missing: {e}"))?;
    let etnaviv_dir = fs::canonicalize(env_or(
        &args.etnaviv_dir,
        "ETNAVIV_OVERLAY_DIR",
        repo.join("build/etnaviv-overlay-lean"),
    ))
    .map_err(|e| format!("etnaviv overlay dir missing: {e}"))?;
    let slim_radio_dir = fs::canonicalize(env_or(
        &args.slim_radio_dir,
        "SLIM_RADIO_OVERLAY_DIR",
        repo.join("build/slim-radio-overlay"),
    ))
    .map_err(|e| format!("slim-radio overlay dir missing: {e}"))?;

    let blobs_dir = args.blobs_dir.clone().or_else(|| {
        std::env::var("GREENLIGHT_BLOBS_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    });
    if let Some(ref bdir) = blobs_dir {
        let vpu = bdir.join("vpu_fw_imx6q_311.bin");
        if vpu.is_file() {
            fs::copy(&vpu, out_dir.join("vpu_fw_imx6q_311.bin"))
                .map_err(|e| format!("copy vpu firmware: {e}"))?;
        }
    }

    let rust_image = args.rust_image.clone().or_else(|| {
        std::env::var("GREENLIGHT_RUST_IMAGE")
            .ok()
            .filter(|s| !s.is_empty())
    });
    let offline =
        args.flags.offline || std::env::var("MZD_CARGO_OFFLINE").ok().as_deref() == Some("1");
    armhf::run(
        repo,
        &BuildArmhfArgs {
            targets: "mzdd,mzdctl,mzd-persist,mzd-boot,mzd-carrier,option-a2-ffx00,mzd-cam,mzd-vpu"
                .to_string(),
            out_dir: Some(out_dir.clone()),
            max_glibc: "2.34".to_string(),
            image: rust_image.clone(),
            offline,
            in_container: false,
            mode: ArmhfModeFlags {
                clean: false,
                repro: false,
                clippy: false,
            },
        },
    )?;

    let xtask_bin = ensure_container_xtask(repo, rust_image.as_deref(), offline)?;
    launch_base_kernel_docker(&DockerKernelInputs {
        repo,
        out_dir: &out_dir,
        sysroot_dir: &sysroot_dir,
        etnaviv_dir: &etnaviv_dir,
        slim_radio_dir: &slim_radio_dir,
        xtask_bin: &xtask_bin,
        args,
        allow_no_fw,
    })?;

    finalize_base_artifacts(&out_dir, args, allow_no_fw)
}
