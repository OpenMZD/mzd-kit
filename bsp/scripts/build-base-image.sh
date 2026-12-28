#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Reproducible Single-Stage Mazda Connect Gen-1 CMU Base Image Builder
#
# Builds:
#   1. `mzdd`, `mzdctl`, `mzd-check`, `mzd-persist`, `mzd-boot`, `mzd-carrier` (ARMv7 Rust release)
#   2. `mzd-vpu` & `mzd-cam` (in-repo C/C++ CODA960 VPU + ADV7182/IPU2 VDIC zero-copy DMABUF daemons)
#   3. Fast-boot single-stage RAM-resident `initramfs` (uncompressed `.cpio` compressed ONCE by
#      `CONFIG_KERNEL_LZ4=y` — carries static `mzd-carrier` (with native `bt-addr`), `mzd-boot`,
#      slim `hostapd`/`dbus-daemon`/`bluetoothd`, `iw`, `amixer`, `aplay`, `mzd-vpu`, `mzd-cam`,
#      `mzd-persist`, `mzdd`, `mzdctl`, `mzd-check` (100% CarPlay-free base; guest OSes and optional
#      sidecars such as `cprxd` compose via `mzd-pack` into `/bin/mzd-guest` & `/etc/mzd/services.d/`).
#      & offline `/init` for both 1-partition FAT32 Live USB and `mzd-boot` Phase 2B!)
#   4. Mainline Linux 7.3.7 LZ4 `zImage + DTB` (imx-drm KMS + imx-ldb + panel-lvds + CODA960 + CAAM TRNG + PM/GPC)
#      and RAM-only `oc_kexec_jump-hw11.ko` soft-kexec module (ZERO flash writes!).
#
# Runtime-only proprietary blobs (NXP VPU firmware, TI WL1285 firmware, Bookworm/Trixie armhf sysroot)
# are supplied from external host paths and NEVER committed to git.
#
# Usage:
#   ./bsp/scripts/build-base-image.sh --check-deps            # Verify Docker images, volumes, and host blobs
#   ./bsp/scripts/build-base-image.sh                         # Production 100% offline Live-USB build (ZERO telnetd/HTTP!)
#   ./bsp/scripts/build-base-image.sh --fastboot-emmc-boot1   # Opt-in mzd-boot Phase 2B Split-TOOB build
#   ./bsp/scripts/build-base-image.sh --bench                 # Opt-in bench/lab build (appends bench/telnet cmdline)
#
# See docs/BUILD_AN_OS.md for environment variables, 1-partition FAT32 Live USB packing, and mzd-boot.

set -euo pipefail

REPO_DIR="${REPO_DIR:-$(cd "$(dirname "$0")/../.." && pwd)}"
_mzd_workspace_version() {
  awk '
    /^\[workspace\.package\]/ { in_sec = 1; next }
    /^\[/ { in_sec = 0 }
    in_sec && /^[[:space:]]*version[[:space:]]*=/ {
      sub(/^[^"]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "$REPO_DIR/Cargo.toml" 2>/dev/null || true
}
_mzd_rust_armhf_default_image() {
  local df="$REPO_DIR/bsp/docker/Dockerfile.rust-armhf"
  local h=""
  if [ -f "$df" ]; then
    if command -v sha256sum >/dev/null 2>&1; then
      h="$(sha256sum "$df" | awk '{print substr($1,1,12)}')"
    elif command -v shasum >/dev/null 2>&1; then
      h="$(shasum -a 256 "$df" | awk '{print substr($1,1,12)}')"
    fi
  fi
  if [ -n "$h" ]; then
    printf 'mzd-kit-armhf:%s\n' "$h"
  else
    printf 'mzd-kit-armhf:local\n'
  fi
}
MZD_KIT_VERSION="${MZD_KIT_VERSION:-$(_mzd_workspace_version)}"
MZD_KIT_VERSION="${MZD_KIT_VERSION:-0.0.0-unknown}"
MZD_MZDD_BIN="${MZD_MZDD_BIN:-}"
MZD_GUEST_OVERLAY_DIR="${MZD_GUEST_OVERLAY_DIR:-}"
MZD_EMIT_BASE_TARBALL="${MZD_EMIT_BASE_TARBALL:-}"
PACK_BASE_BUNDLE_ONLY=0
PACK_BUNDLE_PROFILE="sd-only"
PACK_BUNDLE_ZIMAGE=""
PACK_BUNDLE_DTB=""
PACK_BUNDLE_INITRAMFS=""
PACK_BUNDLE_KEXEC_KO=""
PACK_BUNDLE_STAGE1_BIN=""
PACK_BUNDLE_STAGE2_OVERLAY=""
PACK_BUNDLE_SLOT_INITRAMFS=""
PACK_BUNDLE_OUT=""
EMIT_STAGE2_OVERLAY_ONLY=0
EMIT_STAGE2_OVERLAY_OUT=""
EMIT_SLOT_INITRAMFS_ONLY=0
EMIT_SLOT_INITRAMFS_OUT=""
SLOT_INITRAMFS_BASE_SRC=""
SLOT_INITRAMFS_BUSYBOX_BIN=""
SLOT_INITRAMFS_FW_DIR=""
SLOT_INITRAMFS_INIT_SCRIPT=""
MZD_STAGE1_BIN="${MZD_STAGE1_BIN:-}"
MZD_STAGE2_OVERLAY="${MZD_STAGE2_OVERLAY:-}"
MZD_SLOT_INITRAMFS="${MZD_SLOT_INITRAMFS:-}"
GREENLIGHT_SYSROOT_DIR="${GREENLIGHT_SYSROOT_DIR:-${SCRATCH_DIR:-$REPO_DIR/work/sysroot}}"
GREENLIGHT_KEXEC_DIR="${GREENLIGHT_KEXEC_DIR:-${KEXEC_DIR:-$REPO_DIR/work/kexec}}"
GREENLIGHT_OUT_DIR="${GREENLIGHT_OUT_DIR:-${OUT_DIR:-$REPO_DIR/dist}}"
GREENLIGHT_BLOBS_DIR="${GREENLIGHT_BLOBS_DIR:-}"
MZD_CARRIER_BIN="${MZD_CARRIER_BIN:-${GREENLIGHT_BOOT_BIN:-}}"
GREENLIGHT_OPTION_A2_BIN="${GREENLIGHT_OPTION_A2_BIN:-}"
GREENLIGHT_MZD_BOOT_BIN="${GREENLIGHT_MZD_BOOT_BIN:-}"
GREENLIGHT_BENCH_MODE="${GREENLIGHT_BENCH_MODE:-0}"
GREENLIGHT_BENCH_ETH0_IP="${GREENLIGHT_BENCH_ETH0_IP:-}"
GREENLIGHT_BENCH_ETH0_GW="${GREENLIGHT_BENCH_ETH0_GW:-}"
GREENLIGHT_CMDLINE_EXTRA="${GREENLIGHT_CMDLINE_EXTRA:-}"
GREENLIGHT_ENABLE_OPENH264="${GREENLIGHT_ENABLE_OPENH264:-0}"
GREENLIGHT_IMAGE_TAG="${GREENLIGHT_IMAGE_TAG:-${IMAGE_TAG:-hw11}}"
IMAGE_TAG="$GREENLIGHT_IMAGE_TAG"
GREENLIGHT_KEXEC_MODE="${GREENLIGHT_KEXEC_MODE:-staged}"
GREENLIGHT_INITRAMFS_COMPRESS="${GREENLIGHT_INITRAMFS_COMPRESS:-none}"
GREENLIGHT_KEXEC_MAX_BYTES="${GREENLIGHT_KEXEC_MAX_BYTES:-12435456}"
GREENLIGHT_SYSROOT_PROFILE="${GREENLIGHT_SYSROOT_PROFILE:-bookworm}"
GREENLIGHT_STAGE_POSTDRIVE_STA="${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}"
GREENLIGHT_FASTBOOT_PROFILE="${GREENLIGHT_FASTBOOT_PROFILE:-0}"
GREENLIGHT_KERNEL_COMP="${GREENLIGHT_KERNEL_COMP:-lz4}"
INCLUDE_ETNAVIV="${INCLUDE_ETNAVIV:-1}"
ETNAVIV_OVERLAY_DIR="${ETNAVIV_OVERLAY_DIR:-}"
ALLOW_STALE_MESA_NO_SHADER_CACHE="${ALLOW_STALE_MESA_NO_SHADER_CACHE:-0}"
CHECK_MESA_OVERLAY_ONLY=0
CHECK_MESA_OVERLAY_DIR=""
INCLUDE_SLIM_RADIO="${INCLUDE_SLIM_RADIO:-1}"
SLIM_RADIO_OVERLAY_DIR="${SLIM_RADIO_OVERLAY_DIR:-$REPO_DIR/build/slim-radio-overlay}"

GREENLIGHT_RUST_IMAGE="${GREENLIGHT_RUST_IMAGE:-${RUST_ARMHF_IMAGE:-$(_mzd_rust_armhf_default_image)}}"
GREENLIGHT_KERNEL_IMAGE="${GREENLIGHT_KERNEL_IMAGE:-mazda-linux6-builder:latest}"
GREENLIGHT_KERNEL_VOL="${GREENLIGHT_KERNEL_VOL:-linux7-build}"
GREENLIGHT_CARGO_REG_VOL="${GREENLIGHT_CARGO_REG_VOL:-greenlight-cargo-reg}"
GREENLIGHT_CARGO_GIT_VOL="${GREENLIGHT_CARGO_GIT_VOL:-greenlight-cargo-git}"
MZD_ALLOW_NO_PROPRIETARY_FIRMWARE="${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}"
MZD_CARGO_OFFLINE="${MZD_CARGO_OFFLINE:-0}"
MZD_CARGO_TARGET_DIR="${MZD_CARGO_TARGET_DIR:-}"

CHECK_DEPS_ONLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --check-deps) CHECK_DEPS_ONLY=1 ;;
    --bench) GREENLIGHT_BENCH_MODE=1 ;;
    --carplay-rx-bin)
      echo "Error: --carplay-rx-bin was removed from mzd-kit-base (Fork B: mzd-kit-base is 100% CarPlay-free)." >&2
      echo "       Compose cprxd as an optional [[layers]] sidecar in mzd-pack instead." >&2
      exit 2
      ;;
    --boot-cmdline-extra)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --boot-cmdline-extra requires a bootargs string" >&2
        exit 2
      fi
      GREENLIGHT_CMDLINE_EXTRA="$2"
      shift
      ;;
    --sysroot-profile)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --sysroot-profile requires 'bookworm' or 'trixie'" >&2
        exit 2
      fi
      GREENLIGHT_SYSROOT_PROFILE="$2"
      shift
      ;;
    --with-postdrive-sta) GREENLIGHT_STAGE_POSTDRIVE_STA=1 ;;
    --fastboot-emmc-boot1) GREENLIGHT_FASTBOOT_PROFILE=1 ;;
    --allow-no-proprietary-firmware) MZD_ALLOW_NO_PROPRIETARY_FIRMWARE=1 ;;
    --option-a2-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --option-a2-bin requires a file path" >&2
        exit 2
      fi
      GREENLIGHT_OPTION_A2_BIN="$2"
      shift
      ;;
    --mzd-boot-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --mzd-boot-bin requires a file path" >&2
        exit 2
      fi
      GREENLIGHT_MZD_BOOT_BIN="$2"
      shift
      ;;
    --mzdd-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --mzdd-bin requires a file path" >&2
        exit 2
      fi
      MZD_MZDD_BIN="$2"
      shift
      ;;
    --guest-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --guest-overlay requires a directory path" >&2
        exit 2
      fi
      MZD_GUEST_OVERLAY_DIR="$2"
      shift
      ;;
    --kit-version)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --kit-version requires a version string" >&2
        exit 2
      fi
      MZD_KIT_VERSION="$2"
      shift
      ;;
    --emit-base-tarball)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --emit-base-tarball requires an output path" >&2
        exit 2
      fi
      MZD_EMIT_BASE_TARBALL="$2"
      shift
      ;;
    --pack-base-bundle)
      PACK_BASE_BUNDLE_ONLY=1
      ;;
    --profile)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --profile requires sd-only or fastboot-emmc-boot1" >&2
        exit 2
      fi
      PACK_BUNDLE_PROFILE="$2"
      shift
      ;;
    --zimage)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --zimage requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_ZIMAGE="$2"
      shift
      ;;
    --dtb)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --dtb requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_DTB="$2"
      shift
      ;;
    --initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --initramfs requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_INITRAMFS="$2"
      shift
      ;;
    --kexec-ko)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --kexec-ko requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_KEXEC_KO="$2"
      shift
      ;;
    --carrier-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --carrier-bin requires a file path" >&2
        exit 2
      fi
      MZD_CARRIER_BIN="$2"
      shift
      ;;
    --stage1-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --stage1-bin requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_STAGE1_BIN="$2"
      MZD_STAGE1_BIN="$2"
      shift
      ;;
    --stage2-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --stage2-overlay requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_STAGE2_OVERLAY="$2"
      MZD_STAGE2_OVERLAY="$2"
      shift
      ;;
    --slot-initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --slot-initramfs requires a file path" >&2
        exit 2
      fi
      PACK_BUNDLE_SLOT_INITRAMFS="$2"
      MZD_SLOT_INITRAMFS="$2"
      shift
      ;;
    --emit-stage2-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --emit-stage2-overlay requires an output path" >&2
        exit 2
      fi
      EMIT_STAGE2_OVERLAY_ONLY=1
      EMIT_STAGE2_OVERLAY_OUT="$2"
      shift
      ;;
    --emit-slot-initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --emit-slot-initramfs requires an output path" >&2
        exit 2
      fi
      EMIT_SLOT_INITRAMFS_ONLY=1
      EMIT_SLOT_INITRAMFS_OUT="$2"
      shift
      ;;
    --check-mesa-overlay)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --check-mesa-overlay requires an overlay directory path" >&2
        exit 2
      fi
      CHECK_MESA_OVERLAY_ONLY=1
      CHECK_MESA_OVERLAY_DIR="$2"
      shift
      ;;
    --base-initramfs)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --base-initramfs requires a file path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_BASE_SRC="$2"
      shift
      ;;
    --busybox-bin)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --busybox-bin requires a file path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_BUSYBOX_BIN="$2"
      shift
      ;;
    --firmware-dir)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --firmware-dir requires a directory path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_FW_DIR="$2"
      shift
      ;;
    --slot-init)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --slot-init requires a file path" >&2
        exit 2
      fi
      SLOT_INITRAMFS_INIT_SCRIPT="$2"
      shift
      ;;
    --out-bundle)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --out-bundle requires an output path" >&2
        exit 2
      fi
      PACK_BUNDLE_OUT="$2"
      shift
      ;;
    --kernel-comp)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "Error: --kernel-comp requires 'lz4' or 'gzip'" >&2
        exit 2
      fi
      GREENLIGHT_KERNEL_COMP="$2"
      shift
      ;;
    -h|--help)
      cat <<EOF
Usage: $(basename "$0") [--check-deps] [--bench] [--fastboot-emmc-boot1] [--kernel-comp lz4|gzip] [--sysroot-profile bookworm|trixie] [--with-postdrive-sta] [--boot-cmdline-extra <STR>]

Options:
  --check-deps                 Verify all required Docker images, volumes, and host blobs without building.
  --bench                      Opt-in lab/bench build: appends 'greenlight.bench=1 greenlight.telnet=1' to
                               built DTB /chosen/bootargs (NEVER set in default production builds!).
  --fastboot-emmc-boot1        Opt-in Phase 2B Split-TOOB Fast-Boot build (Issue #52): builds kernel-only
                               type=0 zImage + imx6q-mazda-cmu-fastboot.dtb (usdhc3 guarded by kernel-hard-RO
                               mazda,boot1-only-rw) + external type=1 Zstd initrd (.cpio.zst). Default SD-only
                               builds NEVER enable usdhc3 or CONFIG_ARM_ATAG_DTB_COMPAT.
  --option-a2-bin <PATH>       Optional prebuilt static ARMv7 musl option-a2-ffx00 binary staged into
                               /bin/option-a2-ffx00 for --fastboot-emmc-boot1 (else auto-built from boot/crates/mzd-option-a2-ffx00).
  --mzd-boot-bin <PATH>        Optional prebuilt ARMv7 mzd-boot binary staged into /bin/mzd-boot (else built from boot/crates/mzd-boot-cli).
  --mzdd-bin <PATH>            Optional prebuilt ARMv7 mzdd HAL daemon staged into /bin/mzdd (else built if mzdd/crates/mzdd exists).
  --guest-overlay <DIR>        Optional guest rootfs overlay directory staged into the base initramfs.
  --kit-version <VER>          mzd-kit base release version tag (default: Cargo.toml [workspace.package].version).
  --emit-base-tarball <PATH>   Emit reproducible mzd-kit-base-<ver>.tar.zst (or .tar.gz) bundle at end of build.
  --pack-base-bundle           Offline reproducible pack mode: bundle existing --zimage, --dtb, --initramfs,
                               optional --kexec-ko, --stage1-bin, --stage2-overlay, --slot-initramfs,
                               manifest.json & SHA256SUMS into --out-bundle (0 kernel compile).
  --emit-stage2-overlay <OUT>  Offline reproducible Stage 2 overlay pack mode: package static ARMv7 musl
                               --option-a2-bin (/mzd-boot), --carrier-bin (/bin/mzd-carrier), and --kexec-ko
                               (/lib/mzd-boot/oc_kexec_jump.ko) into deterministic stage2-overlay.cpio.gz.
  --emit-slot-initramfs <OUT>  Offline reproducible Stage 1 slot-initramfs pack mode: package static ARMv7
                               /bin/busybox, minimal bsp/mazda-gen1/init/slot-init (/init), and early-probe
                               /lib/firmware/** (WL1285Q Wi-Fi/BT, CODA960 VPU, SDMA, regulatory.db) from
                               --base-initramfs / --initramfs (or --busybox-bin + --firmware-dir) into
                               deterministic slot-initramfs.cpio.{zst,gz,} (fail-closed on missing firmware!).
  --stage1-bin <PATH>          Optional verified MZD1 Stage 1 binary (paired with --stage2-overlay).
  --stage2-overlay <PATH>      Optional verified Pure-Stock-3.0.35 Stage 2 overlay (.cpio.gz or .cpio).
  --slot-initramfs <PATH>      Optional minimal Stage 1 slot initramfs (.cpio.zst/.gz/.cpio).
  --kernel-comp <COMP>         Kernel piggy compressor: 'lz4' (default) or 'gzip' (Split-TOOB comparison).
  --sysroot-profile <PROFILE>  Userspace sysroot & Mesa profile: 'bookworm' (default, v1.0 baseline:
                               Debian 12 + Mesa 22.3.6) or 'trixie' (opt-in Post-1.0 evergreen:
                               Debian 13 armhf + lean Mesa 26.x/25.x direct-Gallium; Issue #34).
  --with-postdrive-sta         Opt-in Post-1.0 (#4) STA/OTA overlay staging: stages wpa_supplicant,
                               iptables (+ xtables conntrack/state plugins), curl, ca-certificates.crt,
                               greenlight-sync, and greenlight-mazda-atod (default OFF for v1.0 baseline).
  --boot-cmdline-extra <STR>   Append extra validated tokens to built DTB /chosen/bootargs (e.g. greenlight.tz=...).
  -h, --help                   Show this help message.

Environment variables (defaults contain zero personal/scratch paths):
  GREENLIGHT_SYSROOT_PROFILE  bookworm (default v1.0) | trixie (opt-in Post-1.0 evergreen; #34)
  GREENLIGHT_SYSROOT_DIR      ARMv7 armhf sysroot + firmware root (default: \$REPO_DIR/work/sysroot)
  GREENLIGHT_KEXEC_DIR     Optional external kexec source dir    (default: \$REPO_DIR/work/kexec; staged mode uses in-repo bsp/mazda-gen1/kexec/)
  GREENLIGHT_KEXEC_MODE    staged | embedded | both              (default: staged -> ~5.1 KiB oc_kexec_jump.ko, breaks 11.86 MiB ceiling)
  GREENLIGHT_INITRAMFS_COMPRESS  none | gzip | xz                (default: none -> single-pass CONFIG_KERNEL_LZ4=y with zero double-compression)
  GREENLIGHT_KEXEC_MAX_BYTES     Monolithic .ko hard ceiling     (default: 12435456 = 11.86 MiB stock Linux 3.0.35 MODULES_VADDR)
  GREENLIGHT_OUT_DIR       Build artifact output dir             (default: \$REPO_DIR/dist)
  GREENLIGHT_BLOBS_DIR     Optional dir holding vpu_fw_imx6q_311.bin & optional libopenh264.so.7
  MZD_CARRIER_BIN          Optional prebuilt static ARMv7 musl mzd-carrier binary (else built fresh from source)
  GREENLIGHT_BENCH_MODE    0 (production offline, default) | 1 (opt-in bench eth0 + telnetd:2323)
  GREENLIGHT_BENCH_ETH0_IP Optional opt-in bench eth0 CIDR       (e.g. 192.0.2.12/24; only used when BENCH_MODE=1)
  GREENLIGHT_BENCH_ETH0_GW Optional opt-in bench eth0 gateway    (e.g. 192.0.2.1; only used when BENCH_MODE=1)
  GREENLIGHT_ENABLE_OPENH264  Compile SW OpenH264 VPU fallback   (default: 0 — CODA960 HW decode only, saves 673 KiB)
  GREENLIGHT_CMDLINE_EXTRA Optional extra DTB bootargs tokens (rejected if containing control chars/quotes)
  GREENLIGHT_IMAGE_TAG     Output artifact tag                   (default: hw11)
  INCLUDE_ETNAVIV          Stage lean Mesa etnaviv GLES2 (1/0)   (default: 1)
  ETNAVIV_OVERLAY_DIR      Cached lean Mesa etnaviv overlay dir  (default: \$REPO_DIR/build/etnaviv-overlay-lean)
  ALLOW_STALE_MESA_NO_SHADER_CACHE  Debug-only override (0/1) to allow Mesa 22.3.x or shader_cache!=enabled (default: 0)
  INCLUDE_SLIM_RADIO       Stage slim dbus/bluez/hostapd (1/0)   (default: 1; drops systemd/gcrypt/dw/OpenSSL deps)
  SLIM_RADIO_OVERLAY_DIR   Cached slim radio/dbus overlay dir    (default: \$REPO_DIR/build/slim-radio-overlay)
  GREENLIGHT_RUST_IMAGE    ARMv7 Rust builder image              (default: mzd-kit-armhf:<sha256-of-Dockerfile.rust-armhf>)
  GREENLIGHT_KERNEL_IMAGE  ARMv7 Linux kernel builder image      (default: mazda-linux6-builder:latest)
  GREENLIGHT_KERNEL_VOL    Docker volume holding Linux 7 tree    (default: linux7-build)
  GREENLIGHT_CARGO_REG_VOL Docker volume for Cargo registry      (default: greenlight-cargo-reg)
  GREENLIGHT_CARGO_GIT_VOL Docker volume for Cargo git cache     (default: greenlight-cargo-git)

See docs/building.md and docs/boot-spec.md for full setup instructions.
EOF
      exit 0
      ;;
    *)
      echo "Unknown argument: $1 (try --help)" >&2
      exit 2
      ;;
  esac
  shift
done

if [ -z "$ETNAVIV_OVERLAY_DIR" ]; then
  if [ "$GREENLIGHT_SYSROOT_PROFILE" = "trixie" ]; then
    ETNAVIV_OVERLAY_DIR="$REPO_DIR/build/etnaviv-overlay-trixie-lean"
  else
    ETNAVIV_OVERLAY_DIR="$REPO_DIR/build/etnaviv-overlay-lean"
  fi
fi

BASE_IMG_LIB_DIR="$REPO_DIR/bsp/scripts/lib"
# shellcheck source=bsp/scripts/lib/base-image-stage2.sh
source "$BASE_IMG_LIB_DIR/base-image-stage2.sh"
# shellcheck source=bsp/scripts/lib/base-image-slot-initramfs.sh
source "$BASE_IMG_LIB_DIR/base-image-slot-initramfs.sh"
# shellcheck source=bsp/scripts/lib/base-image-tarball.sh
source "$BASE_IMG_LIB_DIR/base-image-tarball.sh"
# shellcheck source=bsp/scripts/lib/base-image-deps.sh
source "$BASE_IMG_LIB_DIR/base-image-deps.sh"
# shellcheck source=bsp/scripts/lib/base-image-daemons.sh
source "$BASE_IMG_LIB_DIR/base-image-daemons.sh"

dispatch_base_image_standalone_modes
check_deps
if [ "$CHECK_DEPS_ONLY" -eq 1 ]; then
  exit 0
fi
DOCKER_EXTRA_ARGS=()
build_base_image_daemons

KEXEC_MOUNT_DIR="$REPO_DIR/bsp/mazda-gen1/kexec"
if [ -d "$GREENLIGHT_KEXEC_DIR" ]; then
  KEXEC_MOUNT_DIR="$GREENLIGHT_KEXEC_DIR"
fi

echo "=== [2/3] Packing single-stage initramfs + userspace overlay + Linux 7.3.7 zImage/DTB/kexec ==="
docker run --rm \
  -v "$GREENLIGHT_KERNEL_VOL:/build" \
  -v "$REPO_DIR:/gl:ro" \
  -v "$GREENLIGHT_SYSROOT_DIR:/scratch:ro" \
  -v "$KEXEC_MOUNT_DIR:/kexec:ro" \
  -v "$GREENLIGHT_OUT_DIR:/preview" \
  "${DOCKER_EXTRA_ARGS[@]}" \
  -e IMAGE_TAG="$IMAGE_TAG" \
  -e INCLUDE_ETNAVIV="$INCLUDE_ETNAVIV" \
  -e ALLOW_STALE_MESA_NO_SHADER_CACHE="$ALLOW_STALE_MESA_NO_SHADER_CACHE" \
  -e INCLUDE_SLIM_RADIO="$INCLUDE_SLIM_RADIO" \
  -e GREENLIGHT_SYSROOT_PROFILE="$GREENLIGHT_SYSROOT_PROFILE" \
  -e GREENLIGHT_STAGE_POSTDRIVE_STA="$GREENLIGHT_STAGE_POSTDRIVE_STA" \
  -e GREENLIGHT_KEXEC_MODE="$GREENLIGHT_KEXEC_MODE" \
  -e GREENLIGHT_INITRAMFS_COMPRESS="$GREENLIGHT_INITRAMFS_COMPRESS" \
  -e GREENLIGHT_KEXEC_MAX_BYTES="$GREENLIGHT_KEXEC_MAX_BYTES" \
  -e GREENLIGHT_BENCH_MODE="$GREENLIGHT_BENCH_MODE" \
  -e GREENLIGHT_FASTBOOT_PROFILE="$GREENLIGHT_FASTBOOT_PROFILE" \
  -e GREENLIGHT_KERNEL_COMP="$GREENLIGHT_KERNEL_COMP" \
  -e GREENLIGHT_BENCH_ETH0_IP="$GREENLIGHT_BENCH_ETH0_IP" \
  -e GREENLIGHT_BENCH_ETH0_GW="$GREENLIGHT_BENCH_ETH0_GW" \
  -e GREENLIGHT_CMDLINE_EXTRA="$GREENLIGHT_CMDLINE_EXTRA" \
  -e GREENLIGHT_ENABLE_OPENH264="$GREENLIGHT_ENABLE_OPENH264" \
  -e MZD_ALLOW_NO_PROPRIETARY_FIRMWARE="$MZD_ALLOW_NO_PROPRIETARY_FIRMWARE" \
  -e HOST_UID="$(id -u)" \
  -e HOST_GID="$(id -g)" \
  "$GREENLIGHT_KERNEL_IMAGE" bash /gl/bsp/scripts/lib/base-image-container.sh

finalize_base_image_outputs

echo "=== [3/3] DONE (profile=$([ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ] && echo fastboot-${GREENLIGHT_KERNEL_COMP} || echo live-usb), kexec_mode=${GREENLIGHT_KEXEC_MODE}, initramfs=${GREENLIGHT_INITRAMFS_COMPRESS}, bench=${GREENLIGHT_BENCH_MODE}): $GREENLIGHT_OUT_DIR ==="
echo "Next: pack any guest onto mzd-kit-base with mzd-pack or stage via mzd-carrier pack / mzd-boot."
