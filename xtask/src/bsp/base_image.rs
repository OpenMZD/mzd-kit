// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-base`: reproducible Linux 7.3.7 + Bookworm RAM initramfs + Two-Stage
//! `mzd-kit-base-<ver>.tar.zst` builder.

use crate::bsp::armhf::{self, ArmhfModeFlags, BuildArmhfArgs};
use crate::bsp::{ensure_safe_out_dir, host_uid_gid, run_status};
use clap::Args;
use mzd_check::check_static_arm32_elf_file;
use mzd_pack::{
    pack_base_bundle, pack_slot_initramfs, pack_stage2_overlay, BaseBundleOptions,
    SlotInitramfsOptions,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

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

const BASE_CONTAINER_SH: &str = r#"
set -euo pipefail
export TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0
export KBUILD_BUILD_TIMESTAMP="1970-01-01 00:00:00 UTC"
export KBUILD_BUILD_USER=mzd-kit
export KBUILD_BUILD_HOST=mzd-kit
export KBUILD_BUILD_VERSION=1

ROOT=/scratch/arm-tools/rootfs
OVL=/tmp/ovl-stage
STAGE=/tmp/initramfs-stage
rm -rf "$OVL" "$STAGE" /tmp/base-ir

# 1. Stage base Bookworm userspace + Post-Drive STA + Slim Radio into $OVL
mkdir -p "$OVL"/{usr/bin,usr/sbin,usr/libexec/bluetooth,usr/libexec/openssh,usr/share/udhcpc,lib/arm-linux-gnueabihf,usr/lib/arm-linux-gnueabihf/xtables,etc/dbus-1/system.d,etc/ssl/certs}
for b in usr/bin/amixer usr/bin/aplay usr/bin/media-ctl usr/bin/v4l2-ctl usr/bin/dbus-daemon usr/bin/iw \
         usr/sbin/hostapd usr/sbin/wpa_supplicant usr/libexec/bluetooth/bluetoothd; do
  [ -f "$ROOT/$b" ] && cp -L "$ROOT/$b" "$OVL/$b" && chmod 755 "$OVL/$b"
done
for cand in usr/sbin/xtables-legacy-multi sbin/xtables-legacy-multi; do
  if [ -f "$ROOT/$cand" ]; then
    cp -L "$ROOT/$cand" "$OVL/usr/sbin/xtables-legacy-multi"
    chmod 755 "$OVL/usr/sbin/xtables-legacy-multi"
    break
  fi
done
[ -f "$OVL/usr/sbin/xtables-legacy-multi" ] || { echo "ERROR: missing xtables-legacy-multi" >&2; exit 1; }
for xt in libxt_standard.so libxt_conntrack.so libxt_state.so libxt_udp.so libxt_tcp.so; do
  for d in usr/lib/arm-linux-gnueabihf/xtables lib/arm-linux-gnueabihf/xtables; do
    if [ -e "$ROOT/$d/$xt" ]; then
      cp -L "$ROOT/$d/$xt" "$OVL/usr/lib/arm-linux-gnueabihf/xtables/$xt"
      chmod 755 "$OVL/usr/lib/arm-linux-gnueabihf/xtables/$xt"
      break
    fi
  done
  [ -f "$OVL/usr/lib/arm-linux-gnueabihf/xtables/$xt" ] || { echo "ERROR: missing xtables plugin $xt" >&2; exit 1; }
done
cp -L "$ROOT/etc/ssl/certs/ca-certificates.crt" "$OVL/etc/ssl/certs/ca-certificates.crt"
chmod 644 "$OVL/etc/ssl/certs/ca-certificates.crt"

for sb in usr/bin/dbus-daemon usr/libexec/bluetooth/bluetoothd usr/sbin/hostapd \
          lib/arm-linux-gnueabihf/libdbus-1.so.3 usr/sbin/wpa_supplicant \
          usr/sbin/sshd usr/libexec/openssh/sshd-session usr/libexec/openssh/sshd-auth \
          usr/libexec/openssh/sftp-server usr/bin/ssh-keygen usr/bin/scp; do
  [ -f "/slim-radio/$sb" ] && [ ! -L "/slim-radio/$sb" ] || { echo "ERROR: missing /slim-radio/$sb" >&2; exit 1; }
  cp -f "/slim-radio/$sb" "$OVL/$sb" && chmod 755 "$OVL/$sb"
done
for d in etc/dbus-1 usr/share/dbus-1 usr/share/alsa; do
  [ -d "$ROOT/$d" ] && mkdir -p "$OVL/$d" && cp -a "$ROOT/$d/." "$OVL/$d/"
done
for nss in libnss_files.so.2 libnss_dns.so.2; do
  for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
    [ -e "$d/$nss" ] && cp -L "$d/$nss" "$OVL/lib/arm-linux-gnueabihf/$nss" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/$nss" && break
  done
done
for b in mzd-vpu mzd-cam mzd-persist mzdctl; do
  cp -f "/preview/$b" "$OVL/usr/bin/$b" && chmod 755 "$OVL/usr/bin/$b"
done

cat > "$OVL/usr/share/udhcpc/default.script" << 'UDHCPC_EOF'
#!/bin/sh
set -u
[ -n "${1:-}" ] && [ -n "${interface:-}" ] || exit 0
case "$interface" in *[!A-Za-z0-9_.-]*) exit 1 ;; esac
rc_path="${MZD_UDHCPC_RESOLV_CONF:-/run/mzd-init/resolv.conf}"
rc_dir="$(dirname "$rc_path")"
clear_rc() { [ -e "$rc_path" ] && [ ! -L "$rc_path" ] && rm -f "$rc_path" 2>/dev/null || true; }
case "$1" in
  deconfig)
    i=0; while [ "$i" -lt 8 ] && ip -4 route del default dev "$interface" 2>/dev/null; do i=$((i + 1)); done
    ip -4 addr flush dev "$interface" 2>/dev/null || true
    ip link set dev "$interface" up 2>/dev/null || true
    clear_rc
    ;;
  bound|renew)
    [ -n "${ip:-}" ] || exit 1
    case "$ip" in *[!0-9.]*) exit 1 ;; esac
    ip -4 addr flush dev "$interface" 2>/dev/null || true
    cidr="${mask:-}"; case "$cidr" in *[!0-9]*) cidr="" ;; esac
    bcast="${broadcast:-}"; case "$bcast" in *[!0-9.]*) bcast="" ;; esac
    if [ -n "$cidr" ]; then
      if [ -n "$bcast" ]; then ip -4 addr add "${ip}/${cidr}" broadcast "$bcast" dev "$interface"
      else ip -4 addr add "${ip}/${cidr}" dev "$interface"; fi
    elif [ -n "${subnet:-}" ]; then
      case "$subnet" in *[!0-9.]*) exit 1 ;; esac
      if [ -n "$bcast" ]; then ifconfig "$interface" "$ip" netmask "$subnet" broadcast "$bcast" up
      else ifconfig "$interface" "$ip" netmask "$subnet" up; fi
    else
      ip -4 addr add "${ip}/24" dev "$interface"
    fi
    if [ -n "${router:-}" ]; then
      i=0; while [ "$i" -lt 8 ] && ip -4 route del default dev "$interface" 2>/dev/null; do i=$((i + 1)); done
      for r in $router; do
        case "$r" in *[!0-9.]*) continue ;; esac
        ip -4 route add default via "$r" dev "$interface" 2>/dev/null && break
      done
    fi
    if [ -n "${dns:-}" ]; then
      mkdir -p "$rc_dir" 2>/dev/null || true
      if [ -d "$rc_dir" ] && [ ! -L "$rc_dir" ] && [ ! -L "$rc_path" ]; then
        tmp_rc="${rc_path}.udhcpc.$$"; : > "$tmp_rc"; cnt=0
        for ns in $dns; do
          case "$ns" in *[!0-9.]*) continue ;; esac
          printf 'nameserver %s\n' "$ns" >> "$tmp_rc"; cnt=$((cnt + 1)); [ "$cnt" -ge 3 ] && break
        done
        if [ "$cnt" -gt 0 ]; then chmod 644 "$tmp_rc" 2>/dev/null || true; mv -f "$tmp_rc" "$rc_path"
        else rm -f "$tmp_rc"; clear_rc; fi
      fi
    else clear_rc; fi
    ;;
esac
exit 0
UDHCPC_EOF
chmod 755 "$OVL/usr/share/udhcpc/default.script"

# 2. Assemble RAM-resident $STAGE initramfs tree
mkdir -p "$STAGE"/{bin,sbin,usr/bin,usr/sbin,usr/libexec/bluetooth,usr/libexec/openssh,etc/dbus-1,etc/bluetooth,etc/mzd/init,etc/mzd/services.d,etc/ssl/certs,etc/udhcpc,usr/share/udhcpc,lib/arm-linux-gnueabihf,usr/lib/arm-linux-gnueabihf/xtables,usr/lib/arm-linux-gnueabihf/dri,usr/share/mzd,run/dbus,run/mzd,run/mzd-init,run/sshd,var/run/hostapd,var/lib/bluetooth,var/lib/mzd/guest,var/lib/mzd/diag-queue,var/lib/misc,dev/shm,proc,sys/kernel/debug,tmp,mnt/cmuboot,mnt/liveusb,mnt/usb,lib/firmware/ti-connectivity,lib/firmware/vpu,lib/firmware/imx/sdma}
chmod 750 "$STAGE/run/mzd"
chmod 755 "$STAGE/run/sshd"
chmod 700 "$STAGE/run/mzd-init" "$STAGE/var/lib/mzd" "$STAGE/var/lib/mzd/guest" "$STAGE/var/lib/mzd/diag-queue"
ln -sf ../../run/dbus "$STAGE/var/run/dbus"
ln -sf ../run/mzd-init/timezone "$STAGE/etc/TZ"
ln -sf ../run/mzd-init/resolv.conf "$STAGE/etc/resolv.conf"

mkdir -p /tmp/base-ir
gzip -dc /scratch/initramfs.cpio.gz | (cd /tmp/base-ir && cpio -id >/dev/null 2>&1)
cp -a /tmp/base-ir/bin/busybox "$STAGE/bin/busybox"
chmod 755 "$STAGE/bin/busybox"
for app in sh ash ls cat echo printf date mount umount mkdir rm cp mv chmod chown ln sleep usleep \
           dmesg ps kill killall pidof grep head tail sed awk tr cut wc sort uniq sync dd hwclock \
           timeout touch stat readlink basename dirname env mktemp test \
           ip ifconfig route ping udhcpd udhcpc dumpleases telnetd wget gunzip gzip zcat cpio httpd \
           uname devmem i2cdetect i2cget i2cset i2cdump poweroff reboot mknod df free top seq find strings xargs od \
           renice switch_root sha256sum; do
  ln -sf busybox "$STAGE/bin/$app"
done
ln -sf busybox "$STAGE/bin/["

LD_LINUX=""
for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
  [ -e "$d/ld-linux-armhf.so.3" ] && { LD_LINUX="$d/ld-linux-armhf.so.3"; break; }
done
[ -n "$LD_LINUX" ] || { echo "ERROR: missing ld-linux-armhf.so.3" >&2; exit 1; }
cp -L "$LD_LINUX" "$STAGE/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
chmod 755 "$STAGE/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
ln -sf arm-linux-gnueabihf/ld-linux-armhf.so.3 "$STAGE/lib/ld-linux-armhf.so.3"
for lib in libc.so.6 libm.so.6 libgcc_s.so.1 libstdc++.so.6 libdl.so.2 libpthread.so.0 librt.so.1; do
  for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
    [ -e "$d/$lib" ] && cp -L "$d/$lib" "$STAGE/lib/arm-linux-gnueabihf/$lib" && chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$lib" && break
  done
done

for b in mzdd mzd-carrier mzd-boot; do
  cp -f "/preview/$b" "$STAGE/bin/$b" && chmod 755 "$STAGE/bin/$b"
done
for b in usr/sbin/hostapd usr/sbin/wpa_supplicant usr/sbin/sshd usr/sbin/xtables-legacy-multi \
         usr/libexec/openssh/sshd-session usr/libexec/openssh/sshd-auth usr/libexec/openssh/sftp-server \
         usr/bin/ssh-keygen usr/bin/scp usr/bin/dbus-daemon usr/libexec/bluetooth/bluetoothd \
         usr/bin/amixer usr/bin/aplay usr/bin/iw usr/bin/media-ctl \
         usr/bin/mzd-vpu usr/bin/mzd-cam usr/bin/mzd-persist usr/bin/mzdctl; do
  cp -f "$OVL/$b" "$STAGE/$b" && chmod 755 "$STAGE/$b"
done
ln -sf aplay "$STAGE/usr/bin/arecord"
ln -sf ../libexec/bluetooth/bluetoothd "$STAGE/usr/sbin/bluetoothd"
ln -sf xtables-legacy-multi "$STAGE/usr/sbin/iptables-legacy"
ln -sf xtables-legacy-multi "$STAGE/usr/sbin/iptables"
cp -a "$OVL/usr/lib/arm-linux-gnueabihf/xtables/." "$STAGE/usr/lib/arm-linux-gnueabihf/xtables/"
cp -f "$OVL/etc/ssl/certs/ca-certificates.crt" "$STAGE/etc/ssl/certs/ca-certificates.crt"
cp -f "$OVL/usr/share/udhcpc/default.script" "$STAGE/usr/share/udhcpc/default.script"
ln -sf ../../usr/share/udhcpc/default.script "$STAGE/etc/udhcpc/default.script"
[ -d "$OVL/etc/dbus-1" ] && cp -a "$OVL/etc/dbus-1/." "$STAGE/etc/dbus-1/"
[ -d "$OVL/usr/share/dbus-1" ] && mkdir -p "$STAGE/usr/share/dbus-1" && cp -a "$OVL/usr/share/dbus-1/." "$STAGE/usr/share/dbus-1/"
cp -f /slim-radio/lib/arm-linux-gnueabihf/libdbus-1.so.3 "$STAGE/lib/arm-linux-gnueabihf/libdbus-1.so.3"
for nss in libnss_files.so.2 libnss_dns.so.2; do
  [ -f "$OVL/lib/arm-linux-gnueabihf/$nss" ] && cp -f "$OVL/lib/arm-linux-gnueabihf/$nss" "$STAGE/lib/arm-linux-gnueabihf/$nss"
done
if [ -d "$OVL/usr/share/alsa" ]; then
  mkdir -p "$STAGE/usr/share/alsa/cards" "$STAGE/usr/share/alsa/ctl" "$STAGE/usr/share/alsa/pcm"
  [ -f "$OVL/usr/share/alsa/alsa.conf" ] && cp -f "$OVL/usr/share/alsa/alsa.conf" "$STAGE/usr/share/alsa/alsa.conf"
  [ -f "$OVL/usr/share/alsa/cards/aliases.conf" ] && cp -f "$OVL/usr/share/alsa/cards/aliases.conf" "$STAGE/usr/share/alsa/cards/aliases.conf"
  [ -f "$OVL/usr/share/alsa/ctl/default.conf" ] && cp -f "$OVL/usr/share/alsa/ctl/default.conf" "$STAGE/usr/share/alsa/ctl/default.conf"
  [ -d "$OVL/usr/share/alsa/pcm" ] && cp -a "$OVL/usr/share/alsa/pcm/." "$STAGE/usr/share/alsa/pcm/"
fi

# Lean Mesa etnaviv + kmsro (preserving hardlink inode between etnaviv_dri.so and imx-drm_dri.so)
cp -a /etnaviv/usr/lib/arm-linux-gnueabihf/. "$STAGE/usr/lib/arm-linux-gnueabihf/"
ln -f "$STAGE/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so" "$STAGE/usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so"
[ -f /etnaviv/usr/share/greenlight/mesa-profile.txt ] && cp -f /etnaviv/usr/share/greenlight/mesa-profile.txt "$STAGE/usr/share/mzd/mesa-profile.txt"

cat > "$STAGE/etc/bluetooth/main.conf" << 'BTEOF'
[General]
Name = Mazda Connect
Class = 0x200408
ControllerMode = bredr
DiscoverableTimeout = 120
PairableTimeout = 0
FastConnectable = true
JustWorksRepairing = always

[Policy]
AutoEnable = true
BTEOF

cat > "$STAGE/etc/passwd" << 'EOF'
root:x:0:0:root:/root:/bin/sh
messagebus:x:101:101:D-Bus:/run/dbus:/bin/false
bluetooth:x:102:102:Bluetooth:/var/lib/bluetooth:/bin/false
sshd:x:103:103:OpenSSH:/run/sshd:/bin/false
EOF
cat > "$STAGE/etc/group" << 'EOF'
root:x:0:
messagebus:x:101:
bluetooth:x:102:root
sshd:x:103:
EOF
cat > "$STAGE/etc/nsswitch.conf" << 'EOF'
passwd: files
group: files
hosts: files dns
EOF
cat > "$STAGE/etc/udhcpd.conf" << 'EOF'
interface wlan0
start 192.168.100.100
end 192.168.100.200
opt subnet 255.255.255.0
opt lease 86400
auto_time 15
pidfile /run/mzd-init/udhcpd.pid
lease_file /var/lib/misc/udhcpd.leases
EOF
touch "$STAGE/var/lib/misc/udhcpd.leases"

# Firmware staging
TI_FW="$STAGE/lib/firmware/ti-connectivity"
cp -f /scratch/wl128x-fw5/wl128x-fw-5-mr.bin "$TI_FW/wl128x-fw-5-mr.bin"
cp --remove-destination /scratch/cmu-bins/lib/firmware/ti-connectivity/wl1271-nvs.bin "$TI_FW/wl1271-nvs.bin"
cp --remove-destination /scratch/cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin "$TI_FW/wl128x-nvs.bin"
ln -sf wl1271-nvs.bin "$TI_FW/wl127x-nvs.bin"
if [ -f /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts ]; then
  cp -f /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts "$TI_FW/TI128x_INIT.bts"
  for sym in TIInit_10.6.15.bts TIInit_7.6.15.bts TIInit_7.2.31.bts TIInit_6.0.15.bts TIInit_11.8.32.bts; do
    ln -sf TI128x_INIT.bts "$TI_FW/$sym"
  done
elif [ "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" != "1" ]; then
  echo "ERROR: missing TI128x_INIT.bts" >&2; exit 1
fi
if [ -f /preview/vpu_fw_imx6q_311.bin ]; then
  cp -f /preview/vpu_fw_imx6q_311.bin "$STAGE/lib/firmware/vpu_fw_imx6q.bin"
  ln -sf ../vpu_fw_imx6q.bin "$STAGE/lib/firmware/vpu/vpu_fw_imx6q.bin"
elif [ "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" != "1" ]; then
  echo "ERROR: missing vpu_fw_imx6q_311.bin" >&2; exit 1
fi
cp -f /scratch/sdma-imx6q.bin "$STAGE/lib/firmware/imx/sdma/sdma-imx6q.bin"
cp -f /scratch/regulatory.db "$STAGE/lib/firmware/regulatory.db"
cp -f /scratch/regulatory.db.p7s "$STAGE/lib/firmware/regulatory.db.p7s"

# Stage /init + all bsp/mazda-gen1/init/*.sh helpers + calibration/allowlist JSONs
cp -f /gl/bsp/mazda-gen1/init/init "$STAGE/init" && chmod 755 "$STAGE/init"
for f in /gl/bsp/mazda-gen1/init/*.sh; do
  bn="$(basename "$f")"
  cp -f "$f" "$STAGE/etc/mzd/init/$bn" && chmod 755 "$STAGE/etc/mzd/init/$bn"
done
ln -sf ../../etc/mzd/init/mzd-wifi-ap.sh "$STAGE/usr/sbin/mzd-wifi-ap"
cp -f /gl/bsp/mazda-gen1/atod-calibration.json "$STAGE/etc/mzd/atod-calibration.json"
cp -f /gl/bsp/mazda-gen1/mtd-allowlist.json "$STAGE/etc/mzd/mtd-allowlist.json"
mknod -m 600 "$STAGE/dev/console" c 5 1 2>/dev/null || true
mknod -m 666 "$STAGE/dev/null" c 1 3 2>/dev/null || true

# 3. Pure-bash transitive DT_NEEDED shared library closure + strip (zero Python!)
changed=1
while [ "$changed" -eq 1 ]; do
  changed=0
  while IFS= read -r elf; do
    [ -f "$elf" ] && [ ! -L "$elf" ] || continue
    while IFS= read -r dep; do
      [ -n "$dep" ] || continue
      case "$dep" in ld-linux*) continue ;; esac
      if [ -e "$STAGE/lib/arm-linux-gnueabihf/$dep" ] || [ -e "$STAGE/usr/lib/arm-linux-gnueabihf/$dep" ]; then
        continue
      fi
      for sd in "$OVL/lib/arm-linux-gnueabihf" "$OVL/usr/lib/arm-linux-gnueabihf" "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
        if [ -e "$sd/$dep" ]; then
          cp -L "$sd/$dep" "$STAGE/lib/arm-linux-gnueabihf/$dep"
          chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$dep"
          changed=1
          break
        fi
      done
    done < <(arm-linux-gnueabihf-readelf -d "$elf" 2>/dev/null | awk -F'[][]' '/\(NEEDED\)/ {print $2}')
  done < <(find "$STAGE/bin" "$STAGE/usr/bin" "$STAGE/usr/sbin" "$STAGE/usr/libexec" "$STAGE/lib/arm-linux-gnueabihf" "$STAGE/usr/lib/arm-linux-gnueabihf" -type f 2>/dev/null)
done

# Strip non-busybox, non-ld-linux ELFs (preserving DRI hardlink)
declare -A STRIPPED_INO=()
while IFS= read -r elf; do
  bn="$(basename "$elf")"
  case "$bn" in busybox|ld-linux*) continue ;; esac
  ino="$(stat -c '%d:%i' "$elf")"
  [ -n "${STRIPPED_INO[$ino]+x}" ] && continue
  STRIPPED_INO["$ino"]=1
  head -c 4 "$elf" 2>/dev/null | grep -q $'\x7fELF' || continue
  arm-linux-gnueabihf-strip --strip-unneeded "$elf" 2>/dev/null || true
done < <(find "$STAGE/bin" "$STAGE/usr/bin" "$STAGE/usr/sbin" "$STAGE/usr/libexec" "$STAGE/lib/arm-linux-gnueabihf" "$STAGE/usr/lib/arm-linux-gnueabihf" -type f 2>/dev/null)

# Pack reproducible SVR4 newc CPIO
find "$STAGE" -exec touch -h -d @0 {} + 2>/dev/null || true
pack_cpio() {
  (cd "$STAGE" && LC_ALL=C find . -print0 | LC_ALL=C sort -z | cpio --null --reproducible -R 0:0 -o -H newc 2>/dev/null)
}
if [ "${FASTBOOT:-0}" = "1" ]; then
  INITRAMFS_KERNEL_SRC=""
  pack_cpio > "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio"
  zstd -19 -T1 --zstd=wlog=21 -f -q "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio" -o "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
  rm -f "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio"
else
  INITRAMFS_KERNEL_SRC="/tmp/initramfs-${IMAGE_TAG}.cpio"
  pack_cpio > "$INITRAMFS_KERNEL_SRC"
  gzip -n -9 -c "$INITRAMFS_KERNEL_SRC" > "/preview/initramfs-${IMAGE_TAG}.cpio.gz"
fi

# 4. Build Linux 7.3.7 zImage + DTB + slot-init.elf + oc_kexec_jump.ko
cp -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu.dts /build/linux/arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu.dts
cp -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts /build/linux/arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu-fastboot.dts
cd /build/linux
for p in /gl/bsp/mazda-gen1/patches/*.patch; do
  if ! patch -p1 -R -f --fuzz=0 --dry-run --silent < "$p" >/dev/null 2>&1; then
    patch -p1 -f --fuzz=0 < "$p"
  fi
done

if [ -f /gl/bsp/mazda-gen1/init/slot-init-c/slot-init.c ]; then
  arm-linux-gnueabihf-gcc -DMZD_SLOT_INIT_FREESTANDING -static -no-pie -nostdlib -ffreestanding -fno-builtin -Os \
    -Wall -Wextra -Werror -fno-stack-protector -fno-asynchronous-unwind-tables \
    -ffunction-sections -fdata-sections -Wl,--gc-sections,-z,noexecstack,--build-id=none \
    -s -o /preview/slot-init.elf /gl/bsp/mazda-gen1/init/slot-init-c/slot-init.c
fi

make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- imx_v6_v7_defconfig
scripts/kconfig/merge_config.sh -m .config /gl/bsp/mazda-gen1/kernel.fragment
if [ "${FASTBOOT:-0}" = "1" ]; then
  scripts/kconfig/merge_config.sh -m .config /gl/bsp/mazda-gen1/kernel-fastboot.fragment
  scripts/config --enable CONFIG_KERNEL_LZ4 --disable CONFIG_KERNEL_GZIP --set-str CONFIG_INITRAMFS_SOURCE ""
  DTB_TARGET="nxp/imx/imx6q-mazda-cmu-fastboot.dtb"
  DTB_BASENAME="imx6q-mazda-cmu-fastboot.dtb"
  ZIMG_PREFIX="zImage-7.3.7-greenlight-${IMAGE_TAG}-fastboot-lz4"
else
  scripts/config --set-str CONFIG_INITRAMFS_SOURCE "$INITRAMFS_KERNEL_SRC"
  DTB_TARGET="nxp/imx/imx6q-mazda-cmu.dtb"
  DTB_BASENAME="imx6q-mazda-cmu.dtb"
  ZIMG_PREFIX="zImage-7.3.7-greenlight-${IMAGE_TAG}"
fi
make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- olddefconfig

for sym in CONFIG_MTD CONFIG_MTD_BLOCK CONFIG_MTD_SPI_NOR CONFIG_MTD_RAW_NAND \
           CONFIG_MTD_NAND_GPMI_NAND CONFIG_SPI_FSL_QUADSPI CONFIG_DRM_MSM CONFIG_RTC_NVMEM \
           CONFIG_NVMEM CONFIG_NVMEM_IMX_OCOTP CONFIG_NVMEM_IMX_IIM CONFIG_NVMEM_SNVS_LPGPR CONFIG_IMX_THERMAL; do
  st="$(scripts/config --state "$sym")"
  [ "$st" = "n" ] || [ "$st" = "undef" ] || { echo "ZERO_BRICK_KCONFIG_VIOLATION: $sym=$st" >&2; exit 1; }
done

make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- LZ4="$(command -v lz4)" \
  KCFLAGS="-ffile-prefix-map=/build/linux=." \
  KBUILD_BUILD_TIMESTAMP="1970-01-01 00:00:00 UTC" \
  KBUILD_BUILD_USER=mzd-kit KBUILD_BUILD_HOST=mzd-kit KBUILD_BUILD_VERSION=1 \
  -j"$(nproc)" zImage "$DTB_TARGET"

COMPILED_DTB="/build/linux/arch/arm/boot/dts/${DTB_TARGET}"
for node in /soc/bus@2000000/spba-bus@2000000/spi@2008000 /soc/nand-controller@112000 /soc/bus@2100000/efuse@21bc000; do
  [ "$(fdtget -t s "$COMPILED_DTB" "$node" status 2>/dev/null || echo missing)" = "disabled" ] || { echo "ZERO_BRICK_DTB_VIOLATION: $node" >&2; exit 1; }
done
usdhc3_st="$(fdtget -t s "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 status 2>/dev/null || echo missing)"
if [ "${FASTBOOT:-0}" = "1" ]; then
  [ "$usdhc3_st" = "okay" ] || { echo "FASTBOOT_DTB_VIOLATION: usdhc3=$usdhc3_st" >&2; exit 1; }
  for p in mazda,boot1-only-rw no-1-8-v non-removable no-sd no-sdio; do
    fdtget -p "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 | grep -Fxq "$p"
  done
else
  [ "$usdhc3_st" = "disabled" ] || { echo "ZERO_BRICK_DTB_VIOLATION: usdhc3=$usdhc3_st" >&2; exit 1; }
fi

cp -f /build/linux/arch/arm/boot/zImage "/preview/${ZIMG_PREFIX}"
cp -f "$COMPILED_DTB" "/preview/${DTB_BASENAME}"
cat /build/linux/arch/arm/boot/zImage "$COMPILED_DTB" > "/preview/${ZIMG_PREFIX}-dtb"

arm-linux-gnueabihf-gcc -O2 -Wall -fno-PIC -fno-PIE -ffreestanding -nostdlib -march=armv7-a -marm -mfloat-abi=soft \
  -ffile-prefix-map=/gl=/mzd-kit -c /gl/bsp/mazda-gen1/kexec/oc_kexec_jump.c -o /tmp/oc_kexec_jump.o
arm-linux-gnueabihf-gcc -march=armv7-a -marm -mfloat-abi=soft \
  -ffile-prefix-map=/gl=/mzd-kit -c /gl/bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S -o /tmp/oc_kexec_jump_tramp.o
arm-linux-gnueabihf-ld -r /tmp/oc_kexec_jump.o /tmp/oc_kexec_jump_tramp.o -o "/preview/oc_kexec_jump-${IMAGE_TAG}.ko"

chown -R "${HOST_UID}:${HOST_GID}" /preview 2>/dev/null || true
"#;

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
    if slot_elf.is_file() {
        let rep = check_static_arm32_elf_file(&slot_elf, true, Some(16_384))?;
        if !rep.is_ok() {
            return Err(format!("slot-init.elf check failed: {:?}", rep.violations));
        }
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

pub fn run(repo: &Path, args: &BuildBaseArgs) -> Result<(), String> {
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
            image: rust_image,
            offline,
            in_container: false,
            mode: ArmhfModeFlags {
                clean: false,
                repro: false,
                clippy: false,
            },
        },
    )?;

    let kernel_image = args
        .kernel_image
        .clone()
        .or_else(|| {
            std::env::var("GREENLIGHT_KERNEL_IMAGE")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "mzd-kernel-builder:release".to_string());
    let kernel_vol = args
        .kernel_vol
        .clone()
        .or_else(|| {
            std::env::var("GREENLIGHT_KERNEL_VOL")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "linux7-build".to_string());
    let (uid, gid) = host_uid_gid();
    let allow_no_fw = args.flags.allow_no_proprietary_firmware
        || std::env::var("MZD_ALLOW_NO_PROPRIETARY_FIRMWARE")
            .ok()
            .as_deref()
            == Some("1");

    run_status(
        Command::new("docker")
            .args(["run", "--rm"])
            .args(["-v", &format!("{kernel_vol}:/build")])
            .args(["-v", &format!("{}:/gl:ro", repo.display())])
            .args(["-v", &format!("{}:/scratch:ro", sysroot_dir.display())])
            .args(["-v", &format!("{}:/etnaviv:ro", etnaviv_dir.display())])
            .args([
                "-v",
                &format!("{}:/slim-radio:ro", slim_radio_dir.display()),
            ])
            .args(["-v", &format!("{}:/preview", out_dir.display())])
            .args(["-e", &format!("IMAGE_TAG={}", args.image_tag)])
            .args([
                "-e",
                &format!("FASTBOOT={}", u8::from(args.flags.fastboot_emmc_boot1)),
            ])
            .args([
                "-e",
                &format!(
                    "MZD_ALLOW_NO_PROPRIETARY_FIRMWARE={}",
                    u8::from(allow_no_fw)
                ),
            ])
            .args(["-e", &format!("HOST_UID={uid}")])
            .args(["-e", &format!("HOST_GID={gid}")])
            .arg(&kernel_image)
            .args(["bash", "-c", BASE_CONTAINER_SH]),
        "build-base kernel+initramfs docker",
    )?;

    finalize_base_artifacts(&out_dir, args, allow_no_fw)
}
