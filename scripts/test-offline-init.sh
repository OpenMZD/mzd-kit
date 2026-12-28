#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Greenlight OS — Offline Live-USB / mzd-boot Init, Settle, Supervisor & Fast-Connect Test Suite (#26)
#
# Runs 100% unprivileged on macOS and Linux (zero root, zero loop devices, zero bench hardware).

set -euo pipefail

_self="${BASH_SOURCE[0]}"
while [ -L "$_self" ]; do
    _dir="$(cd -P "$(dirname "$_self")" && pwd)"
    _target="$(readlink "$_self")"
    case "$_target" in
        /*) _self="$_target" ;;
        *) _self="${_dir}/${_target}" ;;
    esac
done
SCRIPT_DIR="$(cd -P "$(dirname "$_self")" && pwd)"
unset _self _dir _target

REPO_DIR="$(cd -P "${SCRIPT_DIR}/.." && pwd)"
INIT_DIR="${REPO_DIR}/bsp/mazda-gen1/init"
export INIT_DIR
INIT_ALL=("${INIT_DIR}/init" "${INIT_DIR}"/lib-init-*.sh)
FAST_ALL=("${INIT_DIR}/lib-identity.sh" "${INIT_DIR}"/lib-boot-*.sh)
RT_ALL=("${INIT_DIR}"/lib-runtime*.sh)
DIAG_ALL=("${INIT_DIR}/drive-diag.sh" "${INIT_DIR}"/lib-diag-*.sh)
BUILD_ALL=("${REPO_DIR}/bsp/scripts/build-base-image.sh" "${REPO_DIR}"/bsp/scripts/lib/base-image-*.sh)
for _src in "${INIT_ALL[@]}" "${FAST_ALL[@]}" "${RT_ALL[@]}" "${DIAG_ALL[@]}" "${BUILD_ALL[@]}"; do
    if [ ! -f "$_src" ]; then
        echo "ERROR: expected bsp source file not found: ${_src}" >&2
        exit 1
    fi
done
unset _src

OFFLINE_INIT_TESTS_DIR="${SCRIPT_DIR}/tests/offline_init"
OFFLINE_INIT_MODULES=(
    "01_static_syntax_and_parsing.sh"
    "02_carrier_settle_supervise_and_bt.sh"
    "03_drive2_and_drive3_camera_diag.sh"
    "04_drive4_to_drive6_camera_audio.sh"
    "05_drive7_wifi_channel_and_diag.sh"
    "06_fat32_persist_and_vdic_camera.sh"
    "07_dual_mode_init_and_base_bundle.sh"
    "08_path_a_mzb1_and_reboot_intents.sh"
    "09_driver_polish_and_cprxd_vault.sh"
    "10_path_a_p4_persist_and_stage1.sh"
    "11_slot_init_and_mesa_overlay.sh"
    "12_mesa_cache_and_cold_boot_probes.sh"
    "13_fast_boot_udhcpd_and_cprxd.sh"
    "14_pre_reveal_and_rolling_logs.sh"
    "15_mclk_ro_mounts_and_boot_timing.sh"
    "16_reveal_stall_and_wifi_telemetry.sh"
    "17_wifi_1hz_and_driver_state.sh"
    "18_busybox_lint_gnss_diag_and_ipc.sh"
)

if [ ! -d "${OFFLINE_INIT_TESTS_DIR}" ] || [ -L "${OFFLINE_INIT_TESTS_DIR}" ]; then
    echo "ERROR: test modules directory missing or symlinked: ${OFFLINE_INIT_TESTS_DIR}" >&2
    exit 1
fi
for _mod_name in "${OFFLINE_INIT_MODULES[@]}"; do
    _mod_path="${OFFLINE_INIT_TESTS_DIR}/${_mod_name}"
    if [ ! -f "${_mod_path}" ] || [ -L "${_mod_path}" ]; then
        echo "ERROR: required test module missing or symlinked: ${_mod_path}" >&2
        exit 1
    fi
done
for _disk_mod in "${OFFLINE_INIT_TESTS_DIR}"/*.sh; do
    if [ ! -f "${_disk_mod}" ] || [ -L "${_disk_mod}" ]; then
        echo "ERROR: unexpected non-regular or symlinked module entry: ${_disk_mod}" >&2
        exit 1
    fi
    _disk_base="$(basename "${_disk_mod}")"
    _registered=0
    for _mod_name in "${OFFLINE_INIT_MODULES[@]}"; do
        if [ "${_disk_base}" = "${_mod_name}" ]; then
            _registered=1
            break
        fi
    done
    if [ "${_registered}" -ne 1 ]; then
        echo "ERROR: unregistered test module in ${OFFLINE_INIT_TESTS_DIR}: ${_disk_base}" >&2
        exit 1
    fi
done
unset _mod_name _mod_path _disk_mod _disk_base _registered

PASS_COUNT=0
FAIL_COUNT=0

pass() { printf '  [PASS] %s\n' "$1"; PASS_COUNT=$((PASS_COUNT + 1)); }
fail() { printf '  [FAIL] %s\n' "$1" >&2; FAIL_COUNT=$((FAIL_COUNT + 1)); }

assert_eq() {
    local actual="$1" expected="$2" label="$3"
    if [ "$actual" = "$expected" ]; then
        pass "$label"
    else
        fail "$label (expected='$expected', actual='$actual')"
    fi
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/gl-offline-test.XXXXXX")"
cleanup_tmp_root() {
    local rc=$?
    rm -rf "$TMP_ROOT"
    exit "$rc"
}
trap cleanup_tmp_root EXIT

echo "=== Greenlight OS Offline Runtime Verification (#26) ==="

# shellcheck source=scripts/tests/offline_init/01_static_syntax_and_parsing.sh
source "${OFFLINE_INIT_TESTS_DIR}/01_static_syntax_and_parsing.sh"
# shellcheck source=scripts/tests/offline_init/02_carrier_settle_supervise_and_bt.sh
source "${OFFLINE_INIT_TESTS_DIR}/02_carrier_settle_supervise_and_bt.sh"
# shellcheck source=scripts/tests/offline_init/03_drive2_and_drive3_camera_diag.sh
source "${OFFLINE_INIT_TESTS_DIR}/03_drive2_and_drive3_camera_diag.sh"
# shellcheck source=scripts/tests/offline_init/04_drive4_to_drive6_camera_audio.sh
source "${OFFLINE_INIT_TESTS_DIR}/04_drive4_to_drive6_camera_audio.sh"
# shellcheck source=scripts/tests/offline_init/05_drive7_wifi_channel_and_diag.sh
source "${OFFLINE_INIT_TESTS_DIR}/05_drive7_wifi_channel_and_diag.sh"
# shellcheck source=scripts/tests/offline_init/06_fat32_persist_and_vdic_camera.sh
source "${OFFLINE_INIT_TESTS_DIR}/06_fat32_persist_and_vdic_camera.sh"
# shellcheck source=scripts/tests/offline_init/07_dual_mode_init_and_base_bundle.sh
source "${OFFLINE_INIT_TESTS_DIR}/07_dual_mode_init_and_base_bundle.sh"
# shellcheck source=scripts/tests/offline_init/08_path_a_mzb1_and_reboot_intents.sh
source "${OFFLINE_INIT_TESTS_DIR}/08_path_a_mzb1_and_reboot_intents.sh"
# shellcheck source=scripts/tests/offline_init/09_driver_polish_and_cprxd_vault.sh
source "${OFFLINE_INIT_TESTS_DIR}/09_driver_polish_and_cprxd_vault.sh"
# shellcheck source=scripts/tests/offline_init/10_path_a_p4_persist_and_stage1.sh
source "${OFFLINE_INIT_TESTS_DIR}/10_path_a_p4_persist_and_stage1.sh"
# shellcheck source=scripts/tests/offline_init/11_slot_init_and_mesa_overlay.sh
source "${OFFLINE_INIT_TESTS_DIR}/11_slot_init_and_mesa_overlay.sh"
# shellcheck source=scripts/tests/offline_init/12_mesa_cache_and_cold_boot_probes.sh
source "${OFFLINE_INIT_TESTS_DIR}/12_mesa_cache_and_cold_boot_probes.sh"
# shellcheck source=scripts/tests/offline_init/13_fast_boot_udhcpd_and_cprxd.sh
source "${OFFLINE_INIT_TESTS_DIR}/13_fast_boot_udhcpd_and_cprxd.sh"
# shellcheck source=scripts/tests/offline_init/14_pre_reveal_and_rolling_logs.sh
source "${OFFLINE_INIT_TESTS_DIR}/14_pre_reveal_and_rolling_logs.sh"
# shellcheck source=scripts/tests/offline_init/15_mclk_ro_mounts_and_boot_timing.sh
source "${OFFLINE_INIT_TESTS_DIR}/15_mclk_ro_mounts_and_boot_timing.sh"
# shellcheck source=scripts/tests/offline_init/16_reveal_stall_and_wifi_telemetry.sh
source "${OFFLINE_INIT_TESTS_DIR}/16_reveal_stall_and_wifi_telemetry.sh"
# shellcheck source=scripts/tests/offline_init/17_wifi_1hz_and_driver_state.sh
source "${OFFLINE_INIT_TESTS_DIR}/17_wifi_1hz_and_driver_state.sh"
# shellcheck source=scripts/tests/offline_init/18_busybox_lint_gnss_diag_and_ipc.sh
source "${OFFLINE_INIT_TESTS_DIR}/18_busybox_lint_gnss_diag_and_ipc.sh"

echo ""
echo "=== Summary: ${PASS_COUNT} passed, ${FAIL_COUNT} failed ==="
if [ "$FAIL_COUNT" -ne 0 ]; then
    exit 1
fi
