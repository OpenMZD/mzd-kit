#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline verification test suite for mzd-boot Standalone OS-Agnostic Bootstrapper
# (Side-by-Side Compatible with Open Connect & 100% OS-Independent 0-Byte-Diff Revert)
#
# Runs 100% unprivileged on macOS and Linux (zero sudo, zero CMU hardware).
# Orchestrates 7 cohesive test modules under `boot/usb-bootstrapper/tests/lib/`:
#   01_static_and_hook.sh              — POSIX sh -n, zero-brick audit & hook runtime
#   02_cli_and_coresidency.sh          — install/verify/uninstall & Open Connect matrix
#   03_usb_builder_and_serial.sh       — pre-59 tweaks.sh, v74 run.sh/.up, serial & polish
#   04_drive2_1plug_ux.sh              — Drive #2 1-plug UX, jci-dialog & gated reboot
#   05_oem_prompt_http_and_basic.sh    — OEM Opera prompt lint, HTTP wire & core E2E
#   06_oem_prompt_recovery_and_retry.sh — setsid, MZD_RECOVERY resume & cold-boot retries
#   07_oem_prompt_js_and_stage2.sh     — Opera Dialog3Ctrl JS harness & Direct Stage 2

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
BS_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
HOOK="$BS_DIR/mzd-bootstrap-hook.sh"
HOOK_LIB="$BS_DIR/mzd-bootstrap-hook-lib.sh"
CLI="$BS_DIR/mzd-bootstrap.sh"
CLI_LIB="$BS_DIR/mzd-bootstrap-lib.sh"
USB_BUILDER="$BS_DIR/build-usb-bootstrapper.sh"
SERIAL_TOOL="$BS_DIR/serial-install.sh"
RUN_TPL="$BS_DIR/run.sh"
TWEAKS_TPL="$BS_DIR/tweaks.sh"
OEM_SH="$BS_DIR/mzd-oem-prompt.sh"
OEM_JS="$BS_DIR/mzd-oem-prompt.js"
OEM_MODULES=(
    "$BS_DIR/mzd-oem-prompt.sh"
    "$BS_DIR/mzd-oem-prompt-http.sh"
    "$BS_DIR/mzd-oem-prompt-bundle.sh"
    "$BS_DIR/mzd-oem-prompt-opera.sh"
    "$BS_DIR/mzd-oem-prompt-actions.sh"
)

PASS_COUNT=0
FAIL_COUNT=0

pass() {
    PASS_COUNT=$((PASS_COUNT + 1))
    echo "  [PASS] $1"
}

fail() {
    FAIL_COUNT=$((FAIL_COUNT + 1))
    echo "  [FAIL] $1" >&2
}

assert_eq() {
    if [ "$1" = "$2" ]; then
        pass "$3"
    else
        fail "$3 (expected '$2', got '$1')"
    fi
}

assert_contains() {
    if printf '%s\n' "$1" | grep -Fq -- "$2"; then
        pass "$3"
    else
        fail "$3 (missing '$2' in output)"
    fi
}

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mzd-bootstrap-test.XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

echo "=== mzd-boot Standalone OS-Agnostic Bootstrap Verification ==="

# shellcheck source=boot/usb-bootstrapper/tests/lib/01_static_and_hook.sh
. "${SCRIPT_DIR}/lib/01_static_and_hook.sh"
# shellcheck source=boot/usb-bootstrapper/tests/lib/02_cli_and_coresidency.sh
. "${SCRIPT_DIR}/lib/02_cli_and_coresidency.sh"
# shellcheck source=boot/usb-bootstrapper/tests/lib/03_usb_builder_and_serial.sh
. "${SCRIPT_DIR}/lib/03_usb_builder_and_serial.sh"
# shellcheck source=boot/usb-bootstrapper/tests/lib/04_drive2_1plug_ux.sh
. "${SCRIPT_DIR}/lib/04_drive2_1plug_ux.sh"
# shellcheck source=boot/usb-bootstrapper/tests/lib/05_oem_prompt_http_and_basic.sh
. "${SCRIPT_DIR}/lib/05_oem_prompt_http_and_basic.sh"
# shellcheck source=boot/usb-bootstrapper/tests/lib/06_oem_prompt_recovery_and_retry.sh
. "${SCRIPT_DIR}/lib/06_oem_prompt_recovery_and_retry.sh"
# shellcheck source=boot/usb-bootstrapper/tests/lib/07_oem_prompt_js_and_stage2.sh
. "${SCRIPT_DIR}/lib/07_oem_prompt_js_and_stage2.sh"

echo ""
echo "=== Summary: ${PASS_COUNT} passed, ${FAIL_COUNT} failed ==="
[ "$FAIL_COUNT" -eq 0 ]
