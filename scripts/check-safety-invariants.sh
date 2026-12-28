#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Unified 20-Check Fail-Closed Zero-Brick, BSP, HAL, Privacy & Build Safety Gate
#
# Combines all 7 boot/ zero-brick invariants with all 11 BSP/DTS/Kconfig/init/FMVSS111/DRM/
# double-compression/spawn-reaping invariants locally and in CI.
#
# Usage:
#   ./scripts/check-safety-invariants.sh [--root <repo_dir>] [--strict] [--fastboot-emmc-boot1]
#                                        [--zimage <path>] [--initrd <path>] [--skip-cargo]

set -euo pipefail

SCRIPT_SRC="${BASH_SOURCE[0]}"
while [[ -L "${SCRIPT_SRC}" ]]; do
  SCRIPT_DIR="$(cd -P "$(dirname "${SCRIPT_SRC}")" && pwd)"
  SCRIPT_LINK="$(readlink "${SCRIPT_SRC}")"
  case "${SCRIPT_LINK}" in
    /*) SCRIPT_SRC="${SCRIPT_LINK}" ;;
    *) SCRIPT_SRC="${SCRIPT_DIR}/${SCRIPT_LINK}" ;;
  esac
done
SCRIPT_DIR="$(cd -P "$(dirname "${SCRIPT_SRC}")" && pwd)"
ROOT_DIR="$(cd -P "${SCRIPT_DIR}/.." && pwd)"
SAFETY_PY_LIB_DIR="${SCRIPT_DIR}/lib"
SAFETY_LIB_DIR="${SAFETY_PY_LIB_DIR}/safety_gates"

ZIMAGE_PATH=""
INITRD_PATH=""
FASTBOOT_EMMC_BOOT1=0
SKIP_CARGO=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --root)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --root requires a non-empty directory path" >&2
        exit 2
      fi
      ROOT_DIR="$2"
      shift 2
      ;;
    --zimage)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --zimage requires a non-empty file path" >&2
        exit 2
      fi
      ZIMAGE_PATH="$2"
      shift 2
      ;;
    --initrd)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --initrd requires a non-empty file path" >&2
        exit 2
      fi
      INITRD_PATH="$2"
      shift 2
      ;;
    --fastboot-emmc-boot1)
      FASTBOOT_EMMC_BOOT1=1
      shift
      ;;
    --strict)
      shift
      ;;
    --skip-cargo)
      SKIP_CARGO=1
      shift
      ;;
    -h|--help)
      sed -n '2,10p' "${SCRIPT_SRC}"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

FAILURES=0
pass() { printf '  [PASS] %s\n' "$1"; }
fail() { printf '  [FAIL] %s\n' "$1" >&2; FAILURES=$((FAILURES + 1)); }

require_safety_dir() {
  local dir_path="$1"
  if [[ -L "${dir_path}" ]]; then
    echo "SAFETY GATE PREFLIGHT FAILED: safety module directory must not be a symlink: ${dir_path}" >&2
    exit 1
  fi
  if [[ ! -d "${dir_path}" ]]; then
    echo "SAFETY GATE PREFLIGHT FAILED: missing safety module directory: ${dir_path}" >&2
    exit 1
  fi
}

require_safety_file() {
  local file_path="$1"
  if [[ -L "${file_path}" ]]; then
    echo "SAFETY GATE PREFLIGHT FAILED: safety module must not be a symlink: ${file_path}" >&2
    exit 1
  fi
  if [[ ! -f "${file_path}" ]]; then
    echo "SAFETY GATE PREFLIGHT FAILED: missing safety module: ${file_path}" >&2
    exit 1
  fi
}

run_safety_python() {
  local mod="$1"
  shift
  local py_path="${SAFETY_LIB_DIR}/${mod}.py"
  if [[ -L "${py_path}" || ! -f "${py_path}" ]]; then
    echo "ERR:missing_or_symlink_safety_module:${py_path}"
    return 1
  fi
  python3 -I -B -c \
    'import importlib, sys; sys.path.insert(0, sys.argv.pop(1)); mod = importlib.import_module("safety_gates." + sys.argv.pop(1)); sys.exit(mod.main(sys.argv[1:]))' \
    "${SAFETY_PY_LIB_DIR}" "${mod}" "$@"
}

for tool in awk grep find sort; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "SAFETY GATE PREFLIGHT FAILED: required tool '${tool}' not found" >&2
    exit 1
  fi
done

require_safety_dir "${SAFETY_PY_LIB_DIR}"
require_safety_dir "${SAFETY_LIB_DIR}"
for req_mod in \
  repo_hygiene.sh \
  bsp_dts_kconfig.sh \
  source_audits.sh \
  layer_and_seam.sh \
  __init__.py \
  pid1_audit.py \
  cargo_lock.py \
  seam_contract.py \
  zimage_initrd.py; do
  require_safety_file "${SAFETY_LIB_DIR}/${req_mod}"
done

while IFS= read -r -d '' entry; do
  [[ -z "${entry}" ]] && continue
  entry_base="$(basename "${entry}")"
  case "${entry_base}" in
    repo_hygiene.sh|bsp_dts_kconfig.sh|source_audits.sh|layer_and_seam.sh|\
    __init__.py|pid1_audit.py|cargo_lock.py|seam_contract.py|zimage_initrd.py) ;;
    *)
      echo "SAFETY GATE PREFLIGHT FAILED: unexpected/unregistered entry in ${SAFETY_LIB_DIR}: ${entry_base}" >&2
      exit 1
      ;;
  esac
done < <(find "${SAFETY_LIB_DIR}" -mindepth 1 -maxdepth 1 -print0)

# shellcheck source=scripts/lib/safety_gates/repo_hygiene.sh
source "${SAFETY_LIB_DIR}/repo_hygiene.sh"
# shellcheck source=scripts/lib/safety_gates/bsp_dts_kconfig.sh
source "${SAFETY_LIB_DIR}/bsp_dts_kconfig.sh"
# shellcheck source=scripts/lib/safety_gates/source_audits.sh
source "${SAFETY_LIB_DIR}/source_audits.sh"
# shellcheck source=scripts/lib/safety_gates/layer_and_seam.sh
source "${SAFETY_LIB_DIR}/layer_and_seam.sh"

if [[ ! -d "${ROOT_DIR}" ]]; then
  echo "SAFETY GATE PREFLIGHT FAILED: root directory does not exist: ${ROOT_DIR}" >&2
  exit 1
fi
ROOT_DIR="$(cd "${ROOT_DIR}" && pwd)"

PROFILE_LABEL="sd-only"
[[ ${FASTBOOT_EMMC_BOOT1} -eq 1 ]] && PROFILE_LABEL="fastboot-emmc-boot1"
echo "=== mzd-kit Unified 20-Check Safety Gate (root: ${ROOT_DIR}, profile: ${PROFILE_LABEL}) ==="

CODE_DIRS=()
for d in boot bsp mzdd sdk scripts xtask; do
  [[ -d "${ROOT_DIR}/${d}" ]] && CODE_DIRS+=("${ROOT_DIR}/${d}")
done

SRC_SCAN_DIRS=()
for d in boot bsp mzdd sdk xtask; do
  [[ -d "${ROOT_DIR}/${d}" ]] && SRC_SCAN_DIRS+=("${ROOT_DIR}/${d}")
done

BSP_BOARD_DIR="${ROOT_DIR}/bsp/mazda-gen1"
KFRAG="${BSP_BOARD_DIR}/kernel.fragment"
KFRAG_FB="${BSP_BOARD_DIR}/kernel-fastboot.fragment"
CAM_C="${ROOT_DIR}/bsp/daemons/mzd-cam/mzd_cam.c"
VPU_CPP="${ROOT_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp"
RS_PROD_LIST=""
RS_PROD_LIST_READY=0

# Gate [14/20] stays inline so scripts/test-offline-init.sh (21w) can continue
# extracting the BusyBox 1.19 trap-linter awk block directly from this script.
gate_14_busybox_lint() {
  echo "[14/20] Target BusyBox POSIX sh -n, GNU-flag & BusyBox 1.19 static trap lint"
  local -a target_sh_files=()
  local f tsf rel first_line SH_HITS hit sh_lint_issues=0 sh_parser_label="sh"
  if [[ -d "${BSP_BOARD_DIR}/init" ]]; then
    while IFS= read -r f; do
      [[ -n "${f}" ]] && target_sh_files+=("${f}")
    done < <(find "${BSP_BOARD_DIR}/init" -maxdepth 1 -type f | sort)
  fi
  if [[ -d "${BSP_BOARD_DIR}/layers" ]]; then
    while IFS= read -r f; do
      [[ -n "${f}" ]] && target_sh_files+=("${f}")
    done < <(find "${BSP_BOARD_DIR}/layers" -type f -name '*.sh' | sort)
  fi
  if [[ -d "${ROOT_DIR}/boot/usb-bootstrapper" ]]; then
    while IFS= read -r f; do
      [[ -n "${f}" ]] && target_sh_files+=("${f}")
    done < <(find "${ROOT_DIR}/boot/usb-bootstrapper" -maxdepth 1 -type f -name '*.sh' | sort)
  fi
  if [[ ${#target_sh_files[@]} -eq 0 ]]; then
    fail "Fail-closed: 0 target POSIX scripts found in [14/20]"
    return 0
  fi
  if command -v busybox >/dev/null 2>&1 && busybox sh -c 'exit 0' >/dev/null 2>&1; then
    sh_parser_label="busybox sh"
  fi
  for tsf in "${target_sh_files[@]}"; do
    rel="${tsf#"${ROOT_DIR}/"}"
    first_line="$(head -n 1 "${tsf}" 2>/dev/null || true)"
    if [[ "${first_line}" != "#!/bin/sh" ]]; then
      fail "Target BusyBox script ${rel}:1 must start with '#!/bin/sh' (found: '${first_line}')"
      sh_lint_issues=$((sh_lint_issues + 1))
    fi
    if [[ "${sh_parser_label}" == "busybox sh" ]]; then
      busybox sh -n "${tsf}" 2>/dev/null || { fail "busybox sh -n failed: ${rel}"; sh_lint_issues=$((sh_lint_issues + 1)); }
    else
      sh -n "${tsf}" 2>/dev/null || { fail "sh -n failed: ${rel}"; sh_lint_issues=$((sh_lint_issues + 1)); }
    fi
    SH_HITS="$(awk '
      BEGIN { sq = sprintf("%c", 39); in_sq = 0; in_dq = 0 }
      {
        line = $0; n = length(line); code = ""; no_comment = ""; started_in_sq = in_sq
        for (i = 1; i <= n; i++) {
          ch = substr(line, i, 1)
          if (in_sq) { if (!started_in_sq) no_comment = no_comment ch; if (ch == sq) in_sq = 0; continue }
          if (in_dq) {
            no_comment = no_comment ch
            if (ch == "\\" && i < n) { i++; no_comment = no_comment substr(line, i, 1); continue }
            if (ch == "\"") in_dq = 0
            continue
          }
          if (ch == "\\" && i < n) { nxt = substr(line, i + 1, 1); code = code ch nxt; no_comment = no_comment ch nxt; i++; continue }
          if (ch == sq) { in_sq = 1; code = code " "; if (!started_in_sq) no_comment = no_comment ch; continue }
          if (ch == "\"") { in_dq = 1; code = code " "; no_comment = no_comment ch; continue }
          if (ch == "#") { prev = (i > 1) ? substr(line, i - 1, 1) : ""; if (i == 1 || prev ~ /[[:space:];|&()]/) break }
          code = code ch; no_comment = no_comment ch
        }
        if (code ~ /(^|[[:space:];|&()!])\[\[([[:space:]]|$)/) printf "%d:Bashism [[ ... ]]\n", NR
        if (code ~ /(^|[[:space:];|&()])(declare|typeset)[[:space:]]/) printf "%d:Bashism declare/typeset\n", NR
        if (code ~ /(^|[[:space:];|&()])function[[:space:]]+[A-Za-z_][A-Za-z0-9_]*/) printf "%d:Bashism function keyword\n", NR
        if (code ~ /(^|[[:space:];|&()])set[[:space:]]+([^|;&]*[[:space:]])?-[A-Za-z]*o[[:space:]]+pipefail([[:space:];|&()]|$)/) printf "%d:Bashism set -o pipefail\n", NR
        if (code ~ /(^|[[:space:];|&()])[A-Za-z_][A-Za-z0-9_]*\+?=\(/) printf "%d:Bashism array assignment\n", NR
        if (code ~ /<<</) printf "%d:Bashism here-string <<<\n", NR
        if (code ~ /(^|[^0-9])&>/) printf "%d:Bashism &> redirection\n", NR
        if (code ~ /(^|[[:space:];|&()\/])printf[[:space:]][^|;&]*[^0-9]1?>[[:space:]]*\/dev\/null([[:space:];|&()]|$)/ || no_comment ~ /(^|[[:space:];|&()\/])printf[[:space:]][^|;&]*[^0-9]1?>[[:space:]]*\/dev\/null([[:space:];|&()]|$)/) printf "%d:BusyBox 1.19 crash trap (printf stdout -> /dev/null)\n", NR
        if (no_comment ~ /[^0-9]1?>[[:space:]]*\/dev\/null[[:space:]]+2>&1[[:space:]]*&([^&]|$)/ || no_comment ~ /2>&1[[:space:]]+1?>[[:space:]]*\/dev\/null[[:space:]]*&([^&]|$)/ || no_comment ~ /[^0-9]1?>[[:space:]]*\/dev\/null[[:space:]]+2>[[:space:]]*\/dev\/null[[:space:]]*&([^&]|$)/) printf "%d:Dangerous detached >/dev/null 2>&1 & daemon launch (hides crash output / BusyBox 1.19 trap)\n", NR
        if (code ~ /(^|[[:space:];|&()\/])ps[[:space:]]+(aux|-ef|-eo)([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU ps flag\n", NR
        if (no_comment ~ /(^|[[:space:];|&()\/])date[[:space:]]+[^;|&]*%N/) printf "%d:BusyBox-incompatible GNU date %%N\n", NR
        if (code ~ /(^|[[:space:];|&()\/])grep[[:space:]]+-[A-Za-z]*P([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU grep -P\n", NR
        if (code ~ /(^|[[:space:];|&()\/])sed[[:space:]]+-[A-Za-z]*r([[:space:]]|$)/) printf "%d:GNU sed -r flag\n", NR
        if (code ~ /(^|[[:space:];|&()\/])find[[:space:]].*[[:space:]]-printf([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU find -printf\n", NR
        if (code ~ /(^|[[:space:];|&()\/])sort[[:space:]]+-[A-Za-z]*V([[:space:]]|$)/) printf "%d:BusyBox-incompatible GNU sort -V\n", NR
      }
    ' "${tsf}")"
    if [[ -n "${SH_HITS}" ]]; then
      while IFS= read -r hit; do
        [[ -z "${hit}" ]] && continue
        fail "BusyBox/POSIX lint violation in ${rel}:${hit%%:*}: ${hit#*:}"
        sh_lint_issues=$((sh_lint_issues + 1))
      done <<< "${SH_HITS}"
    fi
  done
  if [[ ${sh_lint_issues} -eq 0 ]]; then
    pass "All ${#target_sh_files[@]} target POSIX script(s) pass ${sh_parser_label} -n, BusyBox GNU-flag & 1.19 static trap lint"
  fi
}

gate_01_license_spdx
gate_02_flash_write_ban
gate_03_safe_rust_layout
gate_04_no_proprietary_blobs
gate_05_privacy_guard
gate_06_shell_syntax_and_hooks
gate_07_workspace_rust_and_ratchet
gate_08_dts_and_kernel_patches
gate_09_kconfig_locks
gate_10_glsl_shader_hygiene
gate_11_drm_devmem_rfc8032
gate_12_layer_decoupling
gate_13_fmvss_and_abi
gate_14_busybox_lint
gate_15_seam_contract
gate_16_boot_artifacts
gate_17_unreaped_spawn
gate_18_daemon_c_system_popen
gate_19_instant_now_sub
gate_20_layer1_zero_serde

echo "-------------------------------------------------------------------"
if [[ "${FAILURES}" -gt 0 ]]; then
  echo "SAFETY GATE FAILED: ${FAILURES} failure(s)." >&2
  exit 1
fi
echo "SAFETY GATE PASSED: 0 failures."
exit 0
