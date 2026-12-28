#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Single source of truth for zero-drift reproducible ARMv7-A hard-float & static
# musl daemon builds for mzd-kit (local macOS/Linux Docker + CI parity).
#
# Uses the pinned Bookworm builder (`bsp/docker/Dockerfile.rust-armhf`) with a
# content-hashed tag (`mzd-kit-armhf:<12-hex>`), Colima-safe named Cargo volumes,
# read-only source mounts (`/src:ro`), and zero writable host bind mounts.
#
# Usage:
#   ./scripts/build-armhf-bins.sh [OPTIONS]
#
# Options:
#   --targets <LIST|all>   Comma-separated targets (default: mzdd,mzdctl)
#                          Valid: mzdd, mzdctl, mzd-persist, mzd-check,
#                                 mzd-boot, mzd-carrier, option-a2-ffx00,
#                                 mzd-cam, mzd-vpu, or `all`
#   --out-dir <DIR>        Output directory for stripped, ABI-verified binaries
#                          and SHA256SUMS (default: dist/armhf-bins)
#   --max-glibc <VER>      Maximum allowed GLIBC VERNEED (default: 2.34)
#   --clean                Wipe cached ARMv7 target volume before building
#   --repro                Run 2 clean-target passes and verify byte-exact cmp
#   --ci                   Non-interactive strict CI mode
#   --clippy               Run ARMv7 workspace clippy (-D warnings)
#   --offline              Pass --offline to Cargo commands
#   --in-container         Execute directly inside the current container
#   -h, --help             Show this help message

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
DOCKERFILE="${REPO_DIR}/bsp/docker/Dockerfile.rust-armhf"

TARGETS="mzdd,mzdctl"
OUT_DIR="${REPO_DIR}/dist/armhf-bins"
MAX_GLIBC="2.34"
DO_CLEAN=0
DO_REPRO=0
DO_CI=0
DO_CLIPPY=0
DO_OFFLINE=0
IN_CONTAINER=0

ALL_TARGETS="mzdd,mzdctl,mzd-persist,mzd-check,mzd-boot,mzd-carrier,option-a2-ffx00,mzd-cam,mzd-vpu"

usage() {
  sed -n '2,28p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --targets)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "ERROR: --targets requires a value" >&2
        exit 2
      fi
      TARGETS="$2"
      shift 2
      ;;
    --out-dir)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "ERROR: --out-dir requires a directory path" >&2
        exit 2
      fi
      OUT_DIR="$2"
      shift 2
      ;;
    --max-glibc)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "ERROR: --max-glibc requires a version (e.g. 2.34)" >&2
        exit 2
      fi
      MAX_GLIBC="$2"
      shift 2
      ;;
    --clean)
      DO_CLEAN=1
      shift
      ;;
    --repro)
      DO_REPRO=1
      shift
      ;;
    --ci)
      DO_CI=1
      shift
      ;;
    --clippy)
      DO_CLIPPY=1
      shift
      ;;
    --offline)
      DO_OFFLINE=1
      shift
      ;;
    --in-container)
      IN_CONTAINER=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ "${TARGETS}" == "all" ]]; then
  TARGETS="${ALL_TARGETS}"
fi

# Validate target list fail-closed before touching Docker or volumes.
IFS=',' read -r -a TARGET_ARR <<< "${TARGETS}"
if [[ "${#TARGET_ARR[@]}" -eq 0 ]]; then
  echo "ERROR: empty --targets list" >&2
  exit 2
fi
for t in "${TARGET_ARR[@]}"; do
  case "${t}" in
    mzdd|mzdctl|mzd-persist|mzd-check|mzd-boot|mzd-carrier|option-a2-ffx00|mzd-cam|mzd-vpu)
      ;;
    *)
      echo "ERROR: unsupported target '${t}' (supported: ${ALL_TARGETS})" >&2
      exit 2
      ;;
  esac
done

sha256_file_12() {
  local f="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$f" | awk '{print substr($1,1,12)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$f" | awk '{print substr($1,1,12)}'
  else
    echo "ERROR: neither sha256sum nor shasum found on PATH" >&2
    return 1
  fi
}

reject_darwin_tmp_path() {
  local flag="$1"
  local raw="$2"
  [[ "$(uname -s)" == "Darwin" ]] || return 0
  local abs=""
  if [[ "${raw}" == /* ]]; then
    abs="${raw}"
  else
    abs="$(pwd -P)/${raw}"
  fi
  if command -v python3 >/dev/null 2>&1; then
    abs="$(python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "${abs}")"
  fi
  case "${abs}" in
    /tmp|/tmp/*|/private/tmp|/private/tmp/*)
      echo "ERROR: on macOS (Darwin/Colima), ${flag} cannot reside under /tmp or /private/tmp (${raw} -> ${abs}); use a path under \$HOME (e.g. dist/armhf-bins)" >&2
      exit 2
      ;;
  esac
}

verify_host_outputs() {
  local dir="$1"
  local f=""
  for t in "${TARGET_ARR[@]}"; do
    f="${dir}/${t}"
    if [[ ! -f "${f}" || -L "${f}" || ! -s "${f}" ]]; then
      echo "ERROR: expected non-empty regular non-symlink output binary missing: ${f}" >&2
      exit 1
    fi
  done
  f="${dir}/SHA256SUMS"
  if [[ ! -f "${f}" || -L "${f}" || ! -s "${f}" ]]; then
    echo "ERROR: expected non-empty regular non-symlink SHA256SUMS missing: ${f}" >&2
    exit 1
  fi
}

run_in_container_build() {
  local src_root="$1"
  local out_root="$2"
  local target_dir="$3"
  local offline_flag=()
  if [[ "${DO_OFFLINE}" -eq 1 ]]; then
    offline_flag=(--offline)
  fi

  export TZ=UTC
  export LC_ALL=C
  export SOURCE_DATE_EPOCH=0
  export CARGO_INCREMENTAL=0
  export CARGO_TARGET_DIR="${target_dir}"
  export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER="arm-linux-gnueabihf-gcc"
  export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_RUSTFLAGS="-C target-cpu=cortex-a9 -C debuginfo=0 --remap-path-prefix=${src_root}=/mzd-kit --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/local/rustup=/rustup"
  export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER="rust-lld"
  export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C target-cpu=cortex-a9 -C debuginfo=0 -C target-feature=+crt-static -C link-arg=-static --remap-path-prefix=${src_root}=/mzd-kit --remap-path-prefix=/usr/local/cargo=/cargo --remap-path-prefix=/usr/local/rustup=/rustup"

  mkdir -p "${out_root}" "${target_dir}"
  cd "${src_root}"

  if [[ "${DO_CLIPPY}" -eq 1 ]]; then
    echo "[build-armhf] Running ARMv7 workspace clippy (-D warnings)..."
    cargo clippy --locked ${offline_flag[@]+"${offline_flag[@]}"} \
      --workspace --all-targets \
      --target armv7-unknown-linux-gnueabihf -- -D warnings
  fi

  echo "[build-armhf] Building host mzd-check verifier..."
  cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --bin mzd-check
  local mzd_check="${target_dir}/debug/mzd-check"

  local t=""
  for t in "${TARGET_ARR[@]}"; do
    case "${t}" in
      mzdd)
        cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --release \
          --target armv7-unknown-linux-gnueabihf -p mzdd --bin mzdd
        cp -f "${target_dir}/armv7-unknown-linux-gnueabihf/release/mzdd" "${out_root}/mzdd"
        ;;
      mzdctl)
        cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --release \
          --target armv7-unknown-linux-gnueabihf -p mzdctl --bin mzdctl
        cp -f "${target_dir}/armv7-unknown-linux-gnueabihf/release/mzdctl" "${out_root}/mzdctl"
        ;;
      mzd-persist)
        cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --release \
          --target armv7-unknown-linux-gnueabihf -p mzd-persist --bin mzd-persist
        cp -f "${target_dir}/armv7-unknown-linux-gnueabihf/release/mzd-persist" "${out_root}/mzd-persist"
        ;;
      mzd-check)
        cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --release \
          --target armv7-unknown-linux-gnueabihf -p mzd-check --bin mzd-check
        cp -f "${target_dir}/armv7-unknown-linux-gnueabihf/release/mzd-check" "${out_root}/mzd-check"
        ;;
      mzd-boot)
        cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --release \
          --target armv7-unknown-linux-musleabihf -p mzd-boot-cli --bin mzd-boot
        cp -f "${target_dir}/armv7-unknown-linux-musleabihf/release/mzd-boot" "${out_root}/mzd-boot"
        ;;
      mzd-carrier)
        cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --release \
          --target armv7-unknown-linux-musleabihf -p mzd-carrier --bin mzd-carrier
        cp -f "${target_dir}/armv7-unknown-linux-musleabihf/release/mzd-carrier" "${out_root}/mzd-carrier"
        ;;
      option-a2-ffx00)
        cargo build --locked ${offline_flag[@]+"${offline_flag[@]}"} --release \
          --target armv7-unknown-linux-musleabihf -p mzd-option-a2-ffx00 --bin option-a2-ffx00
        cp -f "${target_dir}/armv7-unknown-linux-musleabihf/release/option-a2-ffx00" "${out_root}/option-a2-ffx00"
        ;;
      mzd-cam)
        arm-linux-gnueabihf-gcc -std=c11 -O2 -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
          "-ffile-prefix-map=${src_root}=/mzd-kit" -Wl,--build-id=none \
          -ffunction-sections -fdata-sections -Wl,--gc-sections -Wall -Wextra -Werror \
          bsp/daemons/mzd-cam/mzd_cam.c \
          -o "${out_root}/mzd-cam"
        ;;
      mzd-vpu)
        arm-linux-gnueabihf-g++ -Os -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard \
          "-ffile-prefix-map=${src_root}=/mzd-kit" -Wl,--build-id=none \
          -fno-exceptions -fno-rtti -ffunction-sections -fdata-sections -Wl,--gc-sections \
          -Wall -Wextra -Werror \
          bsp/daemons/mzd-vpu/mzd_vpu.cpp \
          -o "${out_root}/mzd-vpu" -lpthread
        ;;
    esac

    arm-linux-gnueabihf-strip --strip-all "${out_root}/${t}"
    chmod 0755 "${out_root}/${t}"

    case "${t}" in
      mzdd|mzd-persist|mzd-cam|mzd-vpu)
        "${mzd_check}" elf "${out_root}/${t}" --max-glibc "${MAX_GLIBC}" --layer1
        ;;
      mzd-boot|mzd-carrier|option-a2-ffx00)
        "${mzd_check}" elf "${out_root}/${t}" --max-glibc "${MAX_GLIBC}" --layer1
        if arm-linux-gnueabihf-readelf -lW "${out_root}/${t}" | grep -Fq "INTERP"; then
          echo "ERROR: static musl target '${t}' unexpectedly has PT_INTERP" >&2
          exit 1
        fi
        if arm-linux-gnueabihf-readelf -d "${out_root}/${t}" 2>/dev/null | grep -Fq "(NEEDED)"; then
          echo "ERROR: static musl target '${t}' unexpectedly has DT_NEEDED" >&2
          exit 1
        fi
        ;;
      mzdctl|mzd-check)
        "${mzd_check}" elf "${out_root}/${t}" --max-glibc "${MAX_GLIBC}"
        ;;
    esac
  done

  (
    cd "${out_root}"
    rm -f SHA256SUMS
    local sorted_targets=()
    while IFS= read -r item; do
      sorted_targets+=("${item}")
    done < <(printf '%s\n' "${TARGET_ARR[@]}" | LC_ALL=C sort -u)
    sha256sum "${sorted_targets[@]}" > SHA256SUMS
  )
}

if [[ "${IN_CONTAINER}" -eq 1 ]]; then
  for tool in cargo arm-linux-gnueabihf-gcc arm-linux-gnueabihf-g++ arm-linux-gnueabihf-strip arm-linux-gnueabihf-readelf sha256sum; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
      echo "ERROR: required container tool '${tool}' not found on PATH" >&2
      exit 1
    fi
  done

  T_START="$(date +%s)"
  if [[ "${DO_REPRO}" -eq 1 ]]; then
    echo "[build-armhf] Reproducibility mode: running 2 independent clean-target passes..."
    PASS1_OUT="/tmp/mzd-repro-out-1-$$"
    PASS2_OUT="/tmp/mzd-repro-out-2-$$"
    PASS1_TGT="/tmp/mzd-repro-tgt-1-$$"
    PASS2_TGT="/tmp/mzd-repro-tgt-2-$$"
    trap 'rm -rf "${PASS1_OUT}" "${PASS2_OUT}" "${PASS1_TGT}" "${PASS2_TGT}"' EXIT
    rm -rf "${PASS1_OUT}" "${PASS2_OUT}" "${PASS1_TGT}" "${PASS2_TGT}"

    run_in_container_build "${REPO_DIR}" "${PASS1_OUT}" "${PASS1_TGT}"
    # Only run clippy once on pass 1 to avoid redundant lint time on pass 2.
    DO_CLIPPY=0
    run_in_container_build "${REPO_DIR}" "${PASS2_OUT}" "${PASS2_TGT}"

    for t in "${TARGET_ARR[@]}"; do
      if ! cmp -s "${PASS1_OUT}/${t}" "${PASS2_OUT}/${t}"; then
        echo "ERROR: reproducibility mismatch on target '${t}' between pass 1 and pass 2!" >&2
        sha256sum "${PASS1_OUT}/${t}" "${PASS2_OUT}/${t}" >&2
        exit 1
      fi
    done
    if ! cmp -s "${PASS1_OUT}/SHA256SUMS" "${PASS2_OUT}/SHA256SUMS"; then
      echo "ERROR: SHA256SUMS mismatch between pass 1 and pass 2!" >&2
      exit 1
    fi
    mkdir -p "${OUT_DIR}"
    cp -f "${PASS1_OUT}/"* "${OUT_DIR}/"
    echo "[build-armhf] REPRO_CMP_OK: all ${#TARGET_ARR[@]} target(s) bit-for-bit identical across 2 clean passes"
  else
    TGT_DIR="${CARGO_TARGET_DIR:-/cargo-target}"
    if [[ "${DO_CLEAN}" -eq 1 ]]; then
      echo "[build-armhf] Cleaning target directory ${TGT_DIR}..."
      rm -rf "${TGT_DIR:?}/"*
    fi
    run_in_container_build "${REPO_DIR}" "${OUT_DIR}" "${TGT_DIR}"
  fi

  T_END="$(date +%s)"
  verify_host_outputs "${OUT_DIR}"
  echo "[build-armhf] Built ${#TARGET_ARR[@]} target(s) in $((T_END - T_START))s (ci=${DO_CI}):"
  cat "${OUT_DIR}/SHA256SUMS"
  exit 0
fi

# Host mode: orchestrate pinned Bookworm ARMv7 Docker builder with zero writable host mounts.
reject_darwin_tmp_path "--out-dir" "${OUT_DIR}"
if [[ -e "${OUT_DIR}" && ( -L "${OUT_DIR}" || ! -d "${OUT_DIR}" ) ]]; then
  echo "ERROR: --out-dir must be a real non-symlink directory: ${OUT_DIR}" >&2
  exit 1
fi
if ! command -v docker >/dev/null 2>&1; then
  echo "ERROR: docker CLI not found on PATH (pass --in-container inside Linux builder)" >&2
  exit 1
fi
if [[ ! -f "${DOCKERFILE}" ]]; then
  echo "ERROR: missing pinned ARMv7 Dockerfile: ${DOCKERFILE}" >&2
  exit 1
fi

DOCKERFILE_HASH="$(sha256_file_12 "${DOCKERFILE}")"
IMAGE_TAG="${MZD_ARMHF_IMAGE:-mzd-kit-armhf:${DOCKERFILE_HASH}}"

if ! docker image inspect "${IMAGE_TAG}" >/dev/null 2>&1; then
  echo "[build-armhf] Building pinned ARMv7 Docker image ${IMAGE_TAG} from bsp/docker/Dockerfile.rust-armhf..."
  docker build -f "${DOCKERFILE}" -t "${IMAGE_TAG}" "${REPO_DIR}/bsp/docker"
fi

if [[ "${DO_CLEAN}" -eq 1 && "${DO_REPRO}" -eq 0 ]]; then
  echo "[build-armhf] Removing cached Docker target volume mzd-kit-cargo-target-armhf..."
  docker volume rm -f mzd-kit-cargo-target-armhf >/dev/null 2>&1 || true
fi

INNER_ARGS=(
  --in-container
  --targets "${TARGETS}"
  --out-dir /tmp/mzd-out
  --max-glibc "${MAX_GLIBC}"
)
[[ "${DO_REPRO}" -eq 1 ]] && INNER_ARGS+=(--repro)
[[ "${DO_CI}" -eq 1 ]] && INNER_ARGS+=(--ci)
[[ "${DO_CLIPPY}" -eq 1 ]] && INNER_ARGS+=(--clippy)
[[ "${DO_OFFLINE}" -eq 1 ]] && INNER_ARGS+=(--offline)

CID=""
cleanup_container() {
  if [[ -n "${CID}" ]]; then
    docker rm -f "${CID}" >/dev/null 2>&1 || true
  fi
}
trap cleanup_container EXIT

T_HOST_START="$(date +%s)"
CID="$(docker create \
  -v "${REPO_DIR}:/src:ro" \
  -v "mzd-cargo-registry:/usr/local/cargo/registry" \
  -v "mzd-cargo-git:/usr/local/cargo/git" \
  -v "mzd-kit-cargo-target-armhf:/cargo-target" \
  -e CARGO_TARGET_DIR=/cargo-target \
  -w /src \
  "${IMAGE_TAG}" \
  /src/scripts/build-armhf-bins.sh "${INNER_ARGS[@]}")"

docker start -a "${CID}"

mkdir -p "${OUT_DIR}"
docker cp "${CID}:/tmp/mzd-out/." "${OUT_DIR}/"
verify_host_outputs "${OUT_DIR}"
T_HOST_END="$(date +%s)"
echo "[build-armhf] Exported binaries + SHA256SUMS to ${OUT_DIR} (total host elapsed: $((T_HOST_END - T_HOST_START))s, image: ${IMAGE_TAG})"
