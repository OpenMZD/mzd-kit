#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Section 9c-7..9c-14: OEM prompt setsid, MZD_RECOVERY resume & cold-boot retries
# Sourced by boot/usb-bootstrapper/tests/test-mzd-bootstrap.sh.

# 9c-7: Detached setsid mode returns immediately without blocking jci-autoupdate & invokes Opera dbus-send!
P4_DBUS_LOG="$TMP_ROOT/p4-dbus.log"
P4_MOCK_DBUS="$TMP_ROOT/p4-mock-dbus-send"
P4_MOCK_TCPSVD="$TMP_ROOT/p4-mock-tcpsvd"
P4_MOCK_SOCK="$P4_ROOT_E2E/tmp/dbus_hmi_socket"
: > "$P4_MOCK_SOCK"
cat > "$P4_MOCK_DBUS" << EOF
#!/bin/sh
printf 'DBUS: %s\n' "\$*" >> "$P4_DBUS_LOG"
exit 0
EOF
cat > "$P4_MOCK_TCPSVD" << 'EOF'
#!/bin/sh
# Mock tcpsvd: immediately write choice=cancel into the handler's workdir and exit cleanly.
while [ $# -gt 0 ]; do
    if [ "$1" = "--http-handler-only" ] && [ -d "${2:-}" ]; then
        printf 'cancel\n' > "$2/choice"
        break
    fi
    shift
done
sleep 1
exit 0
EOF
chmod 755 "$P4_MOCK_DBUS" "$P4_MOCK_TCPSVD"

: > "$P4_DBUS_LOG"
OUT_P4_DET=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-det" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-det" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_OEM_DBUS_SEND="$P4_MOCK_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_MOCK_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=1 \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_DET" "OEM_PROMPT_LAUNCH: mode=detached_setsid" "Phase 4: run.sh detaches via setsid so jci-autoupdate never blocks"
# Wait briefly (up to 4s) for detached child to invoke mock dbus-send and clean up lock
det_w=0
while [ "$det_w" -lt 40 ]; do
    [ -s "$P4_DBUS_LOG" ] && [ ! -d "$TMP_ROOT/p4-lock-det" ] && break
    sleep 0.1 2>/dev/null || sleep 1
    det_w=$((det_w + 1))
done
assert_contains "$(cat "$P4_DBUS_LOG")" "com.jci.opera_IHU_PRIMARY.Navigate" "Phase 4: detached session delivers prompt via com.jci.opera_IHU_PRIMARY.Navigate"
assert_contains "$(cat "$P4_DBUS_LOG")" "http://127.0.0.1:15567/prompt.js?t=" "Phase 4: Navigate injects tokenized localhost prompt.js"
assert_eq "$([ -d "$TMP_ROOT/p4-lock-det" ] && echo 1 || echo 0)" "0" "Phase 4: detached session cleanly releases atomic lock on exit"

# 9c-8 (P1-3): Failing tcpsvd aborts fail-closed BEFORE dbus-send and releases lock immediately (no 120s hang)!
P4_FAIL_TCPSVD="$TMP_ROOT/p4-fail-tcpsvd"
cat > "$P4_FAIL_TCPSVD" << 'EOF'
#!/bin/sh
exit 1
EOF
chmod 755 "$P4_FAIL_TCPSVD"
: > "$P4_DBUS_LOG"
OUT_P4_BIND_FAIL=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-bfail" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-bfail" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_DBUS_SEND="$P4_MOCK_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_FAIL_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=1 \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_BIND_FAIL" "OEM_PROMPT_ABORT: tcpsvd_failed_to_bind" "Phase 4 (P1-3): dead tcpsvd aborts fail-closed before dbus-send"
assert_eq "$(wc -l < "$P4_DBUS_LOG" | tr -d ' \t\r\n')" "0" "Phase 4 (P1-3): dead tcpsvd never sends Opera Navigate"
assert_eq "$([ -d "$TMP_ROOT/p4-lock-bfail" ] && echo 1 || echo 0)" "0" "Phase 4 (P1-3): dead tcpsvd releases lock immediately"

# 9c-9 & 9c-10: Legacy non-Two-Stage sticks (no stage1_bin/stage2_overlay/kexec_module) fall back
# cleanly to Mode A Live-USB install (never invoke retired Split-TOOB `path-a-install` or
# `mzd_boot.confirm_install=1` inside Stock)!
P4_MBR_IMG="$TMP_ROOT/p4-mock-mbr.bin"
P4_P1_DIR="$TMP_ROOT/p4-mock-p1"
P4_P3_DIR="$TMP_ROOT/p4-mock-p3"
mkdir -p "$P4_P1_DIR" "$P4_P3_DIR"
printf 'MBR512' > "$P4_MBR_IMG"
cat > "$P4_USB/option-a2-ffx00" << EOF
#!/bin/sh
printf 'A2: %s\n' "\$*" >> "$P4_A2_LOG"
case "\${1:-}" in
    path-a-uninstall)
        echo "PATH_A_UNINSTALL_OK: resumed=uninstall_sector0_restored boot1_scrubbed=1 recovery_cleaned=1"
        exit 0
        ;;
esac
exit 0
EOF
chmod 755 "$P4_USB/option-a2-ffx00"
: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
rm -rf "$P4_USB/MZD_RECOVERY"
OUT_P4_PAI=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-pai" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-pai" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_PAI" "OEM_PROMPT_DONE: action=install mode=live-usb status=ok" "Phase 4 non-Two-Stage stick: falls back cleanly to Mode A live-usb install"
if ! grep -Fq "path-a-install" "$P4_A2_LOG"; then
    pass "Phase 4 Path A: never runs option-a2-ffx00 path-a-install inside live Stock"
else
    fail "Phase 4 Path A: unexpectedly ran option-a2-ffx00 path-a-install inside Stock!"
fi
rm -rf "$P4_USB/MZD_RECOVERY"

# 9c-11: MZD_RECOVERY/ Stock automatic resume detection (both scratch-only Uninstall resume & Install resume + /ping progress!)
P4_REC_USB="$TMP_ROOT/p4-recovery-only-usb"
mkdir -p "$P4_REC_USB/MZD_RECOVERY"
cp -R "$P4_USB/mzd-bootstrap" "$P4_REC_USB/mzd-bootstrap"
cp -f "$P4_USB/option-a2-ffx00" "$P4_REC_USB/option-a2-ffx00"
# Notice: ZERO cmu-boot.toml and ZERO mzd-carrier on P4_REC_USB (plain scratch USB stick)!
cat > "$P4_REC_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "uninstall"
stage = "uninstall_sector0_restored"
os_name = "Greenlight 0.4.0"
EOF
: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_RES_MOV=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-mov" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-mov" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_MOCK_MOVING=1 \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_REC_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_RES_MOV" '"ok":false,"title":"Vehicle must be parked"' "Phase 4 Resume: /choose?a=resume enforces parked interlock (m=1 refused)"
assert_eq "$(wc -l < "$P4_A2_LOG" | tr -d ' \t\r\n')" "0" "Phase 4 Resume: refused moving resume runs zero flash commands"

OUT_P4_RES_UN=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-un" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-un" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_REC_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_RES_UN" "OEM_RECOVERY_DETECTED: op=uninstall stage=uninstall_sector0_restored os=Greenlight 0.4.0" "Phase 4 Resume: auto-detects interrupted uninstall journal on scratch-only USB (zero cmu-boot.toml)"
assert_contains "$OUT_P4_RES_UN" "OEM_PROMPT_DONE: action=resume op=uninstall status=ok" "Phase 4 Resume: completes interrupted Option 2A uninstall cleanly"
assert_contains "$(cat "$P4_A2_LOG")" "A2: path-a-uninstall --target $P4_MOCK_FFX00 --mbr-dev $P4_MBR_IMG" "Phase 4 Resume: invokes option-a2-ffx00 path-a-uninstall"
assert_eq "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Phase 4 Resume: triggers single reboot after uninstall resume"

# Interrupted install journal on a non-Two-Stage USB stick fails closed (legacy Split-TOOB inline
# path-a-install is permanently retired; Two-Stage install resume is tested in 9d-3 below).
mkdir -p "$P4_USB/MZD_RECOVERY"
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "install"
stage = "install_mbr_patched"
os_name = "Greenlight 0.5.0"
EOF
: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
P4_RES_IN_RC=0
OUT_P4_RES_IN=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-in" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-in" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=resume \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_OEM_MBR_TARGET="$P4_MBR_IMG" \
    MZD_OEM_P1_DIR="$P4_P1_DIR" \
    MZD_OEM_P3_DIR="$P4_P3_DIR" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E" 2>&1
) || P4_RES_IN_RC=$?
assert_eq "$([ "$P4_RES_IN_RC" -ne 0 ] && echo 1 || echo 0)" "1" "Phase 4 Resume: non-Two-Stage install resume fails closed (Split-TOOB retired)"
assert_contains "$OUT_P4_RES_IN" "OEM_RESUME_ABORT: two_stage_payloads_required" "Phase 4 Resume: non-Two-Stage install resume emits explicit two_stage_payloads_required abort"
assert_eq "$(wc -l < "$P4_A2_LOG" | tr -d ' \t\r\n')" "0" "Phase 4 Resume: non-Two-Stage install resume never invokes retired option-a2-ffx00 path-a-install"

# Completed journal (`stage = "completed"`) is ignored cleanly (enters normal USB menu, not resume)!
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "install"
stage = "completed"
os_name = "Greenlight 0.5.0"
EOF
OUT_P4_RES_DONE=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-res-done" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-done" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
if printf '%s' "$OUT_P4_RES_DONE" | grep -Fq "OEM_RECOVERY_DETECTED:"; then
    fail "Phase 4 Resume: completed journal unexpectedly triggered resume!"
else
    pass "Phase 4 Resume: completed journal (stage=completed) stays in normal USB prompt"
fi

# P2-1: Malformed/corrupt `stage` in `journal.toml` is strictly rejected (never interpolated into JSON)
cat > "$P4_USB/MZD_RECOVERY/journal.toml" << 'EOF'
schema = 1
operation = "uninstall"
stage = "bad\stage_unknown"
os_name = "Greenlight 0.4.0"
EOF
OUT_P4_RES_BAD=$(
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-res-bad" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
if printf '%s' "$OUT_P4_RES_BAD" | grep -Fq "OEM_RECOVERY_DETECTED:"; then
    fail "Phase 4 Resume (P2-1): malformed stage unexpectedly triggered resume!"
else
    pass "Phase 4 Resume (P2-1): malformed/unknown journal stage strictly ignored"
fi
rm -rf "$P4_USB/MZD_RECOVERY" "$P4_USB/rootfs"

# P1-1: Failing `Try` MUST NOT create `$WORK_DIR/rebooting` (would permanently lock Opera overlay!)
P4_TRY_FAIL_WORK="$TMP_ROOT/p4-try-fail-work"
mkdir -p "$P4_TRY_FAIL_WORK"
P4_TRY_FAIL_MARKER="$TMP_ROOT/p4-try-saw-rebooting"
rm -f "$P4_TRY_FAIL_MARKER"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier.bak"
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
if [ "\$1" = "boot" ]; then
    if [ -e "${P4_TRY_FAIL_WORK}/rebooting" ]; then
        echo "SAW_REBOOTING" > "${P4_TRY_FAIL_MARKER}"
    fi
    echo "CARRIER_BOOT_DEFERRED_REVERSE"
    exit 13
fi
exit 1
EOF
chmod +x "$P4_USB/mzd-carrier"
TRY_FAIL_RC=0
OUT_P4_TRY_FAIL=$(
    MZD_OEM_MOCK_CHOICE=try \
    MZD_OEM_MOCK_MOVING=0 \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --work-dir "$P4_TRY_FAIL_WORK" \
        --prompt-js "$OEM_JS" 2>&1
) || TRY_FAIL_RC=$?
mv -f "$TMP_ROOT/p4-carrier.bak" "$P4_USB/mzd-carrier"
if [ "$TRY_FAIL_RC" -eq 13 ] && [ ! -e "$P4_TRY_FAIL_MARKER" ] \
    && printf '%s' "$OUT_P4_TRY_FAIL" | grep -Fq "CARRIER_BOOT_DEFERRED_REVERSE"; then
    pass "Phase 4 Try (P1-1): failing/deferred Try never stamps rebooting (no Opera overlay deadlock)"
else
    fail "Phase 4 Try (P1-1): rc=$TRY_FAIL_RC saw_rebooting=$([ -e "$P4_TRY_FAIL_MARKER" ] && echo yes || echo no)"
fi

# Legacy 2-hop Linux 7 <-> Stock 3.0.35 juggling & Split-TOOB confirm/inline-install are
# permanently retired (Direct Stage 2 Install & Resume are verified in 9c-6 & 9d-1..3).
if ! grep -Fq 'stage_pid1_helper_handoff_and_kexec' "${OEM_MODULES[@]}" \
    && ! grep -Fq 'pending-pid1.env' "${OEM_MODULES[@]}" \
    && ! grep -Fq 'OEM_PID1_HANDOFF_' "${OEM_MODULES[@]}" \
    && ! grep -Fq 'stage_confirm_install_handoff_and_kexec' "${OEM_MODULES[@]}" \
    && ! grep -Fq 'stage_file_reuse_if_matching' "${OEM_MODULES[@]}" \
    && ! grep -Fq 'prepare_install_kernel_dtb' "${OEM_MODULES[@]}" \
    && ! grep -Fq 'mzd_boot_initramfs' "${OEM_MODULES[@]}" \
    && ! grep -Fq 'path-a-install' "${OEM_MODULES[@]}"; then
    pass "Wave 9B-1: legacy Split-TOOB/Linux-7-confirm/pending-pid1 juggling permanently retired from mzd-oem-prompt*.sh"
else
    fail "Wave 9B-1: stale Split-TOOB/Linux-7-confirm/pending-pid1 references remain in mzd-oem-prompt*.sh"
fi
rm -rf "$P4_USB/MZD_RECOVERY"

# Live `/ping` streams `progress.json` cleanly when present
printf '{"phase":"Backing up Mazda system","pct":42,"eta":"About 2 min remaining","multiMinute":true}\n' > "$P4_HTTP_WORK/progress.json"
RESP_PING_PROG=$(printf 'GET /ping?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_PING_PROG" '"progress":{"phase":"Backing up Mazda system","pct":42,"eta":"About 2 min remaining","multiMinute":true}' "Phase 4 HTTP: /ping streams live progress.json to Opera Dialog3Ctrl"
rm -f "$P4_HTTP_WORK/progress.json"

# 9c-11: BusyBox 1.19 `printf >/dev/null == 1` resilience across log_msg, run.sh, mzd-bootstrap.sh & hook
rm -f "$P4_HTTP_WORK/js_fetched"
RESP_JS_BAD=$(printf 'GET /prompt.js?t=00000000000000000000000000000000 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_JS_BAD" "403 Forbidden" "Phase 4 HTTP: /prompt.js bad token returns 403"
assert_eq "$([ -e "$P4_HTTP_WORK/js_fetched" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP: bad-token /prompt.js never stamps js_fetched"
RESP_JS_OK=$(printf 'GET /prompt.js?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_JS_OK" "200 OK" "Phase 4 HTTP: valid /prompt.js returns 200 OK"
assert_eq "$([ -f "$P4_HTTP_WORK/js_fetched" ] && echo 1 || echo 0)" "1" "Phase 4 HTTP: valid /prompt.js stamps js_fetched"
rm -f "$P4_HTTP_WORK/js_fetched"

P4_BB_LOG="$TMP_ROOT/p4-bb119-ram.log"
P4_BB_LAST_LOG="$TMP_ROOT/p4-bb119-last.log"
rm -f "$P4_BB_LOG" "$P4_BB_LAST_LOG"
P4_BB_OEM_FN=$(awk '/^log_msg\(\)/{p=1} p{print} p && /^\}/{exit}' "$OEM_SH")
P4_BB_RUN_FN=$(awk '/^log_msg\(\)/{p=1} p{print} p && /^\}/{exit}' "$P4_USB/mzd-bootstrap/run.sh")
if sh -c "
    set -eu
    RAM_LOG='${P4_BB_LOG}'
    LAST_RAM_LOG='${P4_BB_LAST_LOG}'
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_OEM_FN}
    log_msg 'BB119_OEM_SURVIVED'
" >/dev/null 2>&1 \
    && grep -Fxq "BB119_OEM_SURVIVED" "$P4_BB_LOG" \
    && grep -Fxq "BB119_OEM_SURVIVED" "$P4_BB_LAST_LOG" \
    && sh -c "
    set -eu
    RAM_LOG='${P4_BB_LOG}'
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_RUN_FN}
    log_msg 'BB119_RUN_SURVIVED'
" >/dev/null 2>&1 \
    && grep -Fxq "BB119_RUN_SURVIVED" "$P4_BB_LOG"; then
    pass "BusyBox 1.19 guard: log_msg in mzd-oem-prompt.sh & run.sh persists to RAM_LOG/LAST_RAM_LOG and survives printf rc=1 under set -eu"
else
    fail "BusyBox 1.19 guard: log_msg aborted or lost RAM_LOG/LAST_RAM_LOG under printf rc=1"
fi

P4_BB_BAK_FN=$(awk '/^resolve_existing_backup\(\)/{p=1} p{print} p && /^\}/{exit}' "$CLI")
P4_BB_CAR_FN=$(awk '/^resolve_usb_carrier_bin\(\)/{p=1} p{print} p && /^\}/{exit}' "$HOOK")
P4_BB_TMPD="$TMP_ROOT/p4-bb119-fns"
mkdir -p "$P4_BB_TMPD"
: > "$P4_BB_TMPD/stage_1.sh.bak"
: > "$P4_BB_TMPD/mzd-carrier"
if sh -c "
    set -eu
    BACKUP='${P4_BB_TMPD}/stage_1.sh.bak'
    LEGACY_BS_BACKUP='/nonexistent'
    LEGACY_BACKUP='/nonexistent'
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_BAK_FN}
    resolve_existing_backup >/dev/null 2>&1
" && sh -c "
    set -eu
    printf() { command printf \"\$@\"; return 1; }
    ${P4_BB_CAR_FN}
    resolve_usb_carrier_bin '${P4_BB_TMPD}' >/dev/null 2>&1
"; then
    pass "BusyBox 1.19 guard: resolve_existing_backup & resolve_usb_carrier_bin return 0 under >/dev/null printf rc=1"
else
    fail "BusyBox 1.19 guard: resolve_existing_backup or resolve_usb_carrier_bin failed under printf rc=1"
fi

if grep -Fq 'DETACHED_OUT="${RUN_TMP}/detached.out"' "$P4_USB/mzd-bootstrap/run.sh" \
    && grep -Fq 'setsid sh "$@" </dev/null >"$DETACHED_OUT" 2>&1 &' "$P4_USB/mzd-bootstrap/run.sh" \
    && ! grep -Fq 'setsid sh "$@" </dev/null >/dev/null 2>&1 &' "$P4_USB/mzd-bootstrap/run.sh" \
    && grep -Fq 'OPERA_WAIT_S=60' "$OEM_SH" \
    && grep -Fq '/tmp/mzd-oem-prompt-last.log' "$OEM_SH"; then
    pass "BusyBox 1.19 guard: run.sh redirects setsid to regular detached.out, OPERA_WAIT_S=60 & /tmp/mzd-oem-prompt-last.log wired"
else
    fail "BusyBox 1.19 guard: run.sh detached redirect or OPERA_WAIT_S=60 / last-log wiring missing"
fi

# 9c-12: Cold-boot Opera DBus registration retry (fails attempts 1 & 2, succeeds on attempt 3)
P4_RETRY_CNT="$TMP_ROOT/p4-dbus-retry-cnt"
P4_RETRY_LOG="$TMP_ROOT/p4-dbus-retry.log"
P4_RETRY_DBUS="$TMP_ROOT/p4-mock-dbus-retry"
P4_RETRY_TCPSVD="$TMP_ROOT/p4-mock-tcpsvd-retry"
printf '0\n' > "$P4_RETRY_CNT"
: > "$P4_RETRY_LOG"
cat > "$P4_RETRY_TCPSVD" << 'EOF'
#!/bin/sh
while [ $# -gt 0 ]; do
    if [ "$1" = "--http-handler-only" ] && [ -d "${2:-}" ]; then
        printf 'cancel\n' > "$2/choice"
        break
    fi
    shift
done
sleep 10
exit 0
EOF
cat > "$P4_RETRY_DBUS" << EOF
#!/bin/sh
n=\$(head -n 1 "$P4_RETRY_CNT" 2>/dev/null || echo 0)
n=\$((n + 1))
printf '%s\n' "\$n" > "$P4_RETRY_CNT"
printf 'ATTEMPT=%s %s\n' "\$n" "\$*" >> "$P4_RETRY_LOG"
if [ "\$n" -lt 3 ]; then
    exit 1
fi
exit 0
EOF
chmod 755 "$P4_RETRY_DBUS" "$P4_RETRY_TCPSVD"

P4_RETRY_LAST_LOG="$TMP_ROOT/p4-retry-last.log"
rm -f "$P4_RETRY_LAST_LOG"
OUT_P4_RETRY=$(
    MZD_OEM_DBUS_SEND="$P4_RETRY_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_RETRY_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=6 \
    MZD_OEM_FETCH_WAIT_S=0 \
    MZD_OEM_LAST_LOG="$P4_RETRY_LAST_LOG" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
assert_contains "$OUT_P4_RETRY" "OEM_PROMPT_RETRY: opera_dbus_not_ready attempt=1" "Cold-boot Opera retry: logs DBus not-ready retry on attempt 1"
assert_contains "$OUT_P4_RETRY" "OEM_PROMPT_SHOWN:" "Cold-boot Opera retry: succeeds once Opera registers on DBus"
assert_contains "$OUT_P4_RETRY" "attempts=3" "Cold-boot Opera retry: completes cleanly on attempt 3"
assert_eq "$(wc -l < "$P4_RETRY_LOG" | tr -d ' \t\r\n')" "3" "Cold-boot Opera retry: invoked dbus-send exactly 3 times"
assert_contains "$(cat "$P4_RETRY_LAST_LOG" 2>/dev/null || true)" "OEM_PROMPT_SHOWN:" "Cold-boot Opera retry: persists diagnostics to LAST_RAM_LOG"

# 9c-13: Cold-boot Opera Navigate-accepted-but-no-js_fetched retry (re-invokes Navigate until /prompt.js is fetched)
P4_FETCH_CNT="$TMP_ROOT/p4-fetch-retry-cnt"
P4_FETCH_WD="$TMP_ROOT/p4-fetch-workdir"
P4_FETCH_TCPSVD="$TMP_ROOT/p4-mock-fetch-tcpsvd"
P4_FETCH_DBUS="$TMP_ROOT/p4-mock-fetch-dbus"
printf '0\n' > "$P4_FETCH_CNT"
rm -f "$P4_FETCH_WD"
cat > "$P4_FETCH_TCPSVD" << EOF
#!/bin/sh
while [ \$# -gt 0 ]; do
    if [ "\$1" = "--http-handler-only" ] && [ -d "\${2:-}" ]; then
        printf '%s\n' "\$2" > "$P4_FETCH_WD"
        break
    fi
    shift
done
sleep 10
exit 0
EOF
cat > "$P4_FETCH_DBUS" << EOF
#!/bin/sh
n=\$(head -n 1 "$P4_FETCH_CNT" 2>/dev/null || echo 0)
n=\$((n + 1))
printf '%s\n' "\$n" > "$P4_FETCH_CNT"
if [ "\$n" -ge 2 ] && [ -f "$P4_FETCH_WD" ]; then
    wd=\$(head -n 1 "$P4_FETCH_WD")
    tok=\$(head -n 1 "\$wd/token")
    printf 'GET /prompt.js?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "\$tok" | sh "$OEM_SH" --http-handler-only "\$wd" >/dev/null 2>&1
    printf 'cancel\n' > "\$wd/choice"
fi
exit 0
EOF
chmod 755 "$P4_FETCH_TCPSVD" "$P4_FETCH_DBUS"

OUT_P4_FETCH_RETRY=$(
    MZD_OEM_DBUS_SEND="$P4_FETCH_DBUS" \
    MZD_OEM_DBUS_SOCKET="$P4_MOCK_SOCK" \
    MZD_OEM_TCPSVD="$P4_FETCH_TCPSVD" \
    MZD_OEM_OPERA_WAIT_S=6 \
    MZD_OEM_FETCH_WAIT_S=1 \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
assert_contains "$OUT_P4_FETCH_RETRY" "OEM_PROMPT_RETRY: navigate_accepted_no_js_fetch attempt=1" "Cold-boot Opera fetch retry: re-invokes Navigate when Opera didn't fetch /prompt.js yet"
assert_contains "$OUT_P4_FETCH_RETRY" "attempts=2" "Cold-boot Opera fetch retry: completes cleanly once /prompt.js fetch is observed"
assert_contains "$OUT_P4_FETCH_RETRY" "OEM_PROMPT_CHOICE: cancel" "Cold-boot Opera fetch retry: proceeds cleanly into choice loop"

# 9c-14: Bug #8 — stale poisoned cmu-boot.state (remaining_attempts=0) auto-recovers on explicit user Try click,
#        and `/ping` surfaces `status=error` + `error` JSON with `error_ack` stamping!
cat > "$P4_USB/cmu-boot.state" << 'EOF'
schema=1
status=unsettled
remaining_attempts=0
max_attempts=2
boot_count=2
skip_next_boot=false
EOF
: > "$P4_CARRIER_LOG"
OUT_P4_POISON=$(
    MZD_OEM_MOCK_CHOICE=try \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    sh "$OEM_SH" \
        --usb-dir "$P4_USB" \
        --root "$P4_ROOT_E2E" \
        --prompt-js "$OEM_JS" 2>&1
)
assert_contains "$OUT_P4_POISON" "OEM_BOOTLOOP_STATE_RESET:" "Bug #8: stale poisoned cmu-boot.state (remaining_attempts=0) auto-recovers on explicit user Try click"
assert_contains "$(cat "$P4_CARRIER_LOG")" "--no-bootloop-track" "Bug #8: Try click passes --no-bootloop-track to mzd-carrier boot"
assert_contains "$(cat "$P4_CARRIER_LOG")" "--extra-cmdline mzd_boot.live_usb=1" "P1-1: Try click passes --extra-cmdline mzd_boot.live_usb=1 to mzd-carrier boot"
rm -f "$P4_USB/cmu-boot.state"

rm -f "$P4_HTTP_WORK/error.json" "$P4_HTTP_WORK/error_ack"
printf '{"code":"12","title":"Could not start Greenlight","message":"Boot attempts limit reached on USB stick."}\n' > "$P4_HTTP_WORK/error.json"
RESP_PING_ERR=$(printf 'GET /ping?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_PING_ERR" '"status":"error"' "Bug #8c HTTP: /ping surfaces status=error when error.json is present"
assert_contains "$RESP_PING_ERR" '"code":"12"' "Bug #8c HTTP: /ping includes structured error code"
assert_eq "$([ -f "$P4_HTTP_WORK/error_ack" ] && echo 1 || echo 0)" "1" "Bug #8c HTTP: /ping stamps error_ack after delivering error payload"
rm -f "$P4_HTTP_WORK/error.json" "$P4_HTTP_WORK/error_ack"
