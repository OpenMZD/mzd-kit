#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Fail-closed consumer USB stick verifier for mzd-kit / Mazda Connect Gen-1.
#
# Strictly READ-ONLY: never creates, modifies, or deletes anything inside <USB_DIR>.
# Exits 0 ONLY when every consumer-readiness, integrity, ELF ABI, payload cap,
# bootstrapper, and cprxd BlueZ-DBus invariant passes!
#
# Usage:
#   scripts/verify-consumer-stick.sh <USB_DIR> [--allow-bench] [--allow-missing-zstd]
#                                    [--mzd-pack <BIN>] [--mzd-boot <BIN>]
#
# Checks enforced (fail-closed; implemented under scripts/lib/verify_stick/):
#   1. cmu-boot.toml (schema = 1) + [sha256] + root SHA256SUMS (all files regular,
#      non-symlink, no path traversal, exact SHA-256 match, rootfs.tar covered).
#   2. Zero bench/telnet cmdline flags (mzd.bench=1, greenlight.bench=1, etc.) in BOTH
#      cmu-boot.toml AND the raw DTB (/chosen/bootargs FDT parse + raw strings scan),
#      unless --allow-bench is explicitly passed.
#   3. mzd-carrier and option-a2-ffx00 (when present) are stripped static ARMv7 LE ELFs:
#      0 PT_INTERP, 0 DT_NEEDED, 0 .symtab/.debug_*, 0 __atomic_*_8 (pure Python ELF32).
#   4. mzd-bootstrap/ (when present): valid mzd-bootstrap/SHA256SUMS covering all 10 OEM
#      scripts, non-empty run.sh, 0-byte jci-autoupdate, exact 178-char Kenatia .up
#      trigger, zero stray *.up files, and no UNINSTALL_MZD_BOOTSTRAP marker.
#   5. cprxd BlueZ-DBus footgun killer: inspects rootfs.tar (and boot/rootfs.tar) and
#      initramfs / guest-initramfs*.cpio* (supporting multi-member concatenated CPIO +
#      gzip + xz + RFC 8878 zstd frames; fails closed if a zstd frame is encountered
#      and zstd is not installed, unless --allow-missing-zstd is passed). If cprxd is
#      present, FAILS CLOSED unless it is an ARMv7 LE ELF with DT_NEEDED libdbus-1.so.3
#      AND embeds BOTH ec884348-cd41-40a2-9727-575d50bf1fd3 AND bluez_profiles_ready.
#      Check the resolved WL128x NVS length in radio images and the early slot archive.
#   6. Payload caps & retired-bloat guard: Two-Stage Stage 1 MZD1 <= 256 KiB +
#      stage2-overlay <= 12 MiB (or Live-USB kernel+DTB <= 16 MiB, initramfs <= 64 MiB),
#      and ZERO retired `mzd_boot_initramfs` manifest keys or `mzd-boot-*.cpio*` files.
#   7. Cross-checks via `mzd-pack verify --dir` and `mzd-boot verify-bundle --boot-dir --json`
#      when explicitly provided or discovered on PATH.

set -euo pipefail

SCRIPT_SRC="${BASH_SOURCE[0]}"
while [ -L "${SCRIPT_SRC}" ]; do
  SCRIPT_DIR="$(cd -P "$(dirname "${SCRIPT_SRC}")" && pwd)"
  SCRIPT_LINK="$(readlink "${SCRIPT_SRC}")"
  case "${SCRIPT_LINK}" in
    /*) SCRIPT_SRC="${SCRIPT_LINK}" ;;
    *) SCRIPT_SRC="${SCRIPT_DIR}/${SCRIPT_LINK}" ;;
  esac
done
SCRIPT_DIR="$(cd -P "$(dirname "${SCRIPT_SRC}")" && pwd)"
VERIFY_LIB_DIR="${SCRIPT_DIR}/lib"

# Canonical vs retired CarPlay persistent vault paths enforced on /etc/mzd/services.d/cprxd.sh
# (cross-checked against bsp/daemons/mzd-persist and init by check-safety-invariants.sh).
CANONICAL_CARPLAY_VAULT="/var/lib/greenlight/carplay"
RETIRED_CARPLAY_VAULT="/var/lib/mzd/cprxd"

usage() {
  cat << 'EOF'
Usage:
  scripts/verify-consumer-stick.sh <USB_DIR> [OPTIONS]

Options:
  --allow-bench          Allow bench/telnet kernel cmdline tokens (mzd.bench=1, etc.)
  --allow-missing-zstd   Bypass fail-closed check when zstd is missing for .cpio.zst frames
  --require-zstd         Backwards-compatible alias for the default fail-closed zstd check
  --mzd-pack <BIN>       Explicit mzd-pack binary to run `mzd-pack verify --dir <USB_DIR>`
  --mzd-boot <BIN>       Explicit mzd-boot binary to run `mzd-boot verify-bundle --boot-dir <USB_DIR> --json`
  -h, --help             Show this help text
EOF
}

USB_DIR=""
ALLOW_BENCH=0
ALLOW_MISSING_ZSTD=0
MZD_PACK_BIN=""
MZD_PACK_EXPLICIT=0
MZD_BOOT_BIN=""
MZD_BOOT_EXPLICIT=0

while [ $# -gt 0 ]; do
  case "$1" in
    --allow-bench)
      ALLOW_BENCH=1
      shift
      ;;
    --allow-missing-zstd)
      ALLOW_MISSING_ZSTD=1
      shift
      ;;
    --require-zstd)
      ALLOW_MISSING_ZSTD=0
      shift
      ;;
    --mzd-pack)
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        echo "[FAIL] --mzd-pack requires a binary path" >&2
        exit 2
      fi
      MZD_PACK_BIN="$2"
      MZD_PACK_EXPLICIT=1
      shift 2
      ;;
    --mzd-boot)
      if [ $# -lt 2 ] || [ -z "$2" ]; then
        echo "[FAIL] --mzd-boot requires a binary path" >&2
        exit 2
      fi
      MZD_BOOT_BIN="$2"
      MZD_BOOT_EXPLICIT=1
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "[FAIL] Unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [ -n "${USB_DIR}" ]; then
        echo "[FAIL] Unexpected extra positional argument: $1" >&2
        usage >&2
        exit 2
      fi
      USB_DIR="$1"
      shift
      ;;
  esac
done

while [ $# -gt 0 ]; do
  if [ -n "${USB_DIR}" ]; then
    echo "[FAIL] Unexpected extra positional argument: $1" >&2
    usage >&2
    exit 2
  fi
  USB_DIR="$1"
  shift
done

if [ -z "${USB_DIR}" ]; then
  echo "[FAIL] Missing required <USB_DIR> argument" >&2
  usage >&2
  exit 2
fi

if ! command -v python3 >/dev/null 2>&1; then
  echo "[FAIL] python3 is required to run verify-consumer-stick.sh" >&2
  exit 1
fi

if [ ! -f "${VERIFY_LIB_DIR}/verify_stick/runner.py" ]; then
  echo "[FAIL] Missing verifier library: ${VERIFY_LIB_DIR}/verify_stick/runner.py" >&2
  exit 1
fi

echo "=== mzd-kit Consumer USB Stick Verifier (read-only) ==="
echo "Target: ${USB_DIR}"

PY_RC=0
python3 -I -B -c \
  "import sys; sys.path.insert(0, sys.argv.pop(1)); from verify_stick.runner import main; main()" \
  "${VERIFY_LIB_DIR}" \
  "${USB_DIR}" \
  "${ALLOW_BENCH}" \
  "${ALLOW_MISSING_ZSTD}" \
  "${CANONICAL_CARPLAY_VAULT}" \
  "${RETIRED_CARPLAY_VAULT}" || PY_RC=$?

EXT_FAIL=0
if [ -d "${USB_DIR}" ] && [ ! -L "${USB_DIR}" ]; then
  echo ""
  echo "[7/7] Optional CLI cross-checks (mzd-pack / mzd-boot)"

  if [ "${MZD_PACK_EXPLICIT}" -eq 1 ]; then
    if [ ! -x "${MZD_PACK_BIN}" ]; then
      echo "  [FAIL] --mzd-pack binary not executable: ${MZD_PACK_BIN}" >&2
      EXT_FAIL=1
    else
      if PACK_OUT="$("${MZD_PACK_BIN}" verify --dir "${USB_DIR}" 2>&1)"; then
        echo "  [PASS] mzd-pack verify --dir succeeded (${MZD_PACK_BIN})"
      else
        echo "  [FAIL] mzd-pack verify --dir failed (${MZD_PACK_BIN}): ${PACK_OUT}" >&2
        EXT_FAIL=1
      fi
    fi
  elif command -v mzd-pack >/dev/null 2>&1; then
    MZD_PACK_AUTO="$(command -v mzd-pack)"
    if PACK_OUT="$("${MZD_PACK_AUTO}" verify --dir "${USB_DIR}" 2>&1)"; then
      echo "  [PASS] mzd-pack verify --dir succeeded (${MZD_PACK_AUTO})"
    else
      echo "  [FAIL] mzd-pack verify --dir failed (${MZD_PACK_AUTO}): ${PACK_OUT}" >&2
      EXT_FAIL=1
    fi
  else
    echo "  [INFO] mzd-pack not on PATH (pass --mzd-pack <BIN> to enable)"
  fi

  if [ "${MZD_BOOT_EXPLICIT}" -eq 1 ]; then
    if [ ! -x "${MZD_BOOT_BIN}" ]; then
      echo "  [FAIL] --mzd-boot binary not executable: ${MZD_BOOT_BIN}" >&2
      EXT_FAIL=1
    else
      if BOOT_OUT="$("${MZD_BOOT_BIN}" verify-bundle --boot-dir "${USB_DIR}" --json 2>&1)"; then
        echo "  [PASS] mzd-boot verify-bundle --boot-dir --json succeeded (${MZD_BOOT_BIN})"
      else
        echo "  [FAIL] mzd-boot verify-bundle --boot-dir --json failed (${MZD_BOOT_BIN}): ${BOOT_OUT}" >&2
        EXT_FAIL=1
      fi
    fi
  elif command -v mzd-boot >/dev/null 2>&1; then
    MZD_BOOT_AUTO="$(command -v mzd-boot)"
    if BOOT_OUT="$("${MZD_BOOT_AUTO}" verify-bundle --boot-dir "${USB_DIR}" --json 2>&1)"; then
      echo "  [PASS] mzd-boot verify-bundle --boot-dir --json succeeded (${MZD_BOOT_AUTO})"
    else
      echo "  [FAIL] mzd-boot verify-bundle --boot-dir --json failed (${MZD_BOOT_AUTO}): ${BOOT_OUT}" >&2
      EXT_FAIL=1
    fi
  else
    echo "  [INFO] mzd-boot not on PATH (pass --mzd-boot <BIN> to enable)"
  fi
fi

if [ "${PY_RC}" -ne 0 ] || [ "${EXT_FAIL}" -ne 0 ]; then
  echo "OVERALL: FAIL (consumer stick NOT ready)" >&2
  exit 1
fi

echo "OVERALL: PASS (consumer stick 100% verified)"
exit 0
