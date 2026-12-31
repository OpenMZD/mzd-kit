// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-sysroot`: Debian 12 Bookworm `armhf` sysroot, BusyBox base initramfs,
//! deterministic Mozilla CA bundle, and pinned public runtime firmware builder.

use crate::bsp::{
    ensure_safe_out_dir, host_uid_gid, resolve_jailed_file, run_status, sha256_file,
    verify_elf_dt_needed_closure,
};
use clap::Args;
use flate2::read::GzDecoder;
use mzd_check::check_static_arm32_elf_bytes;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const WL128X_MR_FW_SHA256: &str =
    "13de44b53a9b1e74e789f48835c11a820780c5e2f5df869689288c0eb8beebe9";

#[derive(Args)]
pub struct BuildSysrootArgs {
    /// Destination sysroot directory (default: work/sysroot)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Debian Bookworm Docker image
    #[arg(long, default_value = "mzd-kernel-builder:release")]
    pub image: String,
    /// Optional proprietary blobs directory (TI128x_INIT.bts + optional 1113B wl128x-nvs.bin)
    #[arg(long)]
    pub blobs_dir: Option<PathBuf>,
}

const SYSROOT_CONTAINER_SH: &str = r#"
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0

if [ -f /etc/apt/sources.list.d/debian.sources ]; then
  sed -i 's/^Components: main$/Components: main non-free-firmware non-free/' /etc/apt/sources.list.d/debian.sources
elif [ -f /etc/apt/sources.list ]; then
  sed -i 's/ main$/ main non-free-firmware non-free/' /etc/apt/sources.list
fi
dpkg --add-architecture armhf
apt-get update -qq
apt-get install -y -qq --no-install-recommends cpio gzip >/dev/null

SEEDS=(
  libc6:armhf libstdc++6:armhf libgcc-s1:armhf libdrm2:armhf libexpat1:armhf zlib1g:armhf
  bluez:armhf dbus-daemon:armhf dbus-system-bus-common dbus-session-bus-common
  hostapd:armhf wpasupplicant:armhf iw:armhf iptables:armhf ca-certificates
  libcrypt1:armhf alsa-utils:armhf libasound2-data v4l-utils:armhf
)

declare -A SEEN=()
QUEUE=("${SEEDS[@]}")
RESOLVED=()
is_seed() {
  local s
  for s in "${SEEDS[@]}"; do [ "$s" = "$1" ] && return 0; done
  return 1
}
skip_base() {
  case "$1" in
    debconf|debconf-*|dpkg|dpkg-*|perl|perl-*|init-system-helpers|init-system-helpers-*|\
    sysvinit|sysvinit-*|systemd|systemd-*|udev|udev-*|kmod|kmod-*|adduser|adduser-*|\
    passwd|passwd-*|base-passwd|media-types|openssl|openssl-*|sensible-utils|whiptail|\
    dialog|lsof|procps|psmisc|netbase|lsb-base) return 0 ;;
    *) return 1 ;;
  esac
}
while [ "${#QUEUE[@]}" -gt 0 ]; do
  pkg="${QUEUE[0]}"
  QUEUE=("${QUEUE[@]:1}")
  [ -n "${SEEN[$pkg]+x}" ] && continue
  SEEN["$pkg"]=1
  base="${pkg%%:*}"
  if skip_base "$base" && ! is_seed "$pkg"; then continue; fi
  cand="$(apt-cache policy "$pkg" 2>/dev/null | awk '/Candidate:/ {print $2; exit}')"
  if [ -z "$cand" ] || [ "$cand" = "(none)" ]; then
    if [[ "$pkg" == *:armhf ]]; then
      cand2="$(apt-cache policy "$base" 2>/dev/null | awk '/Candidate:/ {print $2; exit}')"
      [ -n "$cand2" ] && [ "$cand2" != "(none)" ] && pkg="$base" || continue
    else
      continue
    fi
  fi
  RESOLVED+=("$pkg")
  while IFS= read -r dep; do
    [ -n "$dep" ] || continue
    [[ "$dep" == *:* ]] || dep="${dep}:armhf"
    [ -z "${SEEN[$dep]+x}" ] && QUEUE+=("$dep")
  done < <(apt-cache depends --no-recommends --no-suggests --no-conflicts --no-breaks --no-replaces --no-enhances "$pkg" 2>/dev/null \
    | awk '/^[[:space:]]*(Pre)?Depends:/ { d=$2; gsub(/[<>]/, "", d); print d }')
done

mkdir -p /tmp/debs /tmp/stage-root
cd /tmp/debs
printf '%s\n' "${RESOLVED[@]}" | LC_ALL=C sort -u | xargs -r apt-get download -qq >/dev/null
for deb in *.deb; do dpkg-deb -x "$deb" /tmp/stage-root; done

if [ -d /tmp/stage-root/usr/lib/arm-linux-gnueabihf ] && [ ! -e /tmp/stage-root/lib/arm-linux-gnueabihf ]; then
  mkdir -p /tmp/stage-root/lib
  ln -s ../usr/lib/arm-linux-gnueabihf /tmp/stage-root/lib/arm-linux-gnueabihf
fi
for pair in "usr/bin/iw:sbin/iw:usr/sbin/iw:bin/iw" "usr/sbin/wpa_supplicant:sbin/wpa_supplicant" "usr/sbin/xtables-legacy-multi:sbin/xtables-legacy-multi"; do
  IFS=':' read -r dst c1 c2 c3 <<< "$pair"
  if [ ! -e "/tmp/stage-root/$dst" ]; then
    for cand in "$c1" "${c2:-}" "${c3:-}"; do
      if [ -n "$cand" ] && [ -f "/tmp/stage-root/$cand" ]; then
        mkdir -p "$(dirname "/tmp/stage-root/$dst")"
        cp -f "/tmp/stage-root/$cand" "/tmp/stage-root/$dst"
        chmod 755 "/tmp/stage-root/$dst"
        break
      fi
    done
  fi
done

mkdir -p /tmp/bb-debs /tmp/bb-extract /tmp/bb-stage/bin
cd /tmp/bb-debs
apt-get download -qq busybox-static:armhf >/dev/null
for deb in *.deb; do dpkg-deb -x "$deb" /tmp/bb-extract; done
BB_BIN=""
for cand in /tmp/bb-extract/bin/busybox /tmp/bb-extract/usr/bin/busybox; do
  if [ -f "$cand" ] && [ ! -L "$cand" ]; then BB_BIN="$cand"; break; fi
done
[ -n "$BB_BIN" ] || { echo "FAIL: busybox missing from busybox-static:armhf" >&2; exit 1; }
cp -f "$BB_BIN" /tmp/bb-stage/bin/busybox
chmod 755 /tmp/bb-stage/bin/busybox
(cd /tmp/bb-stage && LC_ALL=C find . -print0 | LC_ALL=C sort -z | cpio --null --reproducible -R 0:0 -o -H newc 2>/dev/null | gzip -n -9 -c > /out/initramfs.cpio.gz)

mkdir -p /tmp/fw-debs /tmp/fw-extract /out/wl128x-fw5 /out/cmu-bins/lib/firmware/ti-connectivity
cd /tmp/fw-debs
apt-get download -qq firmware-ti-connectivity firmware-misc-nonfree wireless-regdb >/dev/null
for deb in *.deb; do dpkg-deb -x "$deb" /tmp/fw-extract; done
cp -f /tmp/fw-extract/lib/firmware/ti-connectivity/wl128x-fw-5-mr.bin /out/wl128x-fw5/wl128x-fw-5-mr.bin
for nvs in wl1271-nvs.bin wl128x-nvs.bin; do
  cp --remove-destination -L "/tmp/fw-extract/lib/firmware/ti-connectivity/$nvs" "/out/cmu-bins/lib/firmware/ti-connectivity/$nvs"
done
cp -f /tmp/fw-extract/lib/firmware/imx/sdma/sdma-imx6q.bin /out/sdma-imx6q.bin
if [ -f /tmp/fw-extract/lib/firmware/regulatory.db-upstream ]; then
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db-upstream /out/regulatory.db
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db.p7s-upstream /out/regulatory.db.p7s
else
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db /out/regulatory.db
  cp -f /tmp/fw-extract/lib/firmware/regulatory.db.p7s /out/regulatory.db.p7s
fi

mkdir -p /tmp/stage-root/etc
printf 'suite=bookworm\narch=armhf\n' > /tmp/stage-root/etc/greenlight-sysroot-profile
mkdir -p /out/arm-tools
rm -rf /out/arm-tools/rootfs.tmp /out/arm-tools/rootfs
mv /tmp/stage-root /out/arm-tools/rootfs
chown -R "${HOST_UID}:${HOST_GID}" /out/arm-tools /out/initramfs.cpio.gz /out/wl128x-fw5 /out/cmu-bins /out/sdma-imx6q.bin /out/regulatory.db /out/regulatory.db.p7s
"#;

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

fn verify_busybox_initramfs(initramfs_gz: &Path) -> Result<(), String> {
    let raw =
        fs::read(initramfs_gz).map_err(|e| format!("read {}: {e}", initramfs_gz.display()))?;
    let mut dec = GzDecoder::new(raw.as_slice());
    let mut cpio = Vec::new();
    dec.read_to_end(&mut cpio)
        .map_err(|e| format!("gunzip {}: {e}", initramfs_gz.display()))?;
    // Locate BusyBox ELF payload inside uncompressed CPIO newc
    let elf_off = cpio
        .windows(4)
        .position(|w| w == b"\x7fELF")
        .ok_or_else(|| "initramfs.cpio.gz missing BusyBox ELF".to_string())?;
    let bb = &cpio[elf_off..];
    if bb.len() < 100 * 1024 {
        return Err(format!("BusyBox ELF too small ({} B)", bb.len()));
    }
    let rep = check_static_arm32_elf_bytes(bb, false, None);
    if !rep.is_ok() {
        return Err(format!(
            "BusyBox static ARM32 check failed: {:?}",
            rep.violations
        ));
    }
    for app in [
        b"\x00ash\x00".as_slice(),
        b"\x00switch_root\x00",
        b"\x00sha256sum\x00",
    ] {
        if !bb.windows(app.len()).any(|w| w == app) {
            return Err(format!(
                "BusyBox missing required applet {:?}",
                String::from_utf8_lossy(app)
            ));
        }
    }
    Ok(())
}

pub fn run(repo: &Path, args: &BuildSysrootArgs) -> Result<(), String> {
    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("work/sysroot"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", true)?;
    let (uid, gid) = host_uid_gid();

    run_status(
        Command::new("docker")
            .args(["run", "--rm", "-v"])
            .arg(format!("{}:/out", out_canon.display()))
            .args(["-e", &format!("HOST_UID={uid}")])
            .args(["-e", &format!("HOST_GID={gid}")])
            .arg(&args.image)
            .args(["bash", "-c", SYSROOT_CONTAINER_SH]),
        "build-sysroot docker",
    )?;

    let rootfs = out_canon.join("arm-tools/rootfs");
    let ca_count = assemble_deterministic_ca_bundle(&rootfs)?;
    let mr_sha = sha256_file(&out_canon.join("wl128x-fw5/wl128x-fw-5-mr.bin"))?;
    if mr_sha != WL128X_MR_FW_SHA256 {
        return Err(format!(
            "wl128x-fw-5-mr.bin SHA-256 mismatch: expected {WL128X_MR_FW_SHA256}, got {mr_sha}"
        ));
    }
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
        })
        .is_some();
        if !ok {
            return Err(format!("required xtables plugin missing: {xt}"));
        }
    }
    let lib_dirs = vec![
        rootfs_canon.join("usr/lib/arm-linux-gnueabihf"),
        rootfs_canon.join("lib/arm-linux-gnueabihf"),
    ];
    let count =
        verify_elf_dt_needed_closure(&rootfs_canon, &lib_dirs, &resolved_bins, &BTreeSet::new())?;

    if let Some(ref blobs) = args.blobs_dir {
        let nvs = blobs.join("wl128x-nvs.bin");
        if fs::symlink_metadata(&nvs).is_ok() {
            let data = fs::read(&nvs).map_err(|e| format!("read {}: {e}", nvs.display()))?;
            if data.len() != 1113 {
                return Err(format!(
                    "expected 1113-byte WL128x NVS at {}",
                    nvs.display()
                ));
            }
            fs::write(
                out_canon.join("cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin"),
                data,
            )
            .map_err(|e| format!("stage nvs: {e}"))?;
        }
        let bts = blobs.join("TI128x_INIT.bts");
        if bts.is_file() {
            fs::copy(
                &bts,
                out_canon.join("cmu-bins/lib/firmware/TI128x_INIT.bts"),
            )
            .map_err(|e| format!("stage TI128x_INIT.bts: {e}"))?;
        }
    }

    println!(
        "BOOKWORM_SYSROOT_READY: {} (ca_certs={ca_count}, elf_closure={count})",
        out_canon.display()
    );
    Ok(())
}
