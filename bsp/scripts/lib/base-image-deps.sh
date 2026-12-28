#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Build Preflight Dependency & Board Manifest Checker (`check_deps`).

check_deps() {
  local missing=0
  local ok_count=0

  report_ok()   { printf '  [OK]      %s\n' "$1"; ok_count=$((ok_count + 1)); }
  report_miss() { printf '  [MISSING] %s\n' "$1"; missing=$((missing + 1)); }

  echo "=== Greenlight OS Build Preflight (--check-deps) ==="
  echo "  REPO_DIR               = $REPO_DIR"
  echo "  GREENLIGHT_SYSROOT_DIR = $GREENLIGHT_SYSROOT_DIR"
  echo "  GREENLIGHT_KEXEC_DIR   = $GREENLIGHT_KEXEC_DIR"
  echo "  GREENLIGHT_OUT_DIR     = $GREENLIGHT_OUT_DIR"
  echo "  GREENLIGHT_BLOBS_DIR   = ${GREENLIGHT_BLOBS_DIR:-<unset; checking GREENLIGHT_OUT_DIR>}"
  echo "  GREENLIGHT_IMAGE_TAG   = $IMAGE_TAG"
  echo "  GREENLIGHT_KEXEC_MODE  = $GREENLIGHT_KEXEC_MODE"
  echo "  GREENLIGHT_INITRAMFS_COMPRESS = $GREENLIGHT_INITRAMFS_COMPRESS"
  echo "  GREENLIGHT_KEXEC_MAX_BYTES    = $GREENLIGHT_KEXEC_MAX_BYTES"
  echo "  GREENLIGHT_BENCH_MODE         = $GREENLIGHT_BENCH_MODE"
  echo "  GREENLIGHT_FASTBOOT_PROFILE   = $GREENLIGHT_FASTBOOT_PROFILE"
  echo "  GREENLIGHT_KERNEL_COMP        = $GREENLIGHT_KERNEL_COMP"
  echo "  GREENLIGHT_SYSROOT_PROFILE    = $GREENLIGHT_SYSROOT_PROFILE"
  echo "  MZD_CARRIER_BIN               = ${MZD_CARRIER_BIN:-<build from source>}"
  echo "  GREENLIGHT_ENABLE_OPENH264    = $GREENLIGHT_ENABLE_OPENH264"
  echo "  INCLUDE_ETNAVIV               = $INCLUDE_ETNAVIV"
  echo "  ETNAVIV_OVERLAY_DIR           = $ETNAVIV_OVERLAY_DIR"
  echo "  INCLUDE_SLIM_RADIO            = $INCLUDE_SLIM_RADIO"
  echo "  SLIM_RADIO_OVERLAY_DIR        = $SLIM_RADIO_OVERLAY_DIR"
  echo ""

  case "$GREENLIGHT_SYSROOT_PROFILE" in
    bookworm|trixie) ;;
    *) report_miss "GREENLIGHT_SYSROOT_PROFILE=$GREENLIGHT_SYSROOT_PROFILE (expected bookworm or trixie)" ;;
  esac

  case "$GREENLIGHT_BENCH_MODE" in
    0|1) ;;
    *) report_miss "GREENLIGHT_BENCH_MODE=$GREENLIGHT_BENCH_MODE (expected 0 or 1)" ;;
  esac
  case "$GREENLIGHT_FASTBOOT_PROFILE" in
    0|1) ;;
    *) report_miss "GREENLIGHT_FASTBOOT_PROFILE=$GREENLIGHT_FASTBOOT_PROFILE (expected 0 or 1)" ;;
  esac
  case "$GREENLIGHT_KERNEL_COMP" in
    lz4|gzip) ;;
    *) report_miss "GREENLIGHT_KERNEL_COMP=$GREENLIGHT_KERNEL_COMP (expected lz4 or gzip)" ;;
  esac
  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "0" ] && [ "$GREENLIGHT_KERNEL_COMP" != "lz4" ]; then
    report_miss "GREENLIGHT_KERNEL_COMP=$GREENLIGHT_KERNEL_COMP requires --fastboot-emmc-boot1 (default SD-only uses lz4)"
  fi
  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    if command -v zstd >/dev/null 2>&1; then
      report_ok "host zstd CLI: $(command -v zstd)"
    else
      report_miss "host zstd CLI (required for --fastboot-emmc-boot1 Split-TOOB .cpio.zst compression)"
    fi
  fi
  if [ -n "$GREENLIGHT_CMDLINE_EXTRA" ]; then
    case "$GREENLIGHT_CMDLINE_EXTRA" in
      *[!A-Za-z0-9._=:,/+\ -]*)
        report_miss "GREENLIGHT_CMDLINE_EXTRA contains disallowed characters"
        ;;
    esac
  fi
  for _bval in "$GREENLIGHT_BENCH_ETH0_IP" "$GREENLIGHT_BENCH_ETH0_GW"; do
    [ -n "$_bval" ] || continue
    case "$_bval" in
      *[!A-Za-z0-9._:/+-]*)
        report_miss "GREENLIGHT_BENCH_ETH0_* contains disallowed characters"
        ;;
    esac
  done
  case "$GREENLIGHT_ENABLE_OPENH264" in
    0|1) ;;
    *) report_miss "GREENLIGHT_ENABLE_OPENH264=$GREENLIGHT_ENABLE_OPENH264 (expected 0 or 1)" ;;
  esac
  case "$INCLUDE_SLIM_RADIO" in
    0|1) ;;
    *) report_miss "INCLUDE_SLIM_RADIO=$INCLUDE_SLIM_RADIO (expected 0 or 1)" ;;
  esac
  if [ -n "$MZD_CARRIER_BIN" ]; then
    if [ -f "$MZD_CARRIER_BIN" ] && [ ! -L "$MZD_CARRIER_BIN" ]; then
      if grep -aFq "BT_ADDR_OK" "$MZD_CARRIER_BIN" 2>/dev/null; then
        report_ok "mzd-carrier: $MZD_CARRIER_BIN (bt-addr verified)"
      else
        report_miss "mzd-carrier: $MZD_CARRIER_BIN lacks native bt-addr (BT_ADDR_OK marker missing; rebuild from #47+)"
      fi
    else
      report_miss "mzd-carrier: $MZD_CARRIER_BIN (must be an existing regular file)"
    fi
  fi
  if [ -n "$GREENLIGHT_MZD_BOOT_BIN" ]; then
    if [ -f "$GREENLIGHT_MZD_BOOT_BIN" ] && [ ! -L "$GREENLIGHT_MZD_BOOT_BIN" ]; then
      if python3 - "$GREENLIGHT_MZD_BOOT_BIN" << 'MZD_ELF_PYEOF'
import struct, sys
data = open(sys.argv[1], "rb").read(64)
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    sys.exit(1)
_, e_machine = struct.unpack_from("<HH", data, 16)
sys.exit(0 if e_machine == 40 else 1)
MZD_ELF_PYEOF
      then
        report_ok "mzd-boot: $GREENLIGHT_MZD_BOOT_BIN (ARM32 ELF verified)"
      else
        report_miss "mzd-boot: $GREENLIGHT_MZD_BOOT_BIN must be a 32-bit little-endian ARM ELF"
      fi
    else
      report_miss "mzd-boot: $GREENLIGHT_MZD_BOOT_BIN (must be an existing regular file)"
    fi
  fi
  if [ -n "$GREENLIGHT_OPTION_A2_BIN" ]; then
    if [ -f "$GREENLIGHT_OPTION_A2_BIN" ] && [ ! -L "$GREENLIGHT_OPTION_A2_BIN" ]; then
      if python3 - "$GREENLIGHT_OPTION_A2_BIN" << 'A2_ELF_PYEOF'
import struct, sys
data = open(sys.argv[1], "rb").read()
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    sys.exit(1)
_, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
if e_machine != 40 or e_phoff == 0 or e_phnum == 0:
    sys.exit(1)
for i in range(e_phnum):
    off = e_phoff + i * e_phentsize
    if off + 4 > len(data):
        sys.exit(1)
    p_type = struct.unpack_from("<I", data, off)[0]
    if p_type == 3:  # PT_INTERP -> dynamic ELF rejected!
        sys.exit(2)
sys.exit(0)
A2_ELF_PYEOF
      then
        report_ok "option-a2-ffx00: $GREENLIGHT_OPTION_A2_BIN (static ARM32 ELF, 0 PT_INTERP)"
      else
        report_miss "option-a2-ffx00: $GREENLIGHT_OPTION_A2_BIN must be a static 32-bit ARM musl ELF with zero PT_INTERP!"
      fi
    else
      report_miss "option-a2-ffx00: $GREENLIGHT_OPTION_A2_BIN (must be an existing regular file)"
    fi
  elif [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    if command -v docker >/dev/null 2>&1 && docker image inspect "$GREENLIGHT_RUST_IMAGE" >/dev/null 2>&1 && \
       docker run --rm "$GREENLIGHT_RUST_IMAGE" rustup target list --installed 2>/dev/null | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
      report_ok "option-a2-ffx00: will build static ARMv7 musl from boot/crates/mzd-option-a2-ffx00"
    else
      report_miss "option-a2-ffx00: --fastboot-emmc-boot1 requires static ARMv7 musl option-a2-ffx00 (pass --option-a2-bin <MUSL_BIN>; $GREENLIGHT_RUST_IMAGE lacks armv7-unknown-linux-musleabihf)"
    fi
  fi
  # Fork B: mzd-kit-base is 100% CarPlay-free; optional sidecars compose via mzd-pack [[layers]].

  case "$GREENLIGHT_KEXEC_MODE" in
    staged|embedded|both) ;;
    *) report_miss "GREENLIGHT_KEXEC_MODE=$GREENLIGHT_KEXEC_MODE (expected staged, embedded, or both)" ;;
  esac
  case "$GREENLIGHT_INITRAMFS_COMPRESS" in
    none|gzip|xz) ;;
    *) report_miss "GREENLIGHT_INITRAMFS_COMPRESS=$GREENLIGHT_INITRAMFS_COMPRESS (expected none, gzip, or xz)" ;;
  esac
  case "$GREENLIGHT_KEXEC_MAX_BYTES" in
    ''|*[!0-9]*) report_miss "GREENLIGHT_KEXEC_MAX_BYTES=$GREENLIGHT_KEXEC_MAX_BYTES (must be positive integer)" ;;
    *)
      if [ "$GREENLIGHT_KEXEC_MAX_BYTES" -le 0 ]; then
        report_miss "GREENLIGHT_KEXEC_MAX_BYTES must be > 0"
      fi
      ;;
  esac

  echo "-- Docker runtime, images & volumes --"
  if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
    report_ok "docker daemon reachable"
  else
    report_miss "docker CLI/daemon (install & start Docker before building)"
  fi

  for img in "$GREENLIGHT_RUST_IMAGE" "$GREENLIGHT_KERNEL_IMAGE"; do
    if command -v docker >/dev/null 2>&1 && docker image inspect "$img" >/dev/null 2>&1; then
      report_ok "docker image: $img"
    else
      report_miss "docker image: $img (see docs/building.md)"
    fi
  done

  if [ -d "$GREENLIGHT_KERNEL_VOL" ]; then
    report_ok "kernel build dir: $GREENLIGHT_KERNEL_VOL"
  elif command -v docker >/dev/null 2>&1 && docker volume inspect "$GREENLIGHT_KERNEL_VOL" >/dev/null 2>&1; then
    report_ok "docker volume: $GREENLIGHT_KERNEL_VOL"
  else
    report_miss "docker volume or host dir: $GREENLIGHT_KERNEL_VOL (Linux 7.3.7 build tree)"
  fi

  local rel
  echo "-- Board DTS, Kconfig fragment & offline init scripts (repo) --"
  for rel in \
    "bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    "bsp/mazda-gen1/kernel.fragment" \
    "bsp/mazda-gen1/atod-calibration.json" \
    "bsp/mazda-gen1/mtd-allowlist.json" \
    "bsp/mazda-gen1/patches/0001-coda-add-disable_reorder-param.patch" \
    "bsp/mazda-gen1/patches/0002-imx-uart-honor-cread-rxen-for-half-duplex.patch" \
    "bsp/mazda-gen1/patches/0003-imx-drm-skip-redundant-dp-srm-on-plane-flip.patch" \
    "bsp/mazda-gen1/patches/0004-wlcore-sync-ap-beacon-int-on-enable.patch" \
    "bsp/mazda-gen1/patches/0005-wl12xx-fast-fuse-mac-wake.patch" \
    "bsp/mazda-gen1/patches/0006-arm-compressed-inplace-0x38000000.patch" \
    "bsp/mazda-gen1/patches/0008-bluetooth-hci-ll-fast-baud-fw-download.patch" \
    "bsp/mazda-gen1/patches/0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch" \
    "bsp/mazda-gen1/patches/0010-mmc-block-mazda-boot1-only-rw.patch" \
    "bsp/mazda-gen1/patches/0011-zstd-decompress-O3.patch" \
    "bsp/mazda-gen1/patches/0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch" \
    "bsp/mazda-gen1/patches/0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch" \
    "bsp/mazda-gen1/patches/0014-wlcore-ap-sleep-auth-cam.patch" \
    "bsp/mazda-gen1/patches/0015-clk-imx6q-preserve-live-lvds-pll5.patch" \
    "bsp/mazda-gen1/patches/0016-dma-imx-sdma-reset-on-init-for-kexec.patch" \
    "bsp/mazda-gen1/patches/0017-bluetooth-hci-sync-ti-wl1285-disable-le.patch" \
    "bsp/mazda-gen1/patches/0018-wifi-wlcore-mac80211-strip-ext-capa-ap-ies.patch" \
    "bsp/mazda-gen1/patches/0019-usb-ehci-async-probe-and-skip-companion-rwsem.patch" \
    "bsp/mazda-gen1/patches/0020-wifi-wlcore-sdio-skip-redundant-hw-reset.patch" \
    "bsp/mazda-gen1/patches/0021-arm-compressed-decompress-O3.patch" \
    "bsp/mazda-gen1/patches/0022-spi-imx-silence-expected-pio-enodev-dma.patch" \
    "bsp/mazda-gen1/patches/0023-usb-chipidea-imx-fast-shutdown.patch" \
    "bsp/mazda-gen1/patches/0024-clk-imx6q-mazda-cko2-div-reset.patch" \
    "bsp/mazda-gen1/patches/0025-media-imx-csi-adv7180-fast-bt656-streamon.patch" \
    "bsp/mazda-gen1/init/init" \
    "bsp/mazda-gen1/init/slot-init-c/slot-init.c" \
    "bsp/mazda-gen1/init/lib-boot-fast.sh" \
    "bsp/mazda-gen1/init/lib-runtime.sh" \
    "bsp/mazda-gen1/init/udhcpd-lease-sync.sh" \
    "bsp/mazda-gen1/init/supervise.sh" \
    "bsp/mazda-gen1/init/settle-boot.sh" \
    "bsp/mazda-gen1/init/drive-diag.sh" \
    "bsp/mazda-gen1/init/lib-boot-core.sh" \
    "bsp/mazda-gen1/init/lib-boot-hw.sh" \
    "bsp/mazda-gen1/init/lib-boot-p3-init.sh" \
    "bsp/mazda-gen1/init/lib-boot-p3-mount.sh" \
    "bsp/mazda-gen1/init/lib-boot-radio.sh" \
    "bsp/mazda-gen1/init/lib-boot-stage.sh" \
    "bsp/mazda-gen1/init/lib-diag-flush.sh" \
    "bsp/mazda-gen1/init/lib-diag-mount.sh" \
    "bsp/mazda-gen1/init/lib-diag-probes.sh" \
    "bsp/mazda-gen1/init/lib-diag-stage.sh" \
    "bsp/mazda-gen1/init/lib-diag-telemetry.sh" \
    "bsp/mazda-gen1/init/lib-identity.sh" \
    "bsp/mazda-gen1/init/lib-init-postboot.sh" \
    "bsp/mazda-gen1/init/lib-init-radio.sh" \
    "bsp/mazda-gen1/init/lib-init-subsystems.sh" \
    "bsp/mazda-gen1/init/lib-runtime-boot.sh" \
    "bsp/mazda-gen1/init/lib-runtime-persist.sh" \
    "bsp/mazda-gen1/init/lib-runtime-storage.sh" \
    "bsp/mazda-gen1/init/lib-runtime-wifi.sh" \
    "bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    "bsp/daemons/mzd-cam/mzd_cam.c"; do
    if [ -f "$REPO_DIR/$rel" ]; then
      report_ok "board: $rel"
    else
      report_miss "board: $REPO_DIR/$rel"
    fi
  done

  local pf pbase
  for pf in "$REPO_DIR"/bsp/mazda-gen1/patches/*.patch; do
    [ -e "$pf" ] || continue
    pbase="$(basename "$pf")"
    case "$pbase" in
      0001-coda-add-disable_reorder-param.patch|\
      0002-imx-uart-honor-cread-rxen-for-half-duplex.patch|\
      0003-imx-drm-skip-redundant-dp-srm-on-plane-flip.patch|\
      0004-wlcore-sync-ap-beacon-int-on-enable.patch|\
      0005-wl12xx-fast-fuse-mac-wake.patch|\
      0006-arm-compressed-inplace-0x38000000.patch|\
      0008-bluetooth-hci-ll-fast-baud-fw-download.patch|\
      0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch|\
      0010-mmc-block-mazda-boot1-only-rw.patch|\
      0011-zstd-decompress-O3.patch|\
      0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch|\
      0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch|\
      0014-wlcore-ap-sleep-auth-cam.patch|\
      0015-clk-imx6q-preserve-live-lvds-pll5.patch|\
      0016-dma-imx-sdma-reset-on-init-for-kexec.patch|\
      0017-bluetooth-hci-sync-ti-wl1285-disable-le.patch|\
      0018-wifi-wlcore-mac80211-strip-ext-capa-ap-ies.patch|\
      0019-usb-ehci-async-probe-and-skip-companion-rwsem.patch|\
      0020-wifi-wlcore-sdio-skip-redundant-hw-reset.patch|\
      0021-arm-compressed-decompress-O3.patch|\
      0022-spi-imx-silence-expected-pio-enodev-dma.patch|\
      0023-usb-chipidea-imx-fast-shutdown.patch|\
      0024-clk-imx6q-mazda-cko2-div-reset.patch|\
      0025-media-imx-csi-adv7180-fast-bt656-streamon.patch) ;;
      *) report_miss "unregistered kernel patch in bsp/mazda-gen1/patches/: $pbase" ;;
    esac
  done

  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    for rel in \
      "bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts" \
      "bsp/mazda-gen1/kernel-fastboot.fragment"; do
      if [ -f "$REPO_DIR/$rel" ]; then
        report_ok "fastboot: $rel"
      else
        report_miss "fastboot: $REPO_DIR/$rel"
      fi
    done
  fi

  echo "-- Host sysroot & firmware (GREENLIGHT_SYSROOT_DIR) --"
  if [ "$GREENLIGHT_SYSROOT_PROFILE" = "trixie" ]; then
    if [ -f "$GREENLIGHT_SYSROOT_DIR/arm-tools/rootfs/etc/greenlight-sysroot-profile" ] && \
       grep -Fq "suite=trixie" "$GREENLIGHT_SYSROOT_DIR/arm-tools/rootfs/etc/greenlight-sysroot-profile"; then
      report_ok "sysroot profile: trixie ($GREENLIGHT_SYSROOT_DIR/arm-tools/rootfs/etc/greenlight-sysroot-profile)"
    else
      report_miss "sysroot profile: expected Debian Trixie sysroot at $GREENLIGHT_SYSROOT_DIR (run ./bsp/scripts/build-trixie-sysroot.sh --out \"$GREENLIGHT_SYSROOT_DIR\" first)"
    fi
  fi
  local sysroot_req=(
    "arm-tools/rootfs/lib/arm-linux-gnueabihf/ld-linux-armhf.so.3"
    "arm-tools/rootfs/usr/sbin/hostapd"
    "initramfs.cpio.gz"
    "wl128x-fw5/wl128x-fw-5-sr.bin"
    "cmu-bins/lib/firmware/ti-connectivity/wl1271-nvs.bin"
    "cmu-bins/lib/firmware/ti-connectivity/wl128x-nvs.bin"
    "sdma-imx6q.bin"
    "regulatory.db"
    "regulatory.db.p7s"
  )
  if [ "$MZD_ALLOW_NO_PROPRIETARY_FIRMWARE" != "1" ]; then
    sysroot_req+=("cmu-bins/lib/firmware/TI128x_INIT.bts")
  fi
  for rel in "${sysroot_req[@]}"; do
    if [ -e "$GREENLIGHT_SYSROOT_DIR/$rel" ]; then
      report_ok "sysroot: $rel"
    else
      report_miss "sysroot: $GREENLIGHT_SYSROOT_DIR/$rel"
    fi
  done

  if [ "$GREENLIGHT_ENABLE_OPENH264" = "1" ]; then
    local codec_hdr=""
    if [ -d "$GREENLIGHT_SYSROOT_DIR" ]; then
      codec_hdr="$(find "$GREENLIGHT_SYSROOT_DIR" -maxdepth 6 -name codec_api.h 2>/dev/null | head -n 1 || true)"
    fi
    if [ -n "$codec_hdr" ]; then
      report_ok "openh264 header: $codec_hdr"
    else
      report_miss "openh264 header: codec_api.h under $GREENLIGHT_SYSROOT_DIR (required when GREENLIGHT_ENABLE_OPENH264=1)"
    fi
  fi

  echo "-- Soft-kexec trampoline sources (mode: $GREENLIGHT_KEXEC_MODE) --"
  if [ "$GREENLIGHT_KEXEC_MODE" = "staged" ] || [ "$GREENLIGHT_KEXEC_MODE" = "both" ]; then
    if [ -f "$GREENLIGHT_KEXEC_DIR/oc_kexec_jump.c" ] && [ -f "$GREENLIGHT_KEXEC_DIR/oc_kexec_jump_tramp.S" ]; then
      report_ok "kexec(staged): $GREENLIGHT_KEXEC_DIR/oc_kexec_jump.c"
      report_ok "kexec(staged): $GREENLIGHT_KEXEC_DIR/oc_kexec_jump_tramp.S"
    elif [ -f "$REPO_DIR/bsp/mazda-gen1/kexec/oc_kexec_jump.c" ] && [ -f "$REPO_DIR/bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S" ]; then
      report_ok "kexec(staged): bsp/mazda-gen1/kexec/oc_kexec_jump.c"
      report_ok "kexec(staged): bsp/mazda-gen1/kexec/oc_kexec_jump_tramp.S"
    else
      report_miss "kexec(staged): pair oc_kexec_jump.c + oc_kexec_jump_tramp.S (in GREENLIGHT_KEXEC_DIR or bsp/mazda-gen1/kexec/)"
    fi
  fi
  if [ "$GREENLIGHT_KEXEC_MODE" = "embedded" ] || [ "$GREENLIGHT_KEXEC_MODE" = "both" ]; then
    for rel in "oc_kexec.c" "oc_kexec_tramp.S"; do
      if [ -f "$GREENLIGHT_KEXEC_DIR/$rel" ]; then
        report_ok "kexec(embedded): $rel"
      else
        report_miss "kexec(embedded): $GREENLIGHT_KEXEC_DIR/$rel"
      fi
    done
  fi

  echo "-- Prebuilt runtime blobs (GREENLIGHT_BLOBS_DIR or GREENLIGHT_OUT_DIR) --"
  local blob req_blobs=()
  if [ "$MZD_ALLOW_NO_PROPRIETARY_FIRMWARE" != "1" ]; then
    req_blobs+=("vpu_fw_imx6q_311.bin")
  else
    report_ok "blobs: MZD_ALLOW_NO_PROPRIETARY_FIRMWARE=1 (dry-run mode; omitting vpu_fw_imx6q_311.bin & TI128x_INIT.bts)"
  fi
  if [ "$GREENLIGHT_ENABLE_OPENH264" = "1" ]; then
    req_blobs+=("libopenh264.so.7")
  fi
  if [ "${#req_blobs[@]}" -gt 0 ]; then
    for blob in "${req_blobs[@]}"; do
      if [ -n "$GREENLIGHT_BLOBS_DIR" ] && [ -f "$GREENLIGHT_BLOBS_DIR/$blob" ]; then
        report_ok "blob: $GREENLIGHT_BLOBS_DIR/$blob"
      elif [ -f "$GREENLIGHT_OUT_DIR/$blob" ]; then
        report_ok "blob: $GREENLIGHT_OUT_DIR/$blob"
      else
        report_miss "blob: $blob (place in GREENLIGHT_BLOBS_DIR or GREENLIGHT_OUT_DIR)"
      fi
    done
  fi

  echo ""
  if [ "$missing" -gt 0 ]; then
    echo "PREFLIGHT FAILED: $ok_count ok, $missing missing. See docs/building.md for setup instructions." >&2
    return 1
  fi
  echo "PREFLIGHT OK: all $ok_count build dependencies verified."
  return 0
}
