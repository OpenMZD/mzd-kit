#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Step 2A (Container): Stage ARMv7 userspace overlay ($OVL) from sysroot & slim-radio.

# --- A. Intermediate ARMv7 userspace staging ($OVL -> copied into single-stage RAM initramfs) ---
OVL=/tmp/ovl-stage
rm -rf "$OVL"
mkdir -p "$OVL"/{usr/bin,usr/sbin,usr/libexec/bluetooth,usr/share,lib/arm-linux-gnueabihf,usr/lib/arm-linux-gnueabihf,etc/dbus-1/system.d}

for b in usr/bin/amixer usr/bin/aplay usr/bin/bluetoothctl \
         usr/bin/media-ctl usr/bin/v4l2-ctl usr/bin/dbus-daemon usr/bin/iw \
         usr/sbin/hostapd usr/sbin/wpa_supplicant usr/libexec/bluetooth/bluetoothd; do
  [ -f "$ROOT/$b" ] && cp -L "$ROOT/$b" "$OVL/$b" && chmod 755 "$OVL/$b"
done

# Overlay slim cross-built dbus-daemon, libdbus-1, bluetoothd, and CONFIG_TLS=internal hostapd (#50)
# so the RAM initramfs never pulls libsystemd/libgcrypt/libzstd/liblz4/libdw/libnl-route!
if [ "${INCLUDE_SLIM_RADIO:-1}" = "1" ]; then
  for sb in usr/bin/dbus-daemon usr/libexec/bluetooth/bluetoothd usr/sbin/hostapd lib/arm-linux-gnueabihf/libdbus-1.so.3; do
    if [ ! -f "/slim-radio/$sb" ]; then
      echo "ERROR: INCLUDE_SLIM_RADIO=1 but /slim-radio/$sb is missing!" >&2
      exit 1
    fi
    cp -f "/slim-radio/$sb" "$OVL/$sb"
    chmod 755 "$OVL/$sb"
  done
  echo "Applied slim radio/dbus overlay to sysroot stage (zero systemd/gcrypt/dw/OpenSSL in dbus/bluez/hostapd)"
fi

# Optional Post-1.0 (#4) STA Firewall + HTTPS OTA userspace staging (strictly opt-in; default OFF!)
# Uses jailed sysroot symlink resolution in Python so absolute symlinks inside $ROOT
# (e.g. Debian /etc/alternatives/iptables -> /usr/sbin/iptables-nft) NEVER escape to the host OS!
if [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ]; then
  python3 - "$OVL" "$ROOT" << "STA_PYEOF"
import os, shutil, sys

stage, root = sys.argv[1], sys.argv[2]
root_real = os.path.realpath(root)

def resolve_jailed(rel_path):
    cur = os.path.normpath(os.path.join(root_real, rel_path.lstrip("/")))
    for _ in range(16):
        if not (cur == root_real or cur.startswith(root_real + os.sep)):
            return None
        if not os.path.islink(cur):
            real_cur = os.path.realpath(cur)
            if (real_cur == root_real or real_cur.startswith(root_real + os.sep)) and os.path.isfile(real_cur):
                return real_cur
            return None
        target = os.readlink(cur)
        if os.path.isabs(target):
            cur = os.path.normpath(os.path.join(root_real, target.lstrip("/")))
        else:
            cur = os.path.normpath(os.path.join(os.path.dirname(cur), target))
    return None

def stage_file(rel_src, rel_dst, mode):
    resolved = resolve_jailed(rel_src)
    if not resolved:
        return False
    dst = os.path.join(stage, rel_dst.lstrip("/"))
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    if os.path.lexists(dst):
        os.unlink(dst)
    shutil.copy2(resolved, dst)
    os.chmod(dst, mode)
    return True

# 1. Required wpa_supplicant, curl, iw, & hostapd binaries
if not stage_file("usr/sbin/wpa_supplicant", "usr/sbin/wpa_supplicant", 0o755):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/sbin/wpa_supplicant in {root}")
if not stage_file("usr/bin/curl", "usr/bin/curl", 0o755):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/bin/curl in {root}")
if not (stage_file("usr/bin/iw", "usr/bin/iw", 0o755) or stage_file("usr/sbin/iw", "usr/bin/iw", 0o755)):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/bin/iw (or usr/sbin/iw) in {root}")
if not stage_file("usr/sbin/hostapd", "usr/sbin/hostapd", 0o755):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires usr/sbin/hostapd in {root}")

# 2. iptables / xtables multi-call binaries (strictly jailed to ARMv7 sysroot)
have_nft = stage_file("usr/sbin/xtables-nft-multi", "usr/sbin/xtables-nft-multi", 0o755)
have_leg = stage_file("usr/sbin/xtables-legacy-multi", "usr/sbin/xtables-legacy-multi", 0o755)
sbin_dir = os.path.join(stage, "usr/sbin")
os.makedirs(sbin_dir, exist_ok=True)
if have_nft:
    for link_name in ("iptables-nft",):
        lp = os.path.join(sbin_dir, link_name)
        if os.path.lexists(lp): os.unlink(lp)
        os.symlink("xtables-nft-multi", lp)
if have_leg:
    for link_name in ("iptables-legacy",):
        lp = os.path.join(sbin_dir, link_name)
        if os.path.lexists(lp): os.unlink(lp)
        os.symlink("xtables-legacy-multi", lp)
ipt_link = os.path.join(sbin_dir, "iptables")
if have_nft or have_leg:
    if os.path.lexists(ipt_link): os.unlink(ipt_link)
    os.symlink("xtables-nft-multi" if have_nft else "xtables-legacy-multi", ipt_link)
elif not (stage_file("usr/sbin/iptables", "usr/sbin/iptables", 0o755) or stage_file("sbin/iptables", "usr/sbin/iptables", 0o755)):
    raise SystemExit(f"ERROR: --with-postdrive-sta requires iptables/xtables binaries in {root}")

# 3. xtables match plugins (conntrack, state, udp, tcp, standard, etc.)
xt_dst_dir = os.path.join(stage, "usr/lib/arm-linux-gnueabihf/xtables")
os.makedirs(xt_dst_dir, exist_ok=True)
seen_xt = set()
for xt_rel_dir in ("usr/lib/arm-linux-gnueabihf/xtables", "lib/arm-linux-gnueabihf/xtables"):
    xt_src_dir = os.path.join(root_real, xt_rel_dir)
    if not os.path.isdir(xt_src_dir):
        continue
    for fname in sorted(os.listdir(xt_src_dir)):
        if fname in seen_xt:
            continue
        if (fname.startswith("libxt_") or fname.startswith("libipt_")) and fname.endswith(".so"):
            if stage_file(os.path.join(xt_rel_dir, fname), os.path.join("usr/lib/arm-linux-gnueabihf/xtables", fname), 0o755):
                seen_xt.add(fname)
if not seen_xt:
    raise SystemExit(f"ERROR: --with-postdrive-sta requires xtables match plugins (libxt_*.so/libipt_*.so) in {root}")

# 4. /etc/ssl/certs/ca-certificates.crt staged as a non-empty regular file (O_NOFOLLOW compatible)
ca_resolved = resolve_jailed("etc/ssl/certs/ca-certificates.crt")
if not ca_resolved or os.path.getsize(ca_resolved) == 0:
    raise SystemExit(f"ERROR: --with-postdrive-sta requires non-empty etc/ssl/certs/ca-certificates.crt in {root}")
stage_file("etc/ssl/certs/ca-certificates.crt", "etc/ssl/certs/ca-certificates.crt", 0o644)

# 5. Optional fallback standalone ARMv7 udhcpc binary (if initramfs busybox omits udhcpc applet)
have_sysroot_udhcpc = False
for udh_rel in ("usr/sbin/udhcpc", "sbin/udhcpc", "usr/bin/udhcpc", "bin/udhcpc"):
    if stage_file(udh_rel, "usr/sbin/udhcpc", 0o755):
        have_sysroot_udhcpc = True
        break

print(f"Staged opt-in #4 Post-Drive STA/OTA tools (nft={have_nft} legacy={have_leg} xtables_plugins={len(seen_xt)} sysroot_udhcpc={have_sysroot_udhcpc})")
STA_PYEOF

  mkdir -p "$OVL/usr/share/udhcpc"
  cat > "$OVL/usr/share/udhcpc/default.script" << "UDHCPC_SCRIPT_EOF"
#!/bin/sh
# Minimal hardened POSIX BusyBox udhcpc hook for Greenlight OS post-drive STA (#4).
set -u
[ -n "${1:-}" ] && [ -n "${interface:-}" ] || exit 0
case "$interface" in
  *[!A-Za-z0-9_.-]*) exit 1 ;;
esac

case "$1" in
  deconfig)
    del_i=0
    while [ "$del_i" -lt 8 ] && ip -4 route del default dev "$interface" 2>/dev/null; do
      del_i=$((del_i + 1))
    done
    ip -4 addr flush dev "$interface" 2>/dev/null || true
    ip link set dev "$interface" up 2>/dev/null || true
    ;;
  bound|renew)
    [ -n "${ip:-}" ] || exit 1
    case "$ip" in
      *[!0-9.]*) exit 1 ;;
    esac
    ip -4 addr flush dev "$interface" 2>/dev/null || true
    cidr="${mask:-}"
    case "$cidr" in
      *[!0-9]*) cidr="" ;;
    esac
    bcast_val="${broadcast:-}"
    case "$bcast_val" in
      *[!0-9.]*) bcast_val="" ;;
    esac
    if [ -n "$cidr" ]; then
      if [ -n "$bcast_val" ]; then
        ip -4 addr add "${ip}/${cidr}" broadcast "$bcast_val" dev "$interface"
      else
        ip -4 addr add "${ip}/${cidr}" dev "$interface"
      fi
    elif [ -n "${subnet:-}" ]; then
      case "$subnet" in
        *[!0-9.]*) exit 1 ;;
      esac
      if [ -n "$bcast_val" ]; then
        ifconfig "$interface" "$ip" netmask "$subnet" broadcast "$bcast_val" up
      else
        ifconfig "$interface" "$ip" netmask "$subnet" up
      fi
    else
      ip -4 addr add "${ip}/24" dev "$interface"
    fi
    if [ -n "${router:-}" ]; then
      del_i=0
      while [ "$del_i" -lt 8 ] && ip -4 route del default dev "$interface" 2>/dev/null; do
        del_i=$((del_i + 1))
      done
      for r in $router; do
        case "$r" in
          *[!0-9.]*) continue ;;
        esac
        if ip -4 route add default via "$r" dev "$interface" 2>/dev/null; then
          break
        fi
      done
    fi
    if [ -n "${dns:-}" ]; then
      tmp_rc="/etc/resolv.conf.udhcpc.$$"
      : > "$tmp_rc"
      cnt=0
      for ns in $dns; do
        case "$ns" in
          *[!0-9.]*) continue ;;
        esac
        printf "nameserver %s\n" "$ns" >> "$tmp_rc"
        cnt=$((cnt + 1))
        [ "$cnt" -ge 3 ] && break
      done
      if [ "$cnt" -gt 0 ]; then
        chmod 644 "$tmp_rc" 2>/dev/null || true
        mv -f "$tmp_rc" /etc/resolv.conf
      else
        rm -f "$tmp_rc"
      fi
    fi
    ;;
esac
exit 0
UDHCPC_SCRIPT_EOF
  chmod 755 "$OVL/usr/share/udhcpc/default.script"

  for post_bin in greenlight-sync greenlight-mazda-atod; do
    cp -f "/preview/$post_bin" "$OVL/usr/bin/$post_bin"
    chmod 755 "$OVL/usr/bin/$post_bin"
  done
fi
ln -sf ../libexec/bluetooth/bluetoothd "$OVL/usr/sbin/bluetoothd"
LD_LINUX=""
for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
  if [ -e "$d/ld-linux-armhf.so.3" ]; then
    LD_LINUX="$d/ld-linux-armhf.so.3"
    break
  fi
done
if [ -z "$LD_LINUX" ]; then
  echo "ERROR: Missing ld-linux-armhf.so.3 in $ROOT" >&2
  exit 1
fi
cp -L "$LD_LINUX" "$OVL/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
chmod 755 "$OVL/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
ln -sf arm-linux-gnueabihf/ld-linux-armhf.so.3 "$OVL/lib/ld-linux-armhf.so.3"

if [ "${GREENLIGHT_SYSROOT_PROFILE:-bookworm}" = "trixie" ]; then
  [ "${GREENLIGHT_ENABLE_OPENH264:-0}" = "1" ] && [ -f "/preview/libopenh264.so.7" ] && cp -f "/preview/libopenh264.so.7" "$OVL/lib/arm-linux-gnueabihf/libopenh264.so.7" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/libopenh264.so.7"
  for lib in libstdc++.so.6 libssl.so.3; do
    for d in "$ROOT/usr/lib/arm-linux-gnueabihf" "$ROOT/lib/arm-linux-gnueabihf" "/preview"; do
      if [ -e "$d/$lib" ]; then
        cp -L "$d/$lib" "$OVL/lib/arm-linux-gnueabihf/$lib" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/$lib"
        break
      fi
    done
  done
  [ -f "$ROOT/etc/greenlight-sysroot-profile" ] && mkdir -p "$OVL/etc" && cp -f "$ROOT/etc/greenlight-sysroot-profile" "$OVL/etc/greenlight-sysroot-profile"
else
  ovl_libs=(libstdc++.so.6 libssl.so.3)
  [ "${GREENLIGHT_ENABLE_OPENH264:-0}" = "1" ] && ovl_libs+=(libopenh264.so.7)
  for lib in "${ovl_libs[@]}"; do
    [ -f "/preview/$lib" ] && cp -f "/preview/$lib" "$OVL/lib/arm-linux-gnueabihf/$lib" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/$lib"
  done
fi
for tool in mzd-persist mzd-vpu mzd-cam mzdctl mzd-check; do
  [ -f "/preview/$tool" ] && cp -f "/preview/$tool" "$OVL/usr/bin/$tool" && chmod 755 "$OVL/usr/bin/$tool"
done
[ -f "$OVL/usr/bin/aplay" ] && ln -sf aplay "$OVL/usr/bin/arecord"
if [ -f /preview/mzd-carrier ]; then
  cp -f /preview/mzd-carrier "$OVL/usr/bin/mzd-carrier" && chmod 755 "$OVL/usr/bin/mzd-carrier"
fi

for extra in libnss_files.so.2 libnss_dns.so.2; do
  for d in "$ROOT/lib/arm-linux-gnueabihf" "$ROOT/usr/lib/arm-linux-gnueabihf"; do
    if [ -e "$d/$extra" ]; then
      cp -L "$d/$extra" "$OVL/lib/arm-linux-gnueabihf/$extra" && chmod 755 "$OVL/lib/arm-linux-gnueabihf/$extra"
      break
    fi
  done
done

python3 - "$OVL" "$ROOT" "${GREENLIGHT_SYSROOT_PROFILE:-bookworm}" << "PYEOF"
import os, re, shutil, subprocess, sys
stage, root, profile = sys.argv[1], sys.argv[2], sys.argv[3]
root_real = os.path.realpath(root)
search_dirs = [os.path.join(root, "lib/arm-linux-gnueabihf"), os.path.join(root, "usr/lib/arm-linux-gnueabihf")]
bins = []
for rel_dir in ("usr/bin", "usr/sbin", "usr/libexec/bluetooth", "usr/lib/arm-linux-gnueabihf/xtables"):
    d = os.path.join(stage, rel_dir)
    if not os.path.isdir(d):
        continue
    for name in sorted(os.listdir(d)):
        p = os.path.join(d, name)
        if os.path.isfile(p) and not os.path.islink(p):
            bins.append(p)
def resolve_in_root(path):
    cur = path
    for _ in range(16):
        if not os.path.islink(cur):
            real_cur = os.path.realpath(cur)
            if real_cur == root_real or real_cur.startswith(root_real + os.sep):
                return cur if os.path.isfile(cur) else None
            return None
        target = os.readlink(cur)
        if os.path.isabs(target):
            cur = os.path.normpath(os.path.join(root, target.lstrip("/")))
        else:
            cur = os.path.normpath(os.path.join(os.path.dirname(cur), target))
    return None
def needed(path):
    try:
        out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", path], text=True, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError:
        return []
    return [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]
stage_lib_dir = os.path.join(stage, "lib/arm-linux-gnueabihf")
prestaged = [os.path.join(stage_lib_dir, f) for f in sorted(os.listdir(stage_lib_dir)) if os.path.isfile(os.path.join(stage_lib_dir, f))]
queue, copied = list(bins) + prestaged, set(os.path.basename(p) for p in prestaged)
while queue:
    cur = queue.pop()
    for lib in needed(cur):
        if lib in copied or lib.startswith("ld-linux"): continue
        dst = os.path.join(stage_lib_dir, lib)
        if os.path.exists(dst):
            copied.add(lib)
            queue.append(dst)
            continue
        found = None
        for d in search_dirs:
            cand = os.path.join(d, lib)
            if os.path.exists(cand) or os.path.islink(cand):
                found = resolve_in_root(cand)
                if found:
                    break
        if not found: continue
        shutil.copy2(found, dst)
        os.chmod(dst, 0o755)
        copied.add(lib)
        queue.append(dst)
if profile == "trixie":
    def get_verdef(path):
        out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True, stderr=subprocess.DEVNULL)
        in_def, defs = False, set()
        for line in out.splitlines():
            if "Version definition section" in line: in_def = True; continue
            if "Version needs section" in line or "Version symbols section" in line: in_def = False; continue
            if in_def:
                m = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
                if m: defs.add(m.group(1))
        return defs
    verdef_cache, miss_libs, miss_vers = {}, [], []
    all_elfs = list(bins) + [os.path.join(stage_lib_dir, f) for f in sorted(os.listdir(stage_lib_dir)) if os.path.isfile(os.path.join(stage_lib_dir, f))]
    for elf in all_elfs:
        for lib in needed(elf):
            if lib.startswith("ld-linux"): continue
            if not os.path.exists(os.path.join(stage_lib_dir, lib)):
                miss_libs.append(f"{lib}(by {os.path.basename(elf)})")
        out_v = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", elf], text=True, stderr=subprocess.DEVNULL)
        in_need, cur_file = False, None
        for line in out_v.splitlines():
            if "Version needs section" in line: in_need = True; continue
            if "Version definition section" in line or "Version symbols section" in line: in_need = False; continue
            if not in_need: continue
            fm = re.search(r"File:\s+(\S+)", line)
            if fm: cur_file = fm.group(1); continue
            nm = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
            if nm and cur_file:
                lp = os.path.join(stage_lib_dir, cur_file)
                if os.path.isfile(lp):
                    if cur_file not in verdef_cache:
                        verdef_cache[cur_file] = get_verdef(lp)
                    if nm.group(1) not in verdef_cache[cur_file]:
                        miss_vers.append(f"{cur_file}:{nm.group(1)}(by {os.path.basename(elf)})")
    if miss_libs:
        raise SystemExit("ERROR: Unresolved DT_NEEDED in Trixie userspace stage: " + " ".join(sorted(set(miss_libs))))
    if miss_vers:
        raise SystemExit("ERROR: Unresolved VERNEED in Trixie userspace stage: " + " ".join(sorted(set(miss_vers))))
print(f"Offline sysroot bins={len(bins)} libs={len(copied)} profile={profile}")
PYEOF

cp -a "$ROOT/usr/share/alsa" "$OVL/usr/share/" 2>/dev/null || true
cp -a "$ROOT/usr/share/dbus-1" "$OVL/usr/share/" 2>/dev/null || true
cp -a "$ROOT/etc/dbus-1" "$OVL/etc/" 2>/dev/null || true
printf "schema=1\nimage_tag=%s\n" "$IMAGE_TAG" > "$OVL/etc/mzd-sysroot"
chmod -R a+rX "$OVL/usr/share" "$OVL/etc/dbus-1" "$OVL/etc/mzd-sysroot"

