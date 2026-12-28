#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Step 2C-2 (Container): Compiled DTB safety contract gate, footprint treemap & chown.

# Verify zero-copy 0x38000000 capability flag and Stage-1 RAM vault reservation exist in compiled DTB
if ! fdtget -p "$COMPILED_DTB" /chosen 2>/dev/null | grep -Fx "greenlight,inplace-zreladdr" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /chosen/greenlight,inplace-zreladdr missing from compiled DTB!" >&2
  exit 1
fi
vault_reg=$(fdtget -t x "$COMPILED_DTB" /reserved-memory/greenlight-vault@37ff2000 reg 2>/dev/null || echo "<missing>")
if [ "$vault_reg" != "37ff2000 2000" ] || ! fdtget -p "$COMPILED_DTB" /reserved-memory/greenlight-vault@37ff2000 2>/dev/null | grep -Fx "no-map" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /reserved-memory/greenlight-vault@37ff2000 reg=\"$vault_reg\" or missing no-map!" >&2
  exit 1
fi
# Verify cold-boot TI WL1285Q serdev BT node & 32.768 kHz CKO1->CKIL SLOW_CLK assignment (#41 P0-1)
bt_compat=$(fdtget -t s "$COMPILED_DTB" /soc/bus@2100000/serial@21f0000/bluetooth compatible 2>/dev/null || echo "<missing>")
bt_speed=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2100000/serial@21f0000/bluetooth max-speed 2>/dev/null || echo "<missing>")
if [ "$bt_compat" != "ti,wl1285-st" ] || [ "$bt_speed" != "3000000" ]; then
  echo "DTB_CONTRACT_VIOLATION: uart4/bluetooth compatible=\"$bt_compat\" max-speed=\"$bt_speed\" (expected ti,wl1285-st / 3000000)!" >&2
  exit 1
fi
if fdtget -p "$COMPILED_DTB" /soc/bus@2100000/serial@21f0000/bluetooth 2>/dev/null | grep -Fx "clock-names" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: uart4/bluetooth must NOT bind ext_clock (shared with WL1285Q Wi-Fi SLOW_CLK)!" >&2
  exit 1
fi
ccm_clks=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2000000/clock-controller@20c4000 assigned-clocks 2>/dev/null || echo "<missing>")
ccm_parents=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2000000/clock-controller@20c4000 assigned-clock-parents 2>/dev/null || echo "<missing>")
ccm_rates=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2000000/clock-controller@20c4000 assigned-clock-rates 2>/dev/null || echo "<missing>")
case " $ccm_clks " in
  *" 57 "*" 201 "*" 198 "*" 200 "*) ;;
  *) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clocks=\"$ccm_clks\" missing CKO1_SEL(57), CKO(201), CKO2_SEL(198) & CKO2(200)!" >&2; exit 1 ;;
esac
case " $ccm_parents " in
  *" 1 "*" 169 "*" 3 "*) ;;
  *) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clock-parents=\"$ccm_parents\" missing CKIL(1), CKO1(169) & OSC(3)!" >&2; exit 1 ;;
esac
case " $ccm_parents " in
  *" 200 "*) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clock-parents=\"$ccm_parents\" must NEVER reparent CKO to CKO2(200)!" >&2; exit 1 ;;
esac
case " $ccm_rates " in
  *" 12000000 "*) ;;
  *) echo "DTB_CONTRACT_VIOLATION: CCM assigned-clock-rates=\"$ccm_rates\" missing CKO2 12000000 Hz!" >&2; exit 1 ;;
esac
if ! fdtget -p "$COMPILED_DTB" /sound/simple-audio-card,codec 2>/dev/null | grep -Fx "clocks" >/dev/null \
  || ! fdtget -p "$COMPILED_DTB" /sound/simple-audio-card,codec 2>/dev/null | grep -Fx "system-clock-fixed" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /sound/simple-audio-card,codec missing clocks (CKO2) or system-clock-fixed!" >&2
  exit 1
fi
# Verify Direct-IBC cold-peripheral bring-up nodes (#46): USB VBUS pinctrl+boot-on,
# MAX9259 LVDS PWDNB owned strictly by /lvds-panel (NO boot-on/always-on so early boot & warm
# restarts stay pitch black until drmModeSetCrtc() locks valid pixel clocks), and AIC310x reset.
for reg_node in /regulator-usb-h1-vbus /regulator-usb-otg-vbus; do
  if ! fdtget -p "$COMPILED_DTB" "$reg_node" 2>/dev/null | grep -Fx "pinctrl-0" >/dev/null \
    || ! fdtget -p "$COMPILED_DTB" "$reg_node" 2>/dev/null | grep -Fx "regulator-boot-on" >/dev/null; then
    echo "DTB_CONTRACT_VIOLATION: $reg_node missing pinctrl-0 or regulator-boot-on!" >&2
    exit 1
  fi
done
if ! fdtget -p "$COMPILED_DTB" /regulator-lvds-ser 2>/dev/null | grep -Fx "pinctrl-0" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /regulator-lvds-ser missing pinctrl-0!" >&2
  exit 1
fi
if fdtget -p "$COMPILED_DTB" /regulator-lvds-ser 2>/dev/null | grep -Eq "^(regulator-boot-on|regulator-always-on)$"; then
  echo "DTB_CONTRACT_VIOLATION: /regulator-lvds-ser MUST NOT set regulator-boot-on or regulator-always-on (panel_lvds owns PWDNB for zero restart static)!" >&2
  exit 1
fi
if ! fdtget -p "$COMPILED_DTB" /lvds-panel 2>/dev/null | grep -Fx "power-supply" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: /lvds-panel missing power-supply = <&reg_lvds_ser>!" >&2
  exit 1
fi
if ! fdtget -p "$COMPILED_DTB" /soc/bus@2100000/i2c@21a0000/codec@18 2>/dev/null | grep -Fx "reset-gpios" >/dev/null \
  || ! fdtget -p "$COMPILED_DTB" /soc/bus@2100000/i2c@21a0000/codec@18 2>/dev/null | grep -Fx "pinctrl-0" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: codec@18 missing reset-gpios or pinctrl-0!" >&2
  exit 1
fi
if ! fdtget -p "$COMPILED_DTB" /soc/bus@2000000/gpio@20b0000/lvds-ms-hog 2>/dev/null | grep -Fx "gpio-hog" >/dev/null \
  || ! fdtget -p "$COMPILED_DTB" /soc/bus@2000000/gpio@20b0000/lvds-ms-hog 2>/dev/null | grep -Fx "output-low" >/dev/null; then
  echo "DTB_CONTRACT_VIOLATION: gpio6/lvds-ms-hog missing gpio-hog or output-low!" >&2
  exit 1
fi
if fdtget -l "$COMPILED_DTB" /soc/bus@2000000/gpio@20a8000 2>/dev/null | grep -q .; then
  echo "DTB_CONTRACT_VIOLATION: gpio4 must NOT hog DI_ACC_SENSE (gpio106) — /init configures direction=in via sysfs so prewake.rs never hits -EBUSY!" >&2
  exit 1
fi
cp -f /build/linux/arch/arm/boot/zImage "/preview/${ZIMG_PREFIX}"
cp -f "$COMPILED_DTB" "/preview/${DTB_BASENAME}"

# Apply explicit opt-in bench/extra kernel bootargs strictly onto the built output DTB (never tracked DTS).
OUT_DTB="/preview/${DTB_BASENAME}"
BASE_BOOTARGS=$(fdtget -t s "$OUT_DTB" /chosen bootargs)
NEW_BOOTARGS="$BASE_BOOTARGS"
if [ "${GREENLIGHT_BENCH_MODE:-0}" = "1" ]; then
  NEW_BOOTARGS="${NEW_BOOTARGS} greenlight.bench=1 greenlight.telnet=1"
  [ -n "${GREENLIGHT_BENCH_ETH0_IP:-}" ] && NEW_BOOTARGS="${NEW_BOOTARGS} greenlight.bench_ip=${GREENLIGHT_BENCH_ETH0_IP}"
  [ -n "${GREENLIGHT_BENCH_ETH0_GW:-}" ] && NEW_BOOTARGS="${NEW_BOOTARGS} greenlight.bench_gw=${GREENLIGHT_BENCH_ETH0_GW}"
fi
if [ -n "${GREENLIGHT_CMDLINE_EXTRA:-}" ]; then
  NEW_BOOTARGS="${NEW_BOOTARGS} ${GREENLIGHT_CMDLINE_EXTRA}"
fi
if [ "$NEW_BOOTARGS" != "$BASE_BOOTARGS" ]; then
  fdtput -t s "$OUT_DTB" /chosen bootargs "$NEW_BOOTARGS"
fi

# Fail-closed Production DTB Security Gate: default production builds MUST NEVER enable telnetd, bench HTTP/overlay, or mock GPS!
FINAL_BOOTARGS=$(fdtget -t s "$OUT_DTB" /chosen bootargs)
if [ "${GREENLIGHT_BENCH_MODE:-0}" != "1" ]; then
  for forbidden_tok in greenlight.bench=1 greenlight.bench_overlay=1 greenlight.telnet=1 greenlight.bench_gps=1; do
    case " ${FINAL_BOOTARGS} " in
      *" ${forbidden_tok} "*)
        rm -f "$OUT_DTB"
        echo "PRODUCTION_DTB_SECURITY_VIOLATION: forbidden token ${forbidden_tok} present in production DTB bootargs!" >&2
        exit 1
        ;;
    esac
  done
fi
echo "DTB /chosen/bootargs (bench=${GREENLIGHT_BENCH_MODE:-0}): ${FINAL_BOOTARGS}"

cat /build/linux/arch/arm/boot/zImage "$OUT_DTB" > "/preview/${ZIMG_PREFIX}-dtb"

ZIMAGE_DTB_SZ=$(stat -c %s "/preview/${ZIMG_PREFIX}-dtb")
if [ "$ZIMAGE_DTB_SZ" -gt 67108864 ]; then
  rm -f "/preview/${ZIMG_PREFIX}-dtb"
  echo "STAGING_CEILING_EXCEEDED: zImage+dtb is ${ZIMAGE_DTB_SZ} bytes (> 64 MiB DDR3 staging limit at 0x38000000)!" >&2
  exit 1
fi
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ] && [ "$ZIMAGE_DTB_SZ" -gt 8355840 ]; then
  rm -f "/preview/${ZIMG_PREFIX}-dtb"
  echo "SPLIT_TOOB_KERNEL_OVERLAP: fastboot type=0 zImage+dtb is ${ZIMAGE_DTB_SZ} bytes (> 0x10800000 - 0x10008000 IBC type=1 boundary)!" >&2
  exit 1
fi

BUILT_ARTIFACTS=(
  "/preview/${ZIMG_PREFIX}"
  "/preview/${ZIMG_PREFIX}-dtb"
  "/preview/${DTB_BASENAME}"
  "$INITRAMFS_OUT"
)

if [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "staged" ] || [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "both" ]; then
  JUMP_C="/gl/bsp/mazda-gen1/kexec/oc_kexec_jump.c"
  JUMP_S="/gl/bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S"
  if [ -f /kexec/oc_kexec_jump.c ] && [ -f /kexec/oc_kexec_jump_tramp.S ]; then
    JUMP_C="/kexec/oc_kexec_jump.c"
    JUMP_S="/kexec/oc_kexec_jump_tramp.S"
  fi
  arm-linux-gnueabihf-gcc -O2 -Wall -fno-PIC -fno-PIE -ffreestanding -nostdlib -march=armv7-a -marm -mfloat-abi=soft \
    -ffile-prefix-map=/gl=/mzd-kit -ffile-prefix-map=/kexec=/mzd-kit \
    -c "$JUMP_C" -o /tmp/oc_kexec_jump.o
  arm-linux-gnueabihf-gcc -march=armv7-a -marm -mfloat-abi=soft \
    -ffile-prefix-map=/gl=/mzd-kit -ffile-prefix-map=/kexec=/mzd-kit \
    -c "$JUMP_S" -o /tmp/oc_kexec_jump_tramp.o
  arm-linux-gnueabihf-ld -r /tmp/oc_kexec_jump.o /tmp/oc_kexec_jump_tramp.o -o "/preview/oc_kexec_jump-${IMAGE_TAG}.ko"
  JUMP_KO_SZ=$(stat -c %s "/preview/oc_kexec_jump-${IMAGE_TAG}.ko")
  if [ "$JUMP_KO_SZ" -gt 65536 ]; then
    rm -f "/preview/oc_kexec_jump-${IMAGE_TAG}.ko"
    echo "JUMP_MODULE_SIZE_VIOLATION: oc_kexec_jump-${IMAGE_TAG}.ko is ${JUMP_KO_SZ} bytes (expected ~5 KiB, limit 64 KiB)!" >&2
    exit 1
  fi
  BUILT_ARTIFACTS=("/preview/oc_kexec_jump-${IMAGE_TAG}.ko" "${BUILT_ARTIFACTS[@]}")
fi

if [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "embedded" ] || [ "${GREENLIGHT_KEXEC_MODE:-staged}" = "both" ]; then
  mkdir -p /host
  ln -sf "/preview/zImage-7.3.7-greenlight-${IMAGE_TAG}-dtb" /host/zImage-7.3.7-mazda-dtb
  arm-linux-gnueabihf-gcc -O2 -Wall -fno-PIC -fno-PIE -ffreestanding -nostdlib -march=armv7-a -marm -mfloat-abi=soft -c /kexec/oc_kexec.c -o /tmp/oc_kexec.o
  arm-linux-gnueabihf-gcc -march=armv7-a -marm -mfloat-abi=soft -c /kexec/oc_kexec_tramp.S -o /tmp/oc_kexec_tramp.o
  arm-linux-gnueabihf-ld -r /tmp/oc_kexec.o /tmp/oc_kexec_tramp.o -o "/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko"
  MONO_KO_SZ=$(stat -c %s "/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko")
  MAX_KO_SZ="${GREENLIGHT_KEXEC_MAX_BYTES:-12435456}"
  if [ "$MONO_KO_SZ" -gt "$MAX_KO_SZ" ]; then
    rm -f "/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko"
    echo "MODULES_VADDR_CEILING_EXCEEDED: monolithic oc_kexec_greenlight-${IMAGE_TAG}.ko is ${MONO_KO_SZ} bytes (> stock Linux 3.0.35 limit ${MAX_KO_SZ} bytes / 11.86 MiB)!" >&2
    echo "Fix: use GREENLIGHT_KEXEC_MODE=staged (default, ~5.1 KiB oc_kexec_jump.ko + DDR3 stager up to 64 MiB) or GREENLIGHT_INITRAMFS_COMPRESS=xz." >&2
    exit 1
  fi
  BUILT_ARTIFACTS=("/preview/oc_kexec_greenlight-${IMAGE_TAG}.ko" "${BUILT_ARTIFACTS[@]}")
fi

# Emit per-component size treemap (Kernel raw + Initramfs raw by subsystem + compressed zImage-dtb vs 17.0 MiB target)
python3 - "$STAGE" /build/linux/arch/arm/boot/Image /build/linux/usr/initramfs_data.o "/preview/${ZIMG_PREFIX}-dtb" << "TREEMAP_PYEOF"
import os, sys
from collections import defaultdict

stage, img_path, ir_obj, zimg_path = sys.argv[1:5]
img_sz = os.path.getsize(img_path)
ir_obj_sz = os.path.getsize(ir_obj) if os.path.exists(ir_obj) else 0
kern_raw = max(0, img_sz - ir_obj_sz)
zimg_sz = os.path.getsize(zimg_path)

buckets = defaultdict(int)
seen_inodes = set()
top_files = []
for dp, _, files in os.walk(stage):
    for fn in files:
        p = os.path.join(dp, fn)
        if os.path.islink(p) or not os.path.isfile(p):
            continue
        st = os.stat(p)
        ino = (st.st_dev, st.st_ino)
        if ino in seen_inodes:
            continue
        seen_inodes.add(ino)
        sz = st.st_size
        rel = os.path.relpath(p, stage)
        top_files.append((sz, rel))
        if rel.startswith("usr/lib/arm-linux-gnueabihf/dri/") or any(k in fn for k in ("libEGL", "libGLES", "libgbm", "libglapi", "libgallium", "libdrm", "libexpat")):
            buckets["Mesa + DRM (etnaviv)"] += sz
        elif fn == "mzdd":
            buckets["mzdd"] += sz
        elif fn in ("libcrypto.so.3", "libssl.so.3"):
            buckets["OpenSSL (crypto+ssl)"] += sz
        elif fn in ("hostapd", "iw") or fn.startswith("libnl-"):
            buckets["Wi-Fi AP (hostapd+iw+libnl)"] += sz
        elif fn in ("dbus-daemon", "bluetoothd", "btmgmt") or any(fn.startswith(k) for k in ("libdbus", "libglib", "libpcre2", "libsystemd", "libgcrypt", "libgpg-error", "libzstd", "liblz4", "libdw", "libelf", "libreadline", "libtinfo", "libcap", "liblzma")):
            buckets["BT + D-Bus (+transitive)"] += sz
        elif fn.startswith("libstdc++"):
            buckets["libstdc++"] += sz
        elif fn == "busybox":
            buckets["BusyBox"] += sz
        elif fn in ("mzd-carrier", "mzd-boot", "mzd-vpu", "mzd-cam", "mzd-persist", "mzdctl", "mzd-check"):
            buckets["mzd-kit tools + daemons"] += sz
        elif rel.startswith("lib/firmware/"):
            buckets["Firmware (WL1285/VPU/SDMA)"] += sz
        elif fn in ("amixer", "aplay", "arecord") or fn.startswith("libasound") or rel.startswith("usr/share/alsa"):
            buckets["Audio (ALSA)"] += sz
        elif fn.startswith(("libc.so", "libm.so", "ld-linux", "libgcc_s", "libnss_", "libresolv", "libpthread", "libdl", "librt")):
            buckets["glibc + runtime"] += sz
        else:
            buckets["Other"] += sz

ir_raw = sum(buckets.values())
print("=== Phase 1.5 Per-Component Footprint Breakdown ===")
print(f"  Kernel raw (Image - initramfs):   {kern_raw/1048576:6.2f} MiB")
print(f"  Initramfs raw (unique inodes):    {ir_raw/1048576:6.2f} MiB")
for name, sz in sorted(buckets.items(), key=lambda x: -x[1]):
    print(f"    - {name:28s}  {sz/1048576:6.2f} MiB ({sz/1024:7.1f} KiB)")
top_files.sort(reverse=True)
print("  Top 10 largest initramfs files:")
for sz, rel in top_files[:10]:
    print(f"    * {sz/1024:7.1f} KiB  {rel}")
print(f"  FINAL zImage-dtb (compressed):    {zimg_sz/1048576:6.2f} MiB  (delta vs 17.30 MiB target: {(zimg_sz - 17.30*1048576)/1048576:+.2f} MiB; vs 17.808 MiB safe IBC /dev/ffx00 cap: {(zimg_sz - 17.808*1048576)/1048576:+.2f} MiB)")
TREEMAP_PYEOF

ls -lh "${BUILT_ARTIFACTS[@]}"
if [ -n "${HOST_UID:-}" ] && [ -n "${HOST_GID:-}" ]; then
  chown -R "${HOST_UID}:${HOST_GID}" /preview 2>/dev/null || true
fi
