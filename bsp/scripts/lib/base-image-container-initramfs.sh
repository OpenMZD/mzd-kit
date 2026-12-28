#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Step 2B-1 (Container): Stage single-stage RAM initramfs layout, BlueZ main.conf & tool gate.

# --- B. Single-stage RAM-resident initramfs (100% self-contained, CarPlay-free mzd-kit-base!) ---
STAGE=/tmp/initramfs-stage
rm -rf "$STAGE"
mkdir -p "$STAGE"/{bin,sbin,usr/bin,usr/sbin,usr/libexec/bluetooth,etc/dbus-1,etc/mzd/init,etc/mzd/services.d,lib/arm-linux-gnueabihf,lib/stock,usr/lib/arm-linux-gnueabihf,run/dbus,run/mzd,run/mzd-init,var/run/hostapd,var/lib/bluetooth,var/lib/mzd/guest,var/lib/misc,dev/shm,proc,sys/kernel/debug,tmp,mnt/cmuboot,mnt/liveusb,mnt/usb,lib/firmware/ti-connectivity,lib/firmware/vpu,lib/firmware/imx/sdma}
chmod 750 "$STAGE/run/mzd"
chmod 700 "$STAGE/run/mzd-init" "$STAGE/var/lib/mzd" "$STAGE/var/lib/mzd/guest"
ln -sf ../../run/dbus "$STAGE/var/run/dbus"
ln -sf ../run/mzd-init/timezone "$STAGE/etc/TZ"

mkdir -p /tmp/base-ir
gzip -dc /scratch/initramfs.cpio.gz | (cd /tmp/base-ir && cpio -id >/dev/null 2>&1)
cp -a /tmp/base-ir/bin/busybox "$STAGE/bin/busybox"
chmod 755 "$STAGE/bin/busybox"

for app in sh ash ls cat echo printf date mount umount mkdir rm cp mv chmod chown ln sleep usleep \
           dmesg ps kill killall pidof grep head tail sed awk tr cut wc sort uniq sync dd hwclock \
           timeout touch stat readlink basename dirname env mktemp test \
           ip ifconfig route ping udhcpd dumpleases telnetd wget gunzip gzip zcat cpio httpd \
           uname devmem i2cdetect i2cget i2cset i2cdump poweroff reboot mknod df free top seq find strings xargs od \
           renice switch_root sha256sum; do
  ln -sf busybox "$STAGE/bin/$app"
done
ln -sf busybox "$STAGE/bin/["
# Fail-closed check: Path A mmcblk0p3 switch_root and PID-1 handoff require switch_root & sha256sum applets in busybox.
python3 - "$STAGE/bin/busybox" << "REQ_APPLETS_PYEOF"
import sys
data = open(sys.argv[1], "rb").read()
missing = [app for app in ("switch_root", "sha256sum") if (b"\x00" + app.encode("ascii") + b"\x00") not in data]
if missing:
    raise SystemExit("ERROR: initramfs busybox missing required Path A applets: " + ", ".join(missing))
REQ_APPLETS_PYEOF
# Issue #4 P1-3: Link BusyBox udhcpc applet when present; fail closed under --with-postdrive-sta if unavailable.
if python3 - "$STAGE/bin/busybox" << "UDHCPC_PYEOF"
import sys
data = open(sys.argv[1], "rb").read()
sys.exit(0 if b"\x00udhcpc\x00" in data else 1)
UDHCPC_PYEOF
then
  ln -sf busybox "$STAGE/bin/udhcpc"
elif [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ] && [ ! -x "$OVL/usr/sbin/udhcpc" ]; then
  echo "ERROR: --with-postdrive-sta requires udhcpc (absent from initramfs busybox and ARMv7 sysroot)" >&2
  exit 1
fi
# Link BusyBox nice/renice strictly from the real BusyBox applet_names table (never raw
# \x00nice\x00 substring matching, which falsely matches ps nice column header in
# Debian Bookworm busybox-static where nice is omitted and renice is compiled in!).
python3 - "$STAGE/bin/busybox" "$STAGE/bin" << "NICE_PYEOF"
import os, sys
data = open(sys.argv[1], "rb").read()
bin_dir = sys.argv[2]
start = data.find(b"\x00[\x00[[\x00")
if start == -1:
    raise SystemExit("ERROR: unable to locate BusyBox applet_names table in " + sys.argv[1])
end = data.find(b"\x00\x00", start + 1)
if end == -1:
    raise SystemExit("ERROR: unterminated BusyBox applet_names table in " + sys.argv[1])
applets = set(data[start + 1:end].decode("ascii", "replace").split("\x00"))
has_nice = "nice" in applets
has_renice = "renice" in applets
has_dumpleases = "dumpleases" in applets
if not has_nice and not has_renice:
    raise SystemExit("ERROR: initramfs busybox compiles neither nice nor renice applet for run_low_prio")
if not has_dumpleases:
    raise SystemExit("ERROR: initramfs busybox omits dumpleases applet required by udhcpd-lease-sync.sh")
if has_nice:
    dst = os.path.join(bin_dir, "nice")
    if os.path.lexists(dst):
        os.unlink(dst)
    os.symlink("busybox", dst)
if not has_renice:
    dst = os.path.join(bin_dir, "renice")
    if os.path.lexists(dst):
        os.unlink(dst)
NICE_PYEOF

# Minimal glibc runtime for single-stage /bin/mzdd, /bin/mzd-guest, & /bin/mzd-carrier (UsrMerge-safe!)
cp -L "$LD_LINUX" "$STAGE/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
chmod 755 "$STAGE/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
ln -sf arm-linux-gnueabihf/ld-linux-armhf.so.3 "$STAGE/lib/ld-linux-armhf.so.3"
for lib in libc.so.6 libm.so.6 libgcc_s.so.1; do
  for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
    if [ -e "$d/$lib" ]; then
      cp -L "$d/$lib" "$STAGE/lib/arm-linux-gnueabihf/$lib"
      chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$lib"
      break
    fi
  done
done

if [ -f /preview/mzdd ] && [ ! -L /preview/mzdd ]; then
  cp -f /preview/mzdd "$STAGE/bin/mzdd"
  chmod 755 "$STAGE/bin/mzdd"
fi
if [ -f /preview/mzd-carrier ]; then
  cp -f /preview/mzd-carrier "$STAGE/bin/mzd-carrier"
  chmod 755 "$STAGE/bin/mzd-carrier"
fi
if [ -f /preview/mzd-boot ] && [ ! -L /preview/mzd-boot ]; then
  cp -f /preview/mzd-boot "$STAGE/bin/mzd-boot"
  chmod 755 "$STAGE/bin/mzd-boot"
fi

# Stage lean T=0 RAM-resident radio, Bluetooth, VPU, Camera, Persist, Audio & optional CarPlay receiver into initramfs
# Works identically across BOTH 1-partition FAT32 Live USB AND mzd-boot Phase 2B Split-TOOB!
for ram_bin in \
  usr/sbin/hostapd \
  usr/bin/dbus-daemon \
  usr/libexec/bluetooth/bluetoothd \
  usr/bin/bluetoothctl \
  usr/bin/amixer \
  usr/bin/aplay \
  usr/bin/mzd-vpu \
  usr/bin/mzd-cam \
  usr/bin/media-ctl \
  usr/bin/mzd-persist; do
  if [ ! -f "$OVL/$ram_bin" ]; then
    echo "ERROR: Fast-boot RAM-resident initramfs missing required binary $ram_bin in overlay!" >&2
    exit 1
  fi
  cp -f "$OVL/$ram_bin" "$STAGE/$ram_bin"
  chmod 755 "$STAGE/$ram_bin"
done
if [ -f "$OVL/usr/bin/iw" ]; then
  cp -f "$OVL/usr/bin/iw" "$STAGE/usr/bin/iw"
  chmod 755 "$STAGE/usr/bin/iw"
elif [ -f "$OVL/usr/sbin/iw" ]; then
  cp -f "$OVL/usr/sbin/iw" "$STAGE/usr/bin/iw"
  chmod 755 "$STAGE/usr/bin/iw"
else
  echo "ERROR: Fast-boot RAM-resident initramfs missing required binary usr/bin/iw!" >&2
  exit 1
fi
ln -sf aplay "$STAGE/usr/bin/arecord"
ln -sf ../libexec/bluetooth/bluetoothd "$STAGE/usr/sbin/bluetoothd"
if [ -f "$OVL/usr/bin/mzdctl" ]; then
  cp -f "$OVL/usr/bin/mzdctl" "$STAGE/usr/bin/mzdctl"
  chmod 755 "$STAGE/usr/bin/mzdctl"
fi
if [ -f "$OVL/usr/bin/mzd-check" ]; then
  cp -f "$OVL/usr/bin/mzd-check" "$STAGE/usr/bin/mzd-check"
  chmod 755 "$STAGE/usr/bin/mzd-check"
fi
# BlueZ AutoEnable + automotive BR/EDR profile config (without main.conf, BlueZ 5.66 boots Powered=false!)
mkdir -p "$STAGE/etc/bluetooth"
cat > "$STAGE/etc/bluetooth/main.conf" << "BTEOF"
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
chmod 644 "$STAGE/etc/bluetooth/main.conf"

# In Phase 2B Fast-Boot mode (mzd-boot Split-TOOB), also embed static musl option-a2-ffx00 in type=1 initrd!
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  if [ ! -f /preview/option-a2-ffx00 ] || [ -L /preview/option-a2-ffx00 ]; then
    echo "ERROR: --fastboot-emmc-boot1 requires static ARMv7 musl /preview/option-a2-ffx00 (pass --option-a2-bin <MUSL_BIN>)!" >&2
    exit 1
  fi
  cp -f /preview/option-a2-ffx00 "$STAGE/bin/option-a2-ffx00"
  chmod 755 "$STAGE/bin/option-a2-ffx00"
  # Fail-closed static ARM32 ELF gate (matches #53 mzd-carrier validate_flash_helper_elf: 0 PT_INTERP, 0 DT_NEEDED!)
  python3 - "$STAGE/bin/option-a2-ffx00" << "A2_STAGE_PYEOF"
import struct, subprocess, sys
p = sys.argv[1]
data = open(p, "rb").read()
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    raise SystemExit(f"ERROR: {p} is not a 32-bit little-endian ELF!")
_, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
if e_machine != 40 or e_phoff == 0 or e_phnum == 0:
    raise SystemExit(f"ERROR: {p} is not an ARM32 ELF (e_machine={e_machine})!")
for i in range(e_phnum):
    off = e_phoff + i * e_phentsize
    if off + 4 > len(data):
        raise SystemExit(f"ERROR: truncated program header in {p}")
    p_type = struct.unpack_from("<I", data, off)[0]
    if p_type == 3:
        raise SystemExit(f"ERROR: {p} has PT_INTERP (dynamic glibc ELF rejected for Stock 3.0.35 PID-1 flash-helper!)")
out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", p], text=True, stderr=subprocess.DEVNULL)
needed = [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]
if needed:
    raise SystemExit(f"ERROR: {p} has DT_NEEDED entries (must be static musl!): {needed}")
print(f"Fast-Boot /bin/option-a2-ffx00 static ARM32 ELF gate PASS ({len(data)} B, 0 PT_INTERP, 0 DT_NEEDED)")
A2_STAGE_PYEOF
fi

# Required T=0 configs & assets (D-Bus system.conf + bluetooth.conf, ALSA cards, Mazda OEM icons)
[ -d "$OVL/etc/dbus-1" ] && cp -a "$OVL/etc/dbus-1/." "$STAGE/etc/dbus-1/"
if [ -d "$OVL/usr/share/dbus-1" ]; then
  mkdir -p "$STAGE/usr/share/dbus-1"
  cp -a "$OVL/usr/share/dbus-1/." "$STAGE/usr/share/dbus-1/"
fi
if [ "${INCLUDE_SLIM_RADIO:-1}" = "1" ]; then
  cp -f /slim-radio/lib/arm-linux-gnueabihf/libdbus-1.so.3 "$STAGE/lib/arm-linux-gnueabihf/libdbus-1.so.3"
  chmod 755 "$STAGE/lib/arm-linux-gnueabihf/libdbus-1.so.3"
fi
if [ -d "$OVL/usr/share/alsa" ]; then
  # Stage minimal ALSA confs (alsa.conf + aliases + ctl/default.conf + pcm) in T=0 initramfs (-160 KiB vs full cards/)
  mkdir -p "$STAGE/usr/share/alsa/cards" "$STAGE/usr/share/alsa/ctl" "$STAGE/usr/share/alsa/pcm"
  [ -f "$OVL/usr/share/alsa/alsa.conf" ] && cp -f "$OVL/usr/share/alsa/alsa.conf" "$STAGE/usr/share/alsa/alsa.conf"
  [ -f "$OVL/usr/share/alsa/cards/aliases.conf" ] && cp -f "$OVL/usr/share/alsa/cards/aliases.conf" "$STAGE/usr/share/alsa/cards/aliases.conf"
  [ -f "$OVL/usr/share/alsa/ctl/default.conf" ] && cp -f "$OVL/usr/share/alsa/ctl/default.conf" "$STAGE/usr/share/alsa/ctl/default.conf"
  [ -d "$OVL/usr/share/alsa/pcm" ] && cp -a "$OVL/usr/share/alsa/pcm/." "$STAGE/usr/share/alsa/pcm/"
fi

# Fail-closed diagnostic & hardware tool gate (verifies i2c/audio/ALSA ctl/wifi/camera/BT/persist presence in STAGE)
for req_applet in \
  bin/i2cset \
  bin/i2cget \
  bin/i2cdump \
  usr/bin/amixer \
  usr/bin/aplay \
  usr/bin/arecord \
  usr/share/alsa/ctl/default.conf \
  usr/bin/iw \
  usr/bin/media-ctl \
  usr/bin/bluetoothctl \
  usr/bin/mzd-vpu \
  usr/bin/mzd-cam \
  usr/bin/mzd-persist \
  etc/bluetooth/main.conf; do
  if [ ! -e "$STAGE/$req_applet" ]; then
    echo "ERROR: RAM initramfs STAGE missing required tool/config: $req_applet" >&2
    exit 1
  fi
done
if [ "$(readlink "$STAGE/usr/bin/arecord" 2>/dev/null || true)" != "aplay" ]; then
  echo "ERROR: RAM initramfs STAGE usr/bin/arecord must symlink to aplay!" >&2
  exit 1
fi
for nss_lib in libnss_files.so.2 libnss_dns.so.2; do
  if [ -f "$OVL/lib/arm-linux-gnueabihf/$nss_lib" ]; then
    cp -f "$OVL/lib/arm-linux-gnueabihf/$nss_lib" "$STAGE/lib/arm-linux-gnueabihf/$nss_lib"
    chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$nss_lib"
  fi
done

# Lean Mesa etnaviv+kmsro GLES2 runtime (Bookworm Mesa 22.3.6 DRI OR Trixie Mesa 25/26 direct-Gallium!)
# Packed straight into single-stage initramfs so mzd-guest boots into 60 FPS GLES2 at T=0!
if [ "${INCLUDE_ETNAVIV:-1}" = "1" ]; then
  MESA_LAYOUT=""
  if [ -f /etnaviv/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so ] && \
     [ -n "$(find /etnaviv/usr/lib/arm-linux-gnueabihf -maxdepth 1 -type f -name "libgallium-*.so" -print -quit 2>/dev/null)" ]; then
    MESA_LAYOUT="direct-gallium"
  elif [ -f /etnaviv/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so ] && \
       [ -f /etnaviv/usr/lib/arm-linux-gnueabihf/dri/imx-drm_dri.so ]; then
    MESA_LAYOUT="dri-megadriver"
  else
    echo "ERROR: INCLUDE_ETNAVIV=1 but neither Mesa 22 DRI (etnaviv_dri.so + imx-drm_dri.so) nor Mesa 25/26 direct-Gallium (libgallium-*.so + gbm/dri_gbm.so) found in /etnaviv!" >&2
    exit 1
  fi
  mkdir -p "$STAGE/usr/lib/arm-linux-gnueabihf"
  cp -a /etnaviv/lib/arm-linux-gnueabihf/. "$STAGE/lib/arm-linux-gnueabihf/" 2>/dev/null || true
  cp -a /etnaviv/usr/lib/arm-linux-gnueabihf/. "$STAGE/usr/lib/arm-linux-gnueabihf/"
  ALLOW_STALE_MESA_NO_SHADER_CACHE="${ALLOW_STALE_MESA_NO_SHADER_CACHE:-0}" \
    bash /gl/bsp/scripts/build-base-image.sh --check-mesa-overlay /etnaviv
  if [ -f /etnaviv/usr/share/mzd/mesa-profile.txt ] && [ ! -L /etnaviv/usr/share/mzd/mesa-profile.txt ]; then
    mkdir -p "$STAGE/usr/share/mzd"
    cp -f /etnaviv/usr/share/mzd/mesa-profile.txt "$STAGE/usr/share/mzd/mesa-profile.txt"
  elif [ -f /etnaviv/usr/share/greenlight/mesa-profile.txt ] && [ ! -L /etnaviv/usr/share/greenlight/mesa-profile.txt ]; then
    mkdir -p "$STAGE/usr/share/mzd"
    cp -f /etnaviv/usr/share/greenlight/mesa-profile.txt "$STAGE/usr/share/mzd/mesa-profile.txt"
  fi
  if [ -d /etnaviv/usr/share/drirc.d ]; then
    mkdir -p "$STAGE/usr/share/drirc.d"
    cp -a /etnaviv/usr/share/drirc.d/. "$STAGE/usr/share/drirc.d/"
  fi

  # Stage libstdc++.so.6 + glibc compat stubs into single-stage initramfs so Mesa loads at T=0!
  # Under Trixie profile, prefer $ROOT armhf libs BEFORE /preview so stale Bookworm libstdc++ never shadows GCC 14!
  if [ "${GREENLIGHT_SYSROOT_PROFILE:-bookworm}" = "trixie" ]; then
    LIB_SEARCH_ORDER=("$ROOT/usr/lib/arm-linux-gnueabihf" "$ROOT/lib/arm-linux-gnueabihf" "/preview")
  else
    LIB_SEARCH_ORDER=("/preview" "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf")
  fi
  for lib in libstdc++.so.6 libdl.so.2 libpthread.so.0 librt.so.1; do
    for d in "${LIB_SEARCH_ORDER[@]}"; do
      if [ -e "$d/$lib" ]; then
        cp -L "$d/$lib" "$STAGE/lib/arm-linux-gnueabihf/$lib"
        chmod 755 "$STAGE/lib/arm-linux-gnueabihf/$lib"
        break
      fi
    done
  done

  # Fail-closed T=0 runtime library + ELF VERNEED symbol-version closure gate:
  if [ ! -f "$STAGE/lib/arm-linux-gnueabihf/libstdc++.so.6" ] || \
     ! strings "$STAGE/lib/arm-linux-gnueabihf/libstdc++.so.6" | grep -Fx "GLIBCXX_3.4.29" >/dev/null; then
    echo "ERROR: Missing libstdc++.so.6 with GLIBCXX_3.4.29+ in single-stage initramfs!" >&2
    exit 1
  fi
  echo "Staged lean Mesa etnaviv+kmsro GLES2 userspace (layout=$MESA_LAYOUT, profile=${GREENLIGHT_SYSROOT_PROFILE:-bookworm})"
fi

# Opt-in Post-1.0 (#4) STA/OTA tools: stage directly into RAM initramfs ($STAGE) before the
# DT_NEEDED/VERNEED closure pass so ACC-OFF USB rail drops never SIGBUS demand-paged files!
if [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ]; then
  for sta_bin in usr/sbin/wpa_supplicant usr/bin/curl usr/bin/greenlight-sync usr/bin/greenlight-mazda-atod; do
    if [ ! -f "$OVL/$sta_bin" ] || [ -L "$OVL/$sta_bin" ]; then
      echo "ERROR: --with-postdrive-sta missing required binary $sta_bin in userspace stage!" >&2
      exit 1
    fi
    cp -f "$OVL/$sta_bin" "$STAGE/$sta_bin"
    chmod 755 "$STAGE/$sta_bin"
  done
  if [ -f "$OVL/usr/sbin/udhcpc" ] && [ ! -L "$OVL/usr/sbin/udhcpc" ]; then
    cp -f "$OVL/usr/sbin/udhcpc" "$STAGE/usr/sbin/udhcpc"
    chmod 755 "$STAGE/usr/sbin/udhcpc"
  fi
  sta_xt_bins=0
  for xt_bin in usr/sbin/xtables-nft-multi usr/sbin/xtables-legacy-multi usr/sbin/iptables; do
    if [ -f "$OVL/$xt_bin" ] && [ ! -L "$OVL/$xt_bin" ]; then
      cp -f "$OVL/$xt_bin" "$STAGE/$xt_bin"
      chmod 755 "$STAGE/$xt_bin"
      sta_xt_bins=$((sta_xt_bins + 1))
    fi
  done
  if [ "$sta_xt_bins" -eq 0 ]; then
    echo "ERROR: --with-postdrive-sta missing iptables/xtables binary in userspace stage!" >&2
    exit 1
  fi
  for xt_link in iptables iptables-nft iptables-legacy; do
    if [ -L "$OVL/usr/sbin/$xt_link" ]; then
      cp -a "$OVL/usr/sbin/$xt_link" "$STAGE/usr/sbin/$xt_link"
    fi
  done
  mkdir -p "$STAGE/usr/lib/arm-linux-gnueabihf/xtables"
  sta_xt_mods=0
  for xt_so in "$OVL"/usr/lib/arm-linux-gnueabihf/xtables/libxt_*.so "$OVL"/usr/lib/arm-linux-gnueabihf/xtables/libipt_*.so; do
    if [ -f "$xt_so" ] && [ ! -L "$xt_so" ]; then
      cp -f "$xt_so" "$STAGE/usr/lib/arm-linux-gnueabihf/xtables/"
      chmod 755 "$STAGE/usr/lib/arm-linux-gnueabihf/xtables/$(basename "$xt_so")"
      sta_xt_mods=$((sta_xt_mods + 1))
    fi
  done
  if [ "$sta_xt_mods" -eq 0 ]; then
    echo "ERROR: --with-postdrive-sta missing xtables match plugins in userspace stage!" >&2
    exit 1
  fi
  if [ ! -s "$OVL/etc/ssl/certs/ca-certificates.crt" ] || [ -L "$OVL/etc/ssl/certs/ca-certificates.crt" ]; then
    echo "ERROR: --with-postdrive-sta missing regular etc/ssl/certs/ca-certificates.crt!" >&2
    exit 1
  fi
  mkdir -p "$STAGE/etc/ssl/certs" "$STAGE/usr/share/udhcpc"
  cp -f "$OVL/etc/ssl/certs/ca-certificates.crt" "$STAGE/etc/ssl/certs/ca-certificates.crt"
  chmod 644 "$STAGE/etc/ssl/certs/ca-certificates.crt"
  if [ ! -f "$OVL/usr/share/udhcpc/default.script" ] || [ -L "$OVL/usr/share/udhcpc/default.script" ]; then
    echo "ERROR: --with-postdrive-sta missing regular usr/share/udhcpc/default.script!" >&2
    exit 1
  fi
  cp -f "$OVL/usr/share/udhcpc/default.script" "$STAGE/usr/share/udhcpc/default.script"
  chmod 755 "$STAGE/usr/share/udhcpc/default.script"
  echo "Staged opt-in #4 Post-Drive STA/OTA tools directly into RAM initramfs (xt_bins=$sta_xt_bins, xt_mods=$sta_xt_mods)"
fi

