#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Host Prebuilt Staging, Etnaviv Cache Check & Step 1 ARMv7 Daemon Builder.

build_base_image_daemons() {
mkdir -p "$GREENLIGHT_OUT_DIR"
if [ -n "$GREENLIGHT_BLOBS_DIR" ]; then
  blob_list=(vpu_fw_imx6q_311.bin libstdc++.so.6 libssl.so.3)
  [ "$GREENLIGHT_ENABLE_OPENH264" = "1" ] && blob_list+=(libopenh264.so.7)
  for blob in "${blob_list[@]}"; do
    src_blob="$GREENLIGHT_BLOBS_DIR/$blob"
    dst_blob="$GREENLIGHT_OUT_DIR/$blob"
    if [ -f "$src_blob" ] && ! [ "$src_blob" -ef "$dst_blob" ]; then
      cp -f "$src_blob" "$dst_blob"
    fi
  done
fi

# Stage optional prebuilt static ARMv7 musl mzd-carrier (else built fresh from source in [1/3])
MZD_CARRIER_PREBUILT=0
if [ -n "$MZD_CARRIER_BIN" ]; then
  dst_boot="$GREENLIGHT_OUT_DIR/mzd-carrier"
  if ! [ "$MZD_CARRIER_BIN" -ef "$dst_boot" ]; then
    cp -f "$MZD_CARRIER_BIN" "$dst_boot"
  fi
  chmod 755 "$dst_boot"
  MZD_CARRIER_PREBUILT=1
  echo "Staged prebuilt mzd-carrier binary: $MZD_CARRIER_BIN"
fi

# Stage optional prebuilt static ARMv7 musl option-a2-ffx00 (for --fastboot-emmc-boot1 zero-USB uninstall)
GREENLIGHT_OPTION_A2_PREBUILT=0
if [ -n "$GREENLIGHT_OPTION_A2_BIN" ]; then
  dst_a2="$GREENLIGHT_OUT_DIR/option-a2-ffx00"
  if ! [ "$GREENLIGHT_OPTION_A2_BIN" -ef "$dst_a2" ]; then
    cp -f "$GREENLIGHT_OPTION_A2_BIN" "$dst_a2"
  fi
  chmod 755 "$dst_a2"
  GREENLIGHT_OPTION_A2_PREBUILT=1
  echo "Staged prebuilt option-a2-ffx00 binary: $GREENLIGHT_OPTION_A2_BIN"
fi

# Stage optional prebuilt ARMv7 mzd-boot binary (Fast USB Live-CD Dev Boot + Stock escape, #65)
MZD_BOOT_PREBUILT=0
if [ -n "$GREENLIGHT_MZD_BOOT_BIN" ]; then
  if [ ! -f "$GREENLIGHT_MZD_BOOT_BIN" ] || [ -L "$GREENLIGHT_MZD_BOOT_BIN" ]; then
    echo "ERROR: --mzd-boot-bin must be an existing regular non-symlink file: $GREENLIGHT_MZD_BOOT_BIN" >&2
    exit 1
  fi
  if ! python3 - "$GREENLIGHT_MZD_BOOT_BIN" << 'MZD_STAGE_ELF_PYEOF'
import struct, sys
data = open(sys.argv[1], "rb").read(64)
if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
    sys.exit(1)
_, e_machine = struct.unpack_from("<HH", data, 16)
sys.exit(0 if e_machine == 40 else 1)
MZD_STAGE_ELF_PYEOF
  then
    echo "ERROR: --mzd-boot-bin must be a 32-bit little-endian ARM ELF: $GREENLIGHT_MZD_BOOT_BIN" >&2
    exit 1
  fi
  dst_mzd="$GREENLIGHT_OUT_DIR/mzd-boot"
  if ! [ "$GREENLIGHT_MZD_BOOT_BIN" -ef "$dst_mzd" ]; then
    cp -f "$GREENLIGHT_MZD_BOOT_BIN" "$dst_mzd"
  fi
  chmod 755 "$dst_mzd"
  MZD_BOOT_PREBUILT=1
  echo "Staged prebuilt mzd-boot binary: $GREENLIGHT_MZD_BOOT_BIN"
else
  rm -f "$GREENLIGHT_OUT_DIR/mzd-boot"
fi

# Stage optional prebuilt ARMv7 mzdd HAL daemon binary
MZD_MZDD_PREBUILT=0
if [ -n "$MZD_MZDD_BIN" ]; then
  if [ ! -f "$MZD_MZDD_BIN" ] || [ -L "$MZD_MZDD_BIN" ]; then
    echo "ERROR: --mzdd-bin must be an existing regular non-symlink file: $MZD_MZDD_BIN" >&2
    exit 1
  fi
  dst_mzdd="$GREENLIGHT_OUT_DIR/mzdd"
  if ! [ "$MZD_MZDD_BIN" -ef "$dst_mzdd" ]; then
    cp -f "$MZD_MZDD_BIN" "$dst_mzdd"
  fi
  chmod 755 "$dst_mzdd"
  MZD_MZDD_PREBUILT=1
  echo "Staged prebuilt mzdd binary: $MZD_MZDD_BIN"
else
  rm -f "$GREENLIGHT_OUT_DIR/mzdd"
fi

if [ -n "$MZD_GUEST_OVERLAY_DIR" ]; then
  if [ ! -d "$MZD_GUEST_OVERLAY_DIR" ] || [ -L "$MZD_GUEST_OVERLAY_DIR" ]; then
    echo "ERROR: --guest-overlay must be an existing non-symlink directory: $MZD_GUEST_OVERLAY_DIR" >&2
    exit 1
  fi
fi

# Fork B: mzd-kit-base is 100% CarPlay-free; sidecars compose via mzd-pack [[layers]].

DOCKER_EXTRA_ARGS=()
if [ "$INCLUDE_ETNAVIV" = "1" ]; then
  ETNAVIV_CACHED=0
  if [ "$GREENLIGHT_SYSROOT_PROFILE" = "trixie" ]; then
    if [ -f "$ETNAVIV_OVERLAY_DIR/usr/lib/arm-linux-gnueabihf/gbm/dri_gbm.so" ] && \
       [ -n "$(find "$ETNAVIV_OVERLAY_DIR/usr/lib/arm-linux-gnueabihf" -maxdepth 1 -type f -name 'libgallium-*.so' -print -quit 2>/dev/null)" ]; then
      ETNAVIV_CACHED=1
    fi
  else
    if [ -f "$ETNAVIV_OVERLAY_DIR/usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so" ]; then
      ETNAVIV_CACHED=1
    fi
  fi
  if [ "$ETNAVIV_CACHED" -eq 0 ]; then
    echo "=== [0/3] Building lean Mesa etnaviv+kmsro userspace (profile: $GREENLIGHT_SYSROOT_PROFILE) ==="
    "$REPO_DIR/bsp/scripts/build-etnaviv-userspace.sh" --profile "$GREENLIGHT_SYSROOT_PROFILE" --mode lean --out "$ETNAVIV_OVERLAY_DIR"
    validate_mesa_overlay_dir "$ETNAVIV_OVERLAY_DIR" "post-build"
  else
    echo "=== [0/3] Reusing cached lean Mesa etnaviv userspace ($GREENLIGHT_SYSROOT_PROFILE) at $ETNAVIV_OVERLAY_DIR ==="
    validate_mesa_overlay_dir "$ETNAVIV_OVERLAY_DIR" "cached overlay pre-check"
  fi
  DOCKER_EXTRA_ARGS+=(-v "$ETNAVIV_OVERLAY_DIR:/etnaviv:ro")
fi

if [ "$INCLUDE_SLIM_RADIO" = "1" ]; then
  if [ ! -f "$SLIM_RADIO_OVERLAY_DIR/usr/bin/dbus-daemon" ] || \
     [ ! -f "$SLIM_RADIO_OVERLAY_DIR/lib/arm-linux-gnueabihf/libdbus-1.so.3" ] || \
     [ ! -f "$SLIM_RADIO_OVERLAY_DIR/usr/libexec/bluetooth/bluetoothd" ] || \
     [ ! -f "$SLIM_RADIO_OVERLAY_DIR/usr/sbin/hostapd" ]; then
    echo "=== [0b/3] Building slim dbus/bluetoothd/hostapd userspace overlay at $SLIM_RADIO_OVERLAY_DIR ==="
    "$REPO_DIR/bsp/scripts/build-slim-radio-userspace.sh" --out "$SLIM_RADIO_OVERLAY_DIR"
  else
    echo "=== [0b/3] Reusing cached slim dbus/bluetoothd/hostapd overlay at $SLIM_RADIO_OVERLAY_DIR ==="
  fi
  DOCKER_EXTRA_ARGS+=(-v "$SLIM_RADIO_OVERLAY_DIR:/slim-radio:ro")
fi
if [ -n "$MZD_GUEST_OVERLAY_DIR" ]; then
  DOCKER_EXTRA_ARGS+=(-v "$MZD_GUEST_OVERLAY_DIR:/guest-overlay:ro")
fi

echo "=== [1/3] Building ARMv7 mzd-kit daemons (mzd-boot, mzd-carrier, mzd-persist, mzd-vpu, mzd-cam, optional mzdd) ==="
RUST_DOCKER_EXTRA=()
if [ -n "$MZD_CARGO_TARGET_DIR" ]; then
  mkdir -p "$MZD_CARGO_TARGET_DIR"
  RUST_DOCKER_EXTRA+=(-v "$MZD_CARGO_TARGET_DIR:/cargo-target" -e CARGO_TARGET_DIR=/cargo-target)
fi
docker run --rm \
  -v "$REPO_DIR:/work" \
  -v "$GREENLIGHT_SYSROOT_DIR:/scratch:ro" \
  -v "$GREENLIGHT_OUT_DIR:/preview" \
  -v "$GREENLIGHT_CARGO_REG_VOL:/usr/local/cargo/registry" \
  -v "$GREENLIGHT_CARGO_GIT_VOL:/usr/local/cargo/git" \
  ${RUST_DOCKER_EXTRA[@]+"${RUST_DOCKER_EXTRA[@]}"} \
  -e GREENLIGHT_STAGE_POSTDRIVE_STA="$GREENLIGHT_STAGE_POSTDRIVE_STA" \
  -e GREENLIGHT_FASTBOOT_PROFILE="$GREENLIGHT_FASTBOOT_PROFILE" \
  -e GREENLIGHT_ENABLE_OPENH264="$GREENLIGHT_ENABLE_OPENH264" \
  -e MZD_CARRIER_PREBUILT="$MZD_CARRIER_PREBUILT" \
  -e GREENLIGHT_OPTION_A2_PREBUILT="$GREENLIGHT_OPTION_A2_PREBUILT" \
  -e MZD_BOOT_PREBUILT="$MZD_BOOT_PREBUILT" \
  -e MZD_MZDD_PREBUILT="$MZD_MZDD_PREBUILT" \
  -e MZD_CARGO_OFFLINE="$MZD_CARGO_OFFLINE" \
  -e HOST_UID="$(id -u)" \
  -e HOST_GID="$(id -g)" \
  -w /work \
  "$GREENLIGHT_RUST_IMAGE" bash -c '
set -euo pipefail
export TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0 CARGO_INCREMENTAL=0
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER=arm-linux-gnueabihf-gcc
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUSTFLAGS="-C target-cpu=cortex-a9 -C debuginfo=0 --remap-path-prefix=/work=/mzd-kit --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/local/rustup=/rustup"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=rust-lld
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C target-cpu=cortex-a9 -C debuginfo=0 -C target-feature=+crt-static -C link-arg=-static --remap-path-prefix=/work=/mzd-kit --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/local/rustup=/rustup"

TGT="${CARGO_TARGET_DIR:-target}"
OFFLINE_FLAG=()
[ "${MZD_CARGO_OFFLINE:-0}" = "1" ] && OFFLINE_FLAG=(--offline)

cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-persist
cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-persist /preview/mzd-persist

if [ "${MZD_MZDD_PREBUILT:-0}" = "1" ]; then
  echo "Using explicitly staged prebuilt /preview/mzdd (skipping source rebuild)"
elif [ -f mzdd/crates/mzdd/Cargo.toml ]; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzdd --bin mzdd
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzdd /preview/mzdd
fi

if [ -f sdk/crates/mzdctl/Cargo.toml ]; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzdctl --bin mzdctl
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzdctl /preview/mzdctl
fi

if [ -f sdk/crates/mzd-check/Cargo.toml ]; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-check --bin mzd-check
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-check /preview/mzd-check
fi

if [ "${MZD_BOOT_PREBUILT:-0}" = "1" ]; then
  echo "Using explicitly staged prebuilt /preview/mzd-boot (skipping source rebuild)"
elif rustup target list --installed | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-musleabihf -p mzd-boot-cli --bin mzd-boot
  cp -f "${TGT}"/armv7-unknown-linux-musleabihf/release/mzd-boot /preview/mzd-boot
else
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-boot-cli --bin mzd-boot
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-boot /preview/mzd-boot
fi

rm -f /preview/mzd-carrier-gnu /preview/greenlight-boot-gnu
if [ "${MZD_CARRIER_PREBUILT:-0}" = "1" ]; then
  echo "Using explicitly staged prebuilt /preview/mzd-carrier (skipping source rebuild)"
elif rustup target list --installed | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-musleabihf -p mzd-carrier --bin mzd-carrier
  cp -f "${TGT}"/armv7-unknown-linux-musleabihf/release/mzd-carrier /preview/mzd-carrier
else
  echo "[WARN] armv7-unknown-linux-musleabihf unavailable; building dynamic glibc mzd-carrier (pass MZD_CARRIER_BIN=<musl-bin> for Stock 3.0.35 carrier!)" >&2
  cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release --target armv7-unknown-linux-gnueabihf -p mzd-carrier --bin mzd-carrier
  cp -f "${TGT}"/armv7-unknown-linux-gnueabihf/release/mzd-carrier /preview/mzd-carrier
fi

if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  if [ "${GREENLIGHT_OPTION_A2_PREBUILT:-0}" = "1" ]; then
    echo "Using explicitly staged prebuilt /preview/option-a2-ffx00 (skipping source rebuild)"
  elif [ -f boot/crates/mzd-option-a2-ffx00/Cargo.toml ] && rustup target list --installed | grep -Fx "armv7-unknown-linux-musleabihf" >/dev/null 2>&1; then
    cargo build --locked ${OFFLINE_FLAG[@]+"${OFFLINE_FLAG[@]}"} --release -p mzd-option-a2-ffx00 --target armv7-unknown-linux-musleabihf --bin option-a2-ffx00
    cp -f "${TGT}"/armv7-unknown-linux-musleabihf/release/option-a2-ffx00 /preview/option-a2-ffx00
  else
    echo "ERROR: --fastboot-emmc-boot1 requires static ARMv7 musl option-a2-ffx00 (no dynamic glibc fallback! Pass --option-a2-bin <MUSL_BIN> or install armv7-unknown-linux-musleabihf)." >&2
    exit 1
  fi
fi

if [ "${GREENLIGHT_ENABLE_OPENH264:-0}" = "1" ]; then
  INC=$(dirname $(dirname $(find /scratch /usr -name codec_api.h 2>/dev/null | head -n 1)))
  arm-linux-gnueabihf-g++ -O3 -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
    -ffile-prefix-map=/work=/mzd-kit -Wl,--build-id=none \
    -fno-exceptions -fno-rtti -Wall -Wextra -Werror -DMZD_ENABLE_OPENH264=1 -I"$INC" \
    bsp/daemons/mzd-vpu/mzd_vpu.cpp \
    -o /preview/mzd-vpu \
    -L/preview -l:libopenh264.so.7 -lpthread
else
  arm-linux-gnueabihf-g++ -Os -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
    -ffile-prefix-map=/work=/mzd-kit -Wl,--build-id=none \
    -fno-exceptions -fno-rtti -ffunction-sections -fdata-sections -Wl,--gc-sections -Wall -Wextra -Werror \
    bsp/daemons/mzd-vpu/mzd_vpu.cpp \
    -o /preview/mzd-vpu \
    -lpthread
fi
arm-linux-gnueabihf-gcc -std=c11 -O2 -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
  -ffile-prefix-map=/work=/mzd-kit -Wl,--build-id=none \
  -ffunction-sections -fdata-sections -Wl,--gc-sections -Wall -Wextra -Werror \
  bsp/daemons/mzd-cam/mzd_cam.c \
  -o /preview/mzd-cam
ls -lh /preview/mzd-boot /preview/mzd-carrier /preview/mzd-persist /preview/mzd-vpu /preview/mzd-cam $([ -f /preview/mzdd ] && echo /preview/mzdd) $([ -f /preview/mzdctl ] && echo /preview/mzdctl) $([ -f /preview/mzd-check ] && echo /preview/mzd-check)
'
}

