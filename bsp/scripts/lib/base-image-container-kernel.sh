#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Step 2C-1 (Container): Linux 7.3.7 patch gate, kconfig, zImage/DTB & oc_kexec build.

# --- C. Build Linux 7.3.7 zImage + DTB + RAM-only oc_kexec module ---
cp -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu.dts /build/linux/arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu.dts
if [ -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts ]; then
  cp -f /gl/bsp/mazda-gen1/imx6q-mazda-cmu-fastboot.dts /build/linux/arch/arm/boot/dts/nxp/imx/imx6q-mazda-cmu-fastboot.dts
fi
cd /build/linux || exit 1

# Idempotently apply the complete ordered Mazda Gen-1 Linux 7.3.7 patch series (0001..0006, 0008..0018) and fail-closed verify!
# Note: GNU patch requires `-R -f` (--force) so unpatched trees return non-zero instead of prompting/flipping.
KERNEL_PATCHES=(
  /gl/bsp/mazda-gen1/patches/0001-coda-add-disable_reorder-param.patch
  /gl/bsp/mazda-gen1/patches/0002-imx-uart-honor-cread-rxen-for-half-duplex.patch
  /gl/bsp/mazda-gen1/patches/0003-imx-drm-skip-redundant-dp-srm-on-plane-flip.patch
  /gl/bsp/mazda-gen1/patches/0004-wlcore-sync-ap-beacon-int-on-enable.patch
  /gl/bsp/mazda-gen1/patches/0005-wl12xx-fast-fuse-mac-wake.patch
  /gl/bsp/mazda-gen1/patches/0006-arm-compressed-inplace-0x38000000.patch
  /gl/bsp/mazda-gen1/patches/0008-bluetooth-hci-ll-fast-baud-fw-download.patch
  /gl/bsp/mazda-gen1/patches/0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch
  /gl/bsp/mazda-gen1/patches/0010-mmc-block-mazda-boot1-only-rw.patch
  /gl/bsp/mazda-gen1/patches/0011-zstd-decompress-O3.patch
  /gl/bsp/mazda-gen1/patches/0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch
  /gl/bsp/mazda-gen1/patches/0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch
  /gl/bsp/mazda-gen1/patches/0014-wlcore-ap-sleep-auth-cam.patch
  /gl/bsp/mazda-gen1/patches/0015-clk-imx6q-preserve-live-lvds-pll5.patch
  /gl/bsp/mazda-gen1/patches/0016-dma-imx-sdma-reset-on-init-for-kexec.patch
  /gl/bsp/mazda-gen1/patches/0017-bluetooth-hci-sync-ti-wl1285-disable-le.patch
  /gl/bsp/mazda-gen1/patches/0018-wifi-wlcore-mac80211-strip-ext-capa-ap-ies.patch
  /gl/bsp/mazda-gen1/patches/0019-usb-ehci-async-probe-and-skip-companion-rwsem.patch
  /gl/bsp/mazda-gen1/patches/0020-wifi-wlcore-sdio-skip-redundant-hw-reset.patch
  /gl/bsp/mazda-gen1/patches/0021-arm-compressed-decompress-O3.patch
  /gl/bsp/mazda-gen1/patches/0022-spi-imx-silence-expected-pio-enodev-dma.patch
  /gl/bsp/mazda-gen1/patches/0023-usb-chipidea-imx-fast-shutdown.patch
  /gl/bsp/mazda-gen1/patches/0024-clk-imx6q-mazda-cko2-div-reset.patch
  /gl/bsp/mazda-gen1/patches/0025-media-imx-csi-adv7180-fast-bt656-streamon.patch
)
for pf in /gl/bsp/mazda-gen1/patches/*.patch; do
  [ -e "$pf" ] || continue
  found=0
  for reg in "${KERNEL_PATCHES[@]}"; do
    if [ "$pf" = "$reg" ]; then
      found=1
      break
    fi
  done
  if [ "$found" -ne 1 ]; then
    echo "PATCH_GATE_VIOLATION: unregistered kernel patch $(basename "$pf") in /gl/bsp/mazda-gen1/patches/!" >&2
    exit 1
  fi
done
for kpatch in "${KERNEL_PATCHES[@]}"; do
  if patch -p1 -R -f --fuzz=0 --dry-run --silent < "$kpatch" >/dev/null 2>&1; then
    echo "Kernel patch already applied: $(basename "$kpatch")"
  else
    patch -p1 -f --fuzz=0 < "$kpatch"
    echo "Applied kernel patch: $(basename "$kpatch")"
  fi
done
grep -Fq "module_param_named(disable_reorder, coda_disable_reorder" drivers/media/platform/chips-media/coda/coda-common.c && grep -Fq "coda_h264_bitstream_pad(ctx, 776);" drivers/media/platform/chips-media/coda/coda-bit.c && grep -Fq "extern int coda_disable_reorder;" drivers/media/platform/chips-media/coda/coda.h || { echo "PATCH_GATE_VIOLATION: 0001 coda disable_reorder marker missing!" >&2; exit 1; }
grep -Fq "bool reenable_rx = false;" drivers/tty/serial/imx.c && grep -Fq "ucr2 &= ~(UCR2_RXEN | UCR2_ATEN);" drivers/tty/serial/imx.c || { echo "PATCH_GATE_VIOLATION: 0002 imx-uart CREAD RX gating marker missing!" >&2; exit 1; }
grep -Fq "old_state->dst.x1 != dst->x1 || old_state->dst.y1 != dst->y1" drivers/gpu/drm/imx/ipuv3/ipuv3-plane.c && grep -Fq "old_state->normalized_zpos != new_state->normalized_zpos" drivers/gpu/drm/imx/ipuv3/ipuv3-plane.c || { echo "PATCH_GATE_VIOLATION: 0003 ipuv3-plane DP SRM skip marker missing!" >&2; exit 1; }
grep -Fq "wlvif->beacon_int != bss_conf->beacon_int" drivers/net/wireless/ti/wlcore/main.c || { echo "PATCH_GATE_VIOLATION: 0004 wlcore beacon_int sync marker missing!" >&2; exit 1; }
grep -Fq "usleep_range(5000, 10000);" drivers/net/wireless/ti/wl12xx/main.c || { echo "PATCH_GATE_VIOLATION: 0005 wl12xx/main.c marker missing!" >&2; exit 1; }
grep -Fq "#define WL1271_PRE_POWER_ON_SLEEP 5" drivers/net/wireless/ti/wlcore/wlcore_i.h && grep -Fq "#define WL1271_POWER_ON_SLEEP 10" drivers/net/wireless/ti/wlcore/wlcore_i.h || { echo "PATCH_GATE_VIOLATION: 0005 wlcore_i.h marker missing!" >&2; exit 1; }
grep -Eq "cmp[[:space:]]+r0,[[:space:]]*#0x38000000" arch/arm/boot/compressed/head.S || { echo "PATCH_GATE_VIOLATION: 0006 head.S 0x38000000 marker missing!" >&2; exit 1; }
grep -Fq "ll_write_bdaddr_raw" drivers/bluetooth/hci_ll.c && grep -Fq "local-bd-address" drivers/bluetooth/hci_ll.c && grep -Fq "msleep(retry == 3 ? 15 : 50);" drivers/bluetooth/hci_ll.c && grep -Fq "msleep(retry == 3 ? 15 : 100);" drivers/bluetooth/hci_ll.c && ! grep -Fq "mdelay(150);" drivers/bluetooth/hci_ll.c || { echo "PATCH_GATE_VIOLATION: 0008 hci_ll.c fast-baud/local-bd-address/non-spinlock reset marker missing!" >&2; exit 1; }
grep -Fq "#0x1C000000" arch/arm/boot/compressed/head.S || { echo "PATCH_GATE_VIOLATION: 0009 head.S 0x1C000000 initrd reloc marker missing!" >&2; exit 1; }
grep -Fq "mmc_blk_mazda_boot1_only_rw" drivers/mmc/core/block.c && grep -Fq "mmc_blk_mazda_init_p3_guard" drivers/mmc/core/block.c && grep -Fq "mmc_blk_mazda_req_write_allowed" drivers/mmc/core/block.c || { echo "PATCH_GATE_VIOLATION: 0010 block.c mazda,boot1-only-rw / p3 LBA fence guard missing!" >&2; exit 1; }
grep -Fq "kexec_in_progress || system_state == SYSTEM_RESTART" drivers/mmc/core/mmc.c && grep -Fq "mmc_go_idle(host);" drivers/mmc/core/mmc.c || { echo "PATCH_GATE_VIOLATION: 0010 mmc.c kexec_in_progress/SYSTEM_RESTART CMD0 idle guard missing!" >&2; exit 1; }
grep -Fq "CFLAGS_decompress/huf_decompress.o += -O3" lib/zstd/Makefile || { echo "PATCH_GATE_VIOLATION: 0011 lib/zstd/Makefile -O3 decompress override missing!" >&2; exit 1; }
grep -Fq "ADV7182_EXTENDED_OUTPUT_CONTROL_BT656_4" drivers/media/i2c/adv7180.c && grep -Fq "ADV7182_VSYNC_FIELD_CTL_1_BT656_4" drivers/media/i2c/adv7180.c && grep -Fq "ADV7182_NTSC_V_BIT_BEGIN_DEFAULT" drivers/media/i2c/adv7180.c && grep -Fq "adi,default-input" drivers/media/i2c/adv7180.c && ! grep -Fq "ADV7182_NTSC_V_BIT_END_IMX_VSC2" drivers/media/i2c/adv7180.c || { echo "PATCH_GATE_VIOLATION: 0012 adv7180.c Stock BT.656-4/diff-CVBS marker missing or stale NEWAVMODE hunk present!" >&2; exit 1; }
grep -Fq "fsl_ssi_imx_reset_stale_regs" sound/soc/fsl/fsl_ssi.c && grep -Fq "cleared stale dual-FIFO SSI state" sound/soc/fsl/fsl_ssi.c || { echo "PATCH_GATE_VIOLATION: 0013 fsl_ssi.c stale dual-FIFO reset marker missing!" >&2; exit 1; }
grep -Fq "wl1271_acx_sleep_auth(wl, WL1271_PSM_CAM);" drivers/net/wireless/ti/wlcore/init.c || { echo "PATCH_GATE_VIOLATION: 0014 wlcore/init.c AP CAM sleep_auth marker missing!" >&2; exit 1; }
grep -Fq "preserve live PLL5_VIDEO / LVDS display" drivers/clk/imx/clk-imx6q.c && grep -Fq "preserved for live LVDS:" drivers/clk/imx/clk-imx6q.c || { echo "PATCH_GATE_VIOLATION: 0015 clk-imx6q.c live LVDS PLL5 preservation marker missing!" >&2; exit 1; }
grep -Fq "writel_relaxed(0xffffffff, sdma->regs + SDMA_H_STATSTOP);" drivers/dma/imx-sdma.c && grep -Fq "writel_relaxed(1, sdma->regs + SDMA_H_RESET);" drivers/dma/imx-sdma.c || { echo "PATCH_GATE_VIOLATION: 0016 imx-sdma.c soft-kexec reset marker missing!" >&2; exit 1; }
grep -Fq "hdev->manufacturer == 13 && lmp_bredr_capable(hdev)" net/bluetooth/hci_sync.c && grep -Fq "if (err == -ENOSYS || err == -EILSEQ)" net/bluetooth/hci_sync.c || { echo "PATCH_GATE_VIOLATION: 0017 hci_sync.c TI WL1285Q BR/EDR-only marker missing!" >&2; exit 1; }
grep -Fq "if (eid != 0x3b)" drivers/net/wireless/ti/wlcore/cmd.c && ! grep -Fq "if (eid != 0x7f && eid != 0x3b)" drivers/net/wireless/ti/wlcore/cmd.c && grep -Fq "wiphy->extended_capabilities_len = 0;" net/mac80211/main.c || { echo "PATCH_GATE_VIOLATION: 0018 wlcore/mac80211 ext_capa/IE strip marker missing or stale 0x7f strip present!" >&2; exit 1; }
grep -Fq "if (!hcd->has_tt)" drivers/usb/host/ehci-hcd.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/usb/chipidea/ci_hdrc_imx.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/usb/chipidea/core.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/media/i2c/adv7180.c && grep -Fq "PROBE_PREFER_ASYNCHRONOUS" drivers/crypto/caam/ctrl.c || { echo "PATCH_GATE_VIOLATION: 0019 ehci/async-probe marker missing!" >&2; exit 1; }
grep -Fq "if (!was_off && glue->powered_once)" drivers/net/wireless/ti/wlcore/sdio.c || { echo "PATCH_GATE_VIOLATION: 0020 wlcore sdio skip-redundant-hw-reset marker missing!" >&2; exit 1; }
grep -Fq "CFLAGS_decompress.o += -O3" arch/arm/boot/compressed/Makefile || { echo "PATCH_GATE_VIOLATION: 0021 compressed decompress -O3 marker missing!" >&2; exit 1; }
grep -Fq "no TX DMA channel, using PIO" drivers/spi/spi-imx.c || { echo "PATCH_GATE_VIOLATION: 0022 spi-imx ENODEV PIO debug marker missing!" >&2; exit 1; }
grep -Fq "USBCMD_RS | CMD_PSE | CMD_ASE" drivers/usb/chipidea/ci_hdrc_imx.c && grep -Fq "system_state == SYSTEM_RESTART" drivers/usb/chipidea/ci_hdrc_imx.c || { echo "PATCH_GATE_VIOLATION: 0023 ci_hdrc_imx fast-shutdown EHCI quiesce marker missing!" >&2; exit 1; }
grep -Fq "mazda,cmu-gen1: failed to reset/enable CKO2 12MHz" drivers/clk/imx/clk-imx6q.c && grep -Fq "clk_set_rate(cko2_podf, 24000000);" drivers/clk/imx/clk-imx6q.c && grep -Fq "clk_prepare_enable(cko2)" drivers/clk/imx/clk-imx6q.c || { echo "PATCH_GATE_VIOLATION: 0024 clk-imx6q Mazda CKO2 divider-reset marker missing!" >&2; exit 1; }
grep -Fq "csi_get_upstream_sd(priv, &remote_sd, NULL)" drivers/staging/media/imx/imx-media-csi.c && grep -Fq "v4l2_subdev_call(remote_sd, sensor, g_skip_frames," drivers/staging/media/imx/imx-media-csi.c && grep -Fq "adv7180_keep_warm_bt656(state)" drivers/media/i2c/adv7180.c && grep -Fq "state->fast_streamon_warm" drivers/media/i2c/adv7180.c || { echo "PATCH_GATE_VIOLATION: 0025 imx-media-csi/adv7180 fast BT.656 STREAMON marker missing!" >&2; exit 1; }

if [ -f /gl/bsp/mazda-gen1/init/slot-init-c/slot-init.c ]; then
  arm-linux-gnueabihf-gcc -DMZD_SLOT_INIT_FREESTANDING -static -no-pie -nostdlib -ffreestanding -fno-builtin -Os \
    -Wall -Wextra -Werror -fno-stack-protector -fno-asynchronous-unwind-tables \
    -ffunction-sections -fdata-sections -Wl,--gc-sections,-z,noexecstack,--build-id=none \
    -s -o /preview/slot-init.elf /gl/bsp/mazda-gen1/init/slot-init-c/slot-init.c
fi

# Preserve any existing .config so a failed Kconfig gate never leaves a polluted .config behind.
# Reset to clean imx_v6_v7_defconfig whenever switching between sd-only and fastboot profiles so
# dead-Kconfig trims or Split-TOOB options NEVER leak across profiles!
_kfrags=(/gl/bsp/mazda-gen1/kernel.fragment)
[ -f /gl/bsp/mazda-gen1/kernel-fastboot.fragment ] && _kfrags+=(/gl/bsp/mazda-gen1/kernel-fastboot.fragment)
KFRAG_HASH=$(sha256sum "${_kfrags[@]}" | sha256sum | cut -d" " -f1)
CUR_KPROFILE="sd-only:${GREENLIGHT_KERNEL_COMP:-lz4}:${KFRAG_HASH}"
[ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ] && CUR_KPROFILE="fastboot:${GREENLIGHT_KERNEL_COMP:-lz4}:${KFRAG_HASH}"
PREV_KPROFILE="$(cat /build/.gl-last-kprofile 2>/dev/null || echo "")"
HAD_PRIOR_CONFIG=0
if [ -f .config ]; then
  cp -f .config /tmp/gl-prev.config
  HAD_PRIOR_CONFIG=1
fi
restore_kconfig_on_err() {
  if [ "$HAD_PRIOR_CONFIG" -eq 1 ]; then
    cp -f /tmp/gl-prev.config /build/linux/.config
  else
    rm -f /build/linux/.config
  fi
}

trap restore_kconfig_on_err ERR
if [ ! -f .config ] || [ "$PREV_KPROFILE" != "$CUR_KPROFILE" ]; then
  make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- imx_v6_v7_defconfig
fi
scripts/kconfig/merge_config.sh -m .config /gl/bsp/mazda-gen1/kernel.fragment
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  scripts/kconfig/merge_config.sh -m .config /gl/bsp/mazda-gen1/kernel-fastboot.fragment
  if [ "${GREENLIGHT_KERNEL_COMP:-lz4}" = "gzip" ]; then
    scripts/config --disable CONFIG_KERNEL_LZ4
    scripts/config --enable CONFIG_KERNEL_GZIP
  else
    scripts/config --enable CONFIG_KERNEL_LZ4
    scripts/config --disable CONFIG_KERNEL_GZIP
  fi
  scripts/config --set-str CONFIG_INITRAMFS_SOURCE ""
else
  scripts/config --set-str CONFIG_INITRAMFS_SOURCE "$INITRAMFS_KERNEL_SRC"
  if [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "xz" ]; then
    scripts/config --enable CONFIG_RD_XZ
    scripts/config --enable CONFIG_XZ_DEC_ARM
  fi
fi
make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- olddefconfig

# Zero-Brick Kconfig Hard Gate (fail-closed: ALL 13 forbidden flash/fuse/nvmem symbols MUST be `n` or `undef`!)
for sym in \
  CONFIG_MTD CONFIG_MTD_BLOCK CONFIG_MTD_SPI_NOR CONFIG_MTD_RAW_NAND \
  CONFIG_MTD_NAND_GPMI_NAND CONFIG_SPI_FSL_QUADSPI \
  CONFIG_DRM_MSM CONFIG_RTC_NVMEM \
  CONFIG_NVMEM CONFIG_NVMEM_IMX_OCOTP CONFIG_NVMEM_IMX_IIM CONFIG_NVMEM_SNVS_LPGPR \
  CONFIG_IMX_THERMAL; do
  st=$(scripts/config --state "$sym")
  if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
    echo "ZERO_BRICK_KCONFIG_VIOLATION: $sym=$st (must be n or undef!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# Fast-Boot Kernel Compressor + CAAM TRNG Contract Gates (#41, #52)
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ] && [ "${GREENLIGHT_KERNEL_COMP:-lz4}" = "gzip" ]; then
  if [ "$(scripts/config --state CONFIG_KERNEL_GZIP)" != "y" ]; then
    echo "FASTBOOT_KCONFIG_VIOLATION: CONFIG_KERNEL_GZIP must be y when --kernel-comp gzip!" >&2
    restore_kconfig_on_err
    exit 1
  fi
  for old_comp in CONFIG_KERNEL_LZ4 CONFIG_KERNEL_XZ; do
    st=$(scripts/config --state "$old_comp")
    if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
      echo "FASTBOOT_KCONFIG_VIOLATION: $old_comp=$st (must be disabled when CONFIG_KERNEL_GZIP=y!)" >&2
      restore_kconfig_on_err
      exit 1
    fi
  done
else
  if [ "$(scripts/config --state CONFIG_KERNEL_LZ4)" != "y" ]; then
    echo "FASTBOOT_KCONFIG_VIOLATION: CONFIG_KERNEL_LZ4 must be y!" >&2
    restore_kconfig_on_err
    exit 1
  fi
  for old_comp in CONFIG_KERNEL_GZIP CONFIG_KERNEL_XZ; do
    st=$(scripts/config --state "$old_comp")
    if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
      echo "FASTBOOT_KCONFIG_VIOLATION: $old_comp=$st (must be disabled when CONFIG_KERNEL_LZ4=y!)" >&2
      restore_kconfig_on_err
      exit 1
    fi
  done
fi
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" != "1" ] && [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "none" ] && [ "$(scripts/config --state CONFIG_INITRAMFS_COMPRESSION_NONE)" != "y" ]; then
  echo "FASTBOOT_KCONFIG_VIOLATION: CONFIG_INITRAMFS_COMPRESSION_NONE must be y for single-pass LZ4!" >&2
  restore_kconfig_on_err
  exit 1
fi
for caam_req in CONFIG_HW_RANDOM CONFIG_CRYPTO_DEV_FSL_CAAM CONFIG_CRYPTO_DEV_FSL_CAAM_JR CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_API; do
  if [ "$(scripts/config --state "$caam_req")" != "y" ]; then
    echo "CAAM_KCONFIG_VIOLATION: $caam_req must be y for instant <0.2s crng!" >&2
    restore_kconfig_on_err
    exit 1
  fi
done
for caam_off in CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_TEST CONFIG_CRYPTO_DEV_FSL_CAAM_CRYPTO_API CONFIG_CRYPTO_DEV_FSL_CAAM_AHASH_API CONFIG_CRYPTO_DEV_FSL_CAAM_PKC_API; do
  st=$(scripts/config --state "$caam_off")
  if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
    echo "CAAM_KCONFIG_VIOLATION: $caam_off=$st (must be disabled to avoid boot self-test stalls!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# TI WL1285Q serdev HCILL Cold-Boot BT Contract Gate (#41 P0-1)
for bt_req in CONFIG_SERIAL_DEV_BUS CONFIG_SERIAL_DEV_CTRL_TTYPORT CONFIG_BT_HCIUART_SERDEV CONFIG_BT_HCIUART_LL; do
  if [ "$(scripts/config --state "$bt_req")" != "y" ]; then
    echo "BT_SERDEV_KCONFIG_VIOLATION: $bt_req must be y for cold-boot WL1285Q BT!" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# Software Undo Contract Gate (#46): Linux 7 -> Stock 3.0.35 kexec_load without CRASH_DUMP bloat
for kexec_req in CONFIG_HOTPLUG_CPU CONFIG_PM_SLEEP CONFIG_SUSPEND CONFIG_KEXEC; do
  if [ "$(scripts/config --state "$kexec_req")" != "y" ]; then
    echo "KEXEC_KCONFIG_VIOLATION: $kexec_req must be y for Direct-IBC software undo!" >&2
    restore_kconfig_on_err
    exit 1
  fi
done
for kexec_off in CONFIG_CRASH_DUMP CONFIG_PROC_VMCORE CONFIG_HIBERNATION; do
  st=$(scripts/config --state "$kexec_off")
  if [ "$st" != "n" ] && [ "$st" != "undef" ]; then
    echo "KEXEC_KCONFIG_VIOLATION: $kexec_off=$st (must be disabled to stay within the IBC LZ4 size ceiling!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
done

# Vivante GC2000 etnaviv DRM contract gate when INCLUDE_ETNAVIV=1
if [ "${INCLUDE_ETNAVIV:-1}" = "1" ] && [ "$(scripts/config --state CONFIG_DRM_ETNAVIV)" != "y" ]; then
  echo "ETNAVIV_KCONFIG_VIOLATION: CONFIG_DRM_ETNAVIV must be y when INCLUDE_ETNAVIV=1!" >&2
  restore_kconfig_on_err
  exit 1
fi

# Appended-DTB & Split-TOOB ATAG Boot Contract Gate (docs/boot-spec.md & Issue #52)
if [ "$(scripts/config --state CONFIG_ARM_APPENDED_DTB)" != "y" ]; then
  echo "BOOT_CONTRACT_VIOLATION: CONFIG_ARM_APPENDED_DTB must be y!" >&2
  restore_kconfig_on_err
  exit 1
fi
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  for fb_req in CONFIG_ARM_ATAG_DTB_COMPAT CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_EXTEND CONFIG_RD_ZSTD CONFIG_DECOMPRESS_ZSTD; do
    if [ "$(scripts/config --state "$fb_req")" != "y" ]; then
      echo "FASTBOOT_CONTRACT_VIOLATION: $fb_req must be y for Split-TOOB Fast-Boot!" >&2
      restore_kconfig_on_err
      exit 1
    fi
  done
  from_bl=$(scripts/config --state CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER)
  if [ "$from_bl" != "n" ] && [ "$from_bl" != "undef" ]; then
    echo "FASTBOOT_CONTRACT_VIOLATION: CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER=$from_bl (must be n/undef!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
  ir_src_val=$(scripts/config --state CONFIG_INITRAMFS_SOURCE)
  if [ "$ir_src_val" != "" ] && [ "$ir_src_val" != "\"\"" ] && [ "$ir_src_val" != "undef" ]; then
    echo "FASTBOOT_CONTRACT_VIOLATION: CONFIG_INITRAMFS_SOURCE=$ir_src_val (must be empty for Split-TOOB kernel-only type=0!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
else
  atag_st=$(scripts/config --state CONFIG_ARM_ATAG_DTB_COMPAT)
  if [ "$atag_st" != "n" ] && [ "$atag_st" != "undef" ]; then
    echo "BOOT_CONTRACT_VIOLATION: CONFIG_ARM_ATAG_DTB_COMPAT=$atag_st (must be n or undef in SD-only builds!)" >&2
    restore_kconfig_on_err
    exit 1
  fi
  if [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "xz" ]; then
    if [ "$(scripts/config --state CONFIG_RD_XZ)" != "y" ] || [ "$(scripts/config --state CONFIG_XZ_DEC_ARM)" != "y" ]; then
      echo "INITRAMFS_KCONFIG_VIOLATION: CONFIG_RD_XZ and CONFIG_XZ_DEC_ARM must both be y when GREENLIGHT_INITRAMFS_COMPRESS=xz!" >&2
      restore_kconfig_on_err
      exit 1
    fi
  fi
fi
printf "%s\n" "$CUR_KPROFILE" > /build/.gl-last-kprofile
trap - ERR
rm -f /tmp/gl-prev.config

# Provide exact Linux legacy LZ4 (-l -9) host compressor via liblz4.so.1 when /usr/bin/lz4 is absent.
if command -v lz4 >/dev/null 2>&1; then
  LZ4_BIN="$(command -v lz4)"
else
  cat > /tmp/gl-lz4 << "LZ4_PYEOF"
#!/usr/bin/env python3
import ctypes, ctypes.util, struct, sys

# Linux scripts/Makefile.lib invokes: $(LZ4) -l -9 - -
# Exact framing verified against lib/decompress_unlz4.c (PREBOOT):
#   4B LE magic 0x184C2102 + repeated (4B LE csize + LZ4 HC block of up to 8 MiB uncompressed)
lib_path = ctypes.util.find_library("lz4") or "liblz4.so.1"
lib = ctypes.CDLL(lib_path)
lib.LZ4_compressBound.argtypes = [ctypes.c_int]
lib.LZ4_compressBound.restype = ctypes.c_int
lib.LZ4_compress_HC.argtypes = [ctypes.c_char_p, ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int]
lib.LZ4_compress_HC.restype = ctypes.c_int
lib.LZ4_decompress_fast.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_int]
lib.LZ4_decompress_fast.restype = ctypes.c_int

CHUNK = 8 << 20
MAGIC = 0x184C2102
level = 9
for arg in sys.argv[1:]:
    if len(arg) == 2 and arg[0] == "-" and arg[1].isdigit():
        level = int(arg[1])

in_f = sys.stdin.buffer
out_f = sys.stdout.buffer
out_f.write(struct.pack("<I", MAGIC))
max_dst = lib.LZ4_compressBound(CHUNK)
dst_buf = ctypes.create_string_buffer(max_dst)
verify_buf = ctypes.create_string_buffer(CHUNK)

while True:
    chunk = in_f.read(CHUNK)
    if not chunk:
        break
    n = len(chunk)
    csize = lib.LZ4_compress_HC(chunk, dst_buf, n, max_dst, level)
    if csize <= 0:
        raise SystemExit(f"ERROR: LZ4_compress_HC failed (rc={csize})")
    # Fail-closed round-trip check using the exact LZ4_decompress_fast contract of lib/decompress_unlz4.c
    rc = lib.LZ4_decompress_fast(dst_buf, verify_buf, n)
    if rc != csize or verify_buf.raw[:n] != chunk:
        raise SystemExit(f"ERROR: LZ4 round-trip verification failed (rc={rc}, expected={csize})")
    out_f.write(struct.pack("<I", csize))
    out_f.write(dst_buf.raw[:csize])
out_f.flush()
LZ4_PYEOF
  chmod 755 /tmp/gl-lz4
  LZ4_BIN=/tmp/gl-lz4
fi

if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  DTB_TARGET="nxp/imx/imx6q-mazda-cmu-fastboot.dtb"
  DTB_BASENAME="imx6q-mazda-cmu-fastboot.dtb"
  ZIMG_PREFIX="zImage-7.3.7-greenlight-${IMAGE_TAG}-fastboot-${GREENLIGHT_KERNEL_COMP:-lz4}"
else
  DTB_TARGET="nxp/imx/imx6q-mazda-cmu.dtb"
  DTB_BASENAME="imx6q-mazda-cmu.dtb"
  ZIMG_PREFIX="zImage-7.3.7-greenlight-${IMAGE_TAG}"
fi

make ARCH=arm CROSS_COMPILE=arm-linux-gnueabihf- LZ4="$LZ4_BIN" \
  KCFLAGS="-ffile-prefix-map=/build/linux=." \
  KBUILD_BUILD_TIMESTAMP="1970-01-01 00:00:00 UTC" \
  KBUILD_BUILD_USER=mzd-kit \
  KBUILD_BUILD_HOST=mzd-kit \
  KBUILD_BUILD_VERSION=1 \
  -j"$(nproc)" zImage "$DTB_TARGET"

# Compiled-DTB Zero-Brick Hard Gate (sole lock protecting NOR/eMMC since SPI_IMX & ESDHC_IMX stay enabled!)
COMPILED_DTB="/build/linux/arch/arm/boot/dts/${DTB_TARGET}"
for node in \
  /soc/bus@2000000/spba-bus@2000000/spi@2008000 \
  /soc/nand-controller@112000 \
  /soc/bus@2100000/efuse@21bc000; do
  dtb_st=$(fdtget -t s "$COMPILED_DTB" "$node" status 2>/dev/null || echo "<missing>")
  if [ "$dtb_st" != "disabled" ]; then
    echo "ZERO_BRICK_DTB_VIOLATION: $node status=$dtb_st (must be permanently disabled!)" >&2
    exit 1
  fi
done
usdhc3_st=$(fdtget -t s "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 status 2>/dev/null || echo "<missing>")
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  if [ "$usdhc3_st" != "okay" ]; then
    echo "FASTBOOT_DTB_VIOLATION: usdhc3 status=$usdhc3_st (expected okay in opt-in fastboot DTB!)" >&2
    exit 1
  fi
  for fb_prop in mazda,boot1-only-rw no-1-8-v non-removable no-sd no-sdio; do
    if ! fdtget -p "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 2>/dev/null | grep -Fx "$fb_prop" >/dev/null; then
      echo "ZERO_BRICK_DTB_VIOLATION: fastboot usdhc3 missing mandatory property ${fb_prop}!" >&2
      exit 1
    fi
  done
  usdhc3_bw=$(fdtget -t u "$COMPILED_DTB" /soc/bus@2100000/mmc@2198000 bus-width 2>/dev/null || echo "<missing>")
  if [ "$usdhc3_bw" != "8" ]; then
    echo "FASTBOOT_DTB_VIOLATION: usdhc3 bus-width=$usdhc3_bw (expected 8!)" >&2
    exit 1
  fi
else
  if [ "$usdhc3_st" != "disabled" ]; then
    echo "ZERO_BRICK_DTB_VIOLATION: /soc/bus@2100000/mmc@2198000 status=$usdhc3_st (must be disabled in SD-only DTB!)" >&2
    exit 1
  fi
fi
