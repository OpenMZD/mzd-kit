#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Fast, byte-preserving surgical patcher for mzd-kit-base-*.tar.zst bundles.
#
# Patches ARMv7 Layer-1 binaries (`--bins-dir`) and/or init scripts (`--init-dir`)
# directly into the bundle's `070701` newc CPIO initramfs, preserves every
# untouched entry (`/dev/*`, modes, symlinks, ordering), enforces the mandatory
# `mzdd` + `mzdctl` anti-skew guardrail, updates `manifest.json` + `SHA256SUMS`,
# and recompresses with exact CI `zstd -19 -T1` inside the pinned Bookworm
# container (`bsp/docker/Dockerfile.rust-armhf`).
#
# Usage:
#   ./scripts/patch-base-overlay.sh \
#     --base <mzd-kit-base.tar.zst> \
#     [--bins-dir <DIR>] \
#     [--init-dir <bsp/mazda-gen1/init>] \
#     --out <OUT.tar.zst> \
#     [--in-container]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
DOCKERFILE="${REPO_DIR}/bsp/docker/Dockerfile.rust-armhf"

BASE_TAR=""
BINS_DIR=""
INIT_DIR=""
OUT_TAR=""
IN_CONTAINER=0

usage() {
  sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --base)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "ERROR: --base requires a path" >&2
        exit 2
      fi
      BASE_TAR="$2"
      shift 2
      ;;
    --bins-dir)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "ERROR: --bins-dir requires a directory path" >&2
        exit 2
      fi
      BINS_DIR="$2"
      shift 2
      ;;
    --init-dir)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "ERROR: --init-dir requires a directory path" >&2
        exit 2
      fi
      INIT_DIR="$2"
      shift 2
      ;;
    --out)
      if [[ $# -lt 2 || -z "$2" ]]; then
        echo "ERROR: --out requires an output path" >&2
        exit 2
      fi
      OUT_TAR="$2"
      shift 2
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

if [[ -z "${BASE_TAR}" || -z "${OUT_TAR}" ]]; then
  echo "ERROR: --base and --out are required" >&2
  usage >&2
  exit 2
fi
if [[ -z "${BINS_DIR}" && -z "${INIT_DIR}" ]]; then
  echo "ERROR: supply at least one of --bins-dir or --init-dir" >&2
  usage >&2
  exit 2
fi
if [[ ! -f "${BASE_TAR}" || -L "${BASE_TAR}" ]]; then
  echo "ERROR: --base must be an existing regular non-symlink file: ${BASE_TAR}" >&2
  exit 1
fi
if [[ -n "${BINS_DIR}" && ( ! -d "${BINS_DIR}" || -L "${BINS_DIR}" ) ]]; then
  echo "ERROR: --bins-dir must be an existing non-symlink directory: ${BINS_DIR}" >&2
  exit 1
fi
if [[ -n "${INIT_DIR}" && ( ! -d "${INIT_DIR}" || -L "${INIT_DIR}" ) ]]; then
  echo "ERROR: --init-dir must be an existing non-symlink directory: ${INIT_DIR}" >&2
  exit 1
fi
if [[ -d "${OUT_TAR}" || -L "${OUT_TAR}" ]]; then
  echo "ERROR: --out must not be an existing directory or symlink: ${OUT_TAR}" >&2
  exit 1
fi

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
      echo "ERROR: on macOS (Darwin/Colima), ${flag} cannot reside under /tmp or /private/tmp (${raw} -> ${abs}); use a path under \$HOME" >&2
      exit 2
      ;;
  esac
}

if [[ "${IN_CONTAINER}" -eq 1 ]]; then
  PY_ARGS=(
    "${REPO_DIR}/scripts/lib/patch_base_cpio.py"
    --base "${BASE_TAR}"
    --out "${OUT_TAR}"
  )
  [[ -n "${BINS_DIR}" ]] && PY_ARGS+=(--bins-dir "${BINS_DIR}")
  [[ -n "${INIT_DIR}" ]] && PY_ARGS+=(--init-dir "${INIT_DIR}")
  python3 "${PY_ARGS[@]}"
  if [[ ! -f "${OUT_TAR}" || -L "${OUT_TAR}" || ! -s "${OUT_TAR}" ]]; then
    echo "ERROR: expected non-empty regular non-symlink output bundle missing: ${OUT_TAR}" >&2
    exit 1
  fi
  exit 0
fi

reject_darwin_tmp_path "--base" "${BASE_TAR}"
reject_darwin_tmp_path "--out" "${OUT_TAR}"
[[ -n "${BINS_DIR}" ]] && reject_darwin_tmp_path "--bins-dir" "${BINS_DIR}"
[[ -n "${INIT_DIR}" ]] && reject_darwin_tmp_path "--init-dir" "${INIT_DIR}"

if ! command -v docker >/dev/null 2>&1; then
  echo "ERROR: docker CLI not found on PATH (pass --in-container when running inside Linux builder)" >&2
  exit 1
fi
if [[ ! -f "${DOCKERFILE}" ]]; then
  echo "ERROR: missing pinned ARMv7 Dockerfile: ${DOCKERFILE}" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  DOCKERFILE_HASH="$(sha256sum "${DOCKERFILE}" | awk '{print substr($1,1,12)}')"
elif command -v shasum >/dev/null 2>&1; then
  DOCKERFILE_HASH="$(shasum -a 256 "${DOCKERFILE}" | awk '{print substr($1,1,12)}')"
else
  echo "ERROR: neither sha256sum nor shasum found on PATH" >&2
  exit 1
fi
IMAGE_TAG="${MZD_ARMHF_IMAGE:-mzd-kit-armhf:${DOCKERFILE_HASH}}"

if ! docker image inspect "${IMAGE_TAG}" >/dev/null 2>&1; then
  echo "[patch-base] Building pinned Bookworm container image ${IMAGE_TAG}..."
  docker build -f "${DOCKERFILE}" -t "${IMAGE_TAG}" "${REPO_DIR}/bsp/docker"
fi

BASE_NAME="$(basename "${BASE_TAR}")"
OUT_NAME="$(basename "${OUT_TAR}")"

PY_INNER_ARGS=(
  python3 /src/scripts/lib/patch_base_cpio.py
  --base "/tmp/patch-in/${BASE_NAME}"
  --out "/tmp/patch-out/${OUT_NAME}"
)
[[ -n "${BINS_DIR}" ]] && PY_INNER_ARGS+=(--bins-dir /tmp/patch-in/bins)
[[ -n "${INIT_DIR}" ]] && PY_INNER_ARGS+=(--init-dir /tmp/patch-in/init)

CID=""
cleanup_container() {
  if [[ -n "${CID}" ]]; then
    docker rm -f "${CID}" >/dev/null 2>&1 || true
  fi
}
trap cleanup_container EXIT

T_START="$(date +%s)"
# Create container with zero writable host mounts; stage inputs via docker cp
# (Darwin /tmp & /private/tmp paths are rejected up front by reject_darwin_tmp_path).
CID="$(docker create \
  -v "${REPO_DIR}:/src:ro" \
  -w /src \
  "${IMAGE_TAG}" \
  "${PY_INNER_ARGS[@]}")"

# Ensure staging directories exist inside the stopped container before copying.
STAGE_TMP="$(mktemp -d "${TMPDIR:-/tmp}/mzd-patch-stage.XXXXXX")"
trap 'rm -rf "${STAGE_TMP}"; cleanup_container' EXIT
mkdir -p "${STAGE_TMP}/patch-in" "${STAGE_TMP}/patch-out"
cp -f "${BASE_TAR}" "${STAGE_TMP}/patch-in/${BASE_NAME}"
if [[ -n "${BINS_DIR}" ]]; then
  mkdir -p "${STAGE_TMP}/patch-in/bins"
  cp -RP "${BINS_DIR}/." "${STAGE_TMP}/patch-in/bins/"
fi
if [[ -n "${INIT_DIR}" ]]; then
  mkdir -p "${STAGE_TMP}/patch-in/init"
  cp -RP "${INIT_DIR}/." "${STAGE_TMP}/patch-in/init/"
fi

docker cp "${STAGE_TMP}/patch-in" "${CID}:/tmp/patch-in"
docker cp "${STAGE_TMP}/patch-out" "${CID}:/tmp/patch-out"
rm -rf "${STAGE_TMP}"

docker start -a "${CID}"

OUT_PARENT="$(dirname "${OUT_TAR}")"
mkdir -p "${OUT_PARENT}"
docker cp "${CID}:/tmp/patch-out/${OUT_NAME}" "${OUT_TAR}"
if [[ ! -f "${OUT_TAR}" || -L "${OUT_TAR}" || ! -s "${OUT_TAR}" ]]; then
  echo "ERROR: expected non-empty regular non-symlink output bundle missing: ${OUT_TAR}" >&2
  exit 1
fi
T_END="$(date +%s)"
echo "[patch-base] Patched bundle written to ${OUT_TAR} in $((T_END - T_START))s (image: ${IMAGE_TAG})"
