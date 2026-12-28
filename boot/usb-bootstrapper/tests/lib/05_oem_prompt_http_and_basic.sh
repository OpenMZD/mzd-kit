#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Section 9a-9c-6: OEM Opera prompt static lint, HTTP handler & core E2E flows
# Sourced by boot/usb-bootstrapper/tests/test-mzd-bootstrap.sh.

# ---------------------------------------------------------------------------
# 9. Phase 4: Stock Mazda Native OEM Opera 3-Button USB Prompt
# ---------------------------------------------------------------------------
echo "[9/9] Phase 4: Stock Mazda Native OEM Opera Dialog3Ctrl 3-button USB prompt & setsid detachment"

OEM_SH="$BS_DIR/mzd-oem-prompt.sh"
OEM_JS="$BS_DIR/mzd-oem-prompt.js"

# 9a. Static lint, SHA256SUMS packaging, tamper fail-closed & --zip presence
OEM_LINT_OK=1
for m in "${OEM_MODULES[@]}"; do
    if ! sh -n "$m" || awk '!/^[[:space:]]*#/ && (/grep[[:space:]]+-[A-Za-z]*[FxE]/ || /head[[:space:]]+-c/ || /\blocal[[:space:]]+/ || /\[\[ /)' "$m" | grep -q .; then
        OEM_LINT_OK=0
    fi
done
if [ "$OEM_LINT_OK" -eq 1 ]; then
    pass "Phase 4: mzd-oem-prompt*.sh modules pass sh -n and BusyBox 1.20 POSIX lint"
else
    fail "Phase 4: mzd-oem-prompt*.sh failed sh -n or BusyBox 1.20 lint"
fi
if command -v node >/dev/null 2>&1; then
    if node --check "$OEM_JS" 2>/dev/null; then
        pass "Phase 4: mzd-oem-prompt.js passes node --check syntax verification"
    else
        fail "Phase 4: mzd-oem-prompt.js failed node --check!"
    fi
fi

P4_USB="$TMP_ROOT/phase4-usb"
sh "$USB_BUILDER" --out-dir "$P4_USB" >/dev/null
if [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt.sh" ] \
    && [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt-http.sh" ] \
    && [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt-bundle.sh" ] \
    && [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt-opera.sh" ] \
    && [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt-actions.sh" ] \
    && [ -f "$P4_USB/mzd-bootstrap/mzd-oem-prompt.js" ] \
    && grep -Fq "mzd-oem-prompt.sh" "$P4_USB/mzd-bootstrap/SHA256SUMS" \
    && grep -Fq "mzd-oem-prompt-actions.sh" "$P4_USB/mzd-bootstrap/SHA256SUMS" \
    && grep -Fq "mzd-oem-prompt.js" "$P4_USB/mzd-bootstrap/SHA256SUMS"; then
    pass "Phase 4: build-usb-bootstrapper.sh packages & SHA-256 hashes mzd-oem-prompt*.{sh,js}"
else
    fail "Phase 4: missing mzd-oem-prompt*.{sh,js} in build output or SHA256SUMS"
fi

# Tampering mzd-oem-prompt.js must fail closed in run.sh!
P4_TAMPER_USB="$TMP_ROOT/phase4-tamper-usb"
sh "$USB_BUILDER" --out-dir "$P4_TAMPER_USB" >/dev/null
printf '\n// tampered\n' >> "$P4_TAMPER_USB/mzd-bootstrap/mzd-oem-prompt.js"
P4_TAMPER_ROOT="$TMP_ROOT/p4-tamper-root"
mk_d2_root "$P4_TAMPER_ROOT"
if MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-tamper" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-tamper" \
    sh "$P4_TAMPER_USB/mzd-bootstrap/run.sh" --root "$P4_TAMPER_ROOT" >/dev/null 2>&1; then
    fail "Phase 4: run.sh must fail closed on tampered mzd-oem-prompt.js!"
else
    pass "Phase 4: run.sh rejects tampered mzd-oem-prompt.js via SHA256SUMS fail-closed"
fi

# 9b. Real HTTP wire handler (--http-handler-only): CSRF, /prompt.js, /ping & safety interlocks
P4_HTTP_WORK="$TMP_ROOT/p4-http-work"
mkdir -p "$P4_HTTP_WORK"
P4_TOK="0123456789abcdef0123456789abcdef"
printf '%s\n' "$P4_TOK" > "$P4_HTTP_WORK/token"
printf '%s\n' "$P4_USB" > "$P4_HTTP_WORK/usb_dir"
printf '{"token":"%s","port":15567,"osName":"Greenlight 0.5.0","allowInstall":true}\n' "$P4_TOK" > "$P4_HTTP_WORK/prompt.cfg.json"
cp -f "$OEM_JS" "$P4_HTTP_WORK/mzd-oem-prompt.js"
P4_REV_FILE="$TMP_ROOT/p4-rev-gpio"
P4_VOLT_FILE="$TMP_ROOT/p4-volt-uv"
printf '1\n' > "$P4_REV_FILE"        # Stock active-low: 1 = NOT in Reverse
printf '12400000\n' > "$P4_VOLT_FILE" # 12.4 V
cat > "$P4_HTTP_WORK/ctx.env" << EOF
ROOT=${P4_TAMPER_ROOT}
REV=${P4_REV_FILE}
VOLT=${P4_VOLT_FILE}
EOF
printf 'schema = 1\nname = "Greenlight"\nversion = "0.5.0"\n' > "$P4_USB/cmu-boot.toml"

RESP_BAD_TOK=$(printf 'GET /choose?t=deadbeefdeadbeefdeadbeefdeadbeef&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_BAD_TOK" "403 Forbidden" "Phase 4 HTTP: forged CSRF token rejected with 403"
assert_eq "$([ -f "$P4_HTTP_WORK/choice" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP: forged token writes no choice"

RESP_JS_HEAD=$(printf 'GET /prompt.js?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK" | head -n 12)
assert_contains "$RESP_JS_HEAD" "Content-Type: application/javascript" "Phase 4 HTTP: /prompt.js returns application/javascript"
assert_contains "$RESP_JS_HEAD" "Access-Control-Allow-Origin: *" "Phase 4 HTTP: /prompt.js sets CORS header"
assert_contains "$RESP_JS_HEAD" '"osName":"Greenlight 0.5.0"' "Phase 4 HTTP: /prompt.js embeds sanitized OS label"

RESP_PING=$(printf 'GET /ping?t=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_PING" '"alive":true' "Phase 4 HTTP: /ping reports alive:true while USB mounted"

# Moving vehicle refused on BOTH try and install (P1-4b)
RESP_MOV_TRY=$(printf 'GET /choose?t=%s&a=try&m=1 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_MOV_TRY" '"ok":false' "Phase 4 HTTP (P1-4b): moving vehicle (m=1) refused for try"
assert_contains "$RESP_MOV_TRY" "Vehicle must be parked" "Phase 4 HTTP (P1-4b): moving try refusal returns parked guidance"
assert_eq "$([ -f "$P4_HTTP_WORK/choice" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP (P1-4b): moving try refusal writes no choice"

RESP_MOV=$(printf 'GET /choose?t=%s&a=install&m=1 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_MOV" '"ok":false' "Phase 4 HTTP: moving vehicle (m=1) refused for install"
assert_contains "$RESP_MOV" "Vehicle must be parked" "Phase 4 HTTP: moving refusal returns parked guidance"
assert_eq "$([ -f "$P4_HTTP_WORK/choice" ] && echo 1 || echo 0)" "0" "Phase 4 HTTP: moving refusal writes no choice"

# Noglob wildcard token rejected cleanly (P2-2)
RESP_GLOB=$(printf 'GET /choose?t=*&a=*&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_GLOB" "403 Forbidden" "Phase 4 HTTP (P2-2): wildcard query params do not glob-expand (403)"

# Live-CMU FMVSS 111 fail-closed when Reverse GPIO is missing/unreadable (P1-4a)
cat > "$P4_HTTP_WORK/ctx.env" << EOF
ROOT=${P4_TAMPER_ROOT}
REV=${TMP_ROOT}/missing-reverse-gpio
VOLT=${P4_VOLT_FILE}
REV_FAIL_CLOSED=1
EOF
RESP_FC_TRY=$(printf 'GET /choose?t=%s&a=try&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_FC_TRY" '"ok":false' "Phase 4 HTTP (P1-4a): missing Reverse GPIO fails closed on try"
RESP_FC_INST=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_FC_INST" '"ok":false' "Phase 4 HTTP (P1-4a): missing Reverse GPIO fails closed on install"
cat > "$P4_HTTP_WORK/ctx.env" << EOF
ROOT=${P4_TAMPER_ROOT}
REV=${P4_REV_FILE}
VOLT=${P4_VOLT_FILE}
REV_FAIL_CLOSED=1
EOF

# Reverse engaged refused on both try and install
printf '0\n' > "$P4_REV_FILE" # Stock active-low: 0 = Reverse engaged
RESP_REV_TRY=$(printf 'GET /choose?t=%s&a=try&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_REV_TRY" '"ok":false' "Phase 4 HTTP: Reverse engaged refused for try"
RESP_REV_INST=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_REV_INST" '"ok":false' "Phase 4 HTTP: Reverse engaged refused for install"
printf '1\n' > "$P4_REV_FILE"

# Low battery voltage (< 11.0 V) refused on install; 11.2 V accepted!
printf '10800000\n' > "$P4_VOLT_FILE"
RESP_LOWV=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_LOWV" '"ok":false' "Phase 4 HTTP: low battery voltage (<11.0V) refused for install"
assert_contains "$RESP_LOWV" "Battery voltage too low" "Phase 4 HTTP: low battery refusal returns voltage guidance"
printf '11200000\n' > "$P4_VOLT_FILE"
RESP_112V=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_112V" '"ok":true,"choice":"install"' "Phase 4 HTTP: 11.2 V battery voltage accepted (>= 11.0 V guard)"
rm -f "$P4_HTTP_WORK/choice" "$P4_HTTP_WORK/choice.lock"
printf '12400000\n' > "$P4_VOLT_FILE"

# Parked + non-Reverse + healthy voltage -> install accepted!
RESP_OK=$(printf 'GET /choose?t=%s&a=install&m=0 HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' "$P4_TOK" | sh "$OEM_SH" --http-handler-only "$P4_HTTP_WORK")
assert_contains "$RESP_OK" '"ok":true,"choice":"install"' "Phase 4 HTTP: parked + healthy voltage accepts install"
assert_eq "$(cat "$P4_HTTP_WORK/choice")" "install" "Phase 4 HTTP: atomically persists choice=install"

# 9c. End-to-end run.sh -> mzd-oem-prompt.sh flows (Tampered, Cancel, <unnamed>, Try, Mode-A Install, Mode-B Split-TOOB Install, Detached setsid)
P4_CARRIER_LOG="$TMP_ROOT/p4-carrier.log"
P4_A2_LOG="$TMP_ROOT/p4-a2.log"
P4_REBOOT_LOG="$TMP_ROOT/p4-reboot.log"
P4_MOCK_REBOOT="$TMP_ROOT/p4-mock-reboot"
cat > "$P4_MOCK_REBOOT" << EOF
#!/bin/sh
printf 'REBOOT\n' >> "$P4_REBOOT_LOG"
exit 0
EOF
chmod 755 "$P4_MOCK_REBOOT"

cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
printf 'CARRIER: %s\n' "\$*" >> "$P4_CARRIER_LOG"
if [ "\${1:-}" = "verify" ] && [ -f "$P4_USB/FORCE_VERIFY_FAIL" ]; then
    echo "VERIFY_FAIL: tampered" >&2
    exit 11
fi
exit 0
EOF
chmod 755 "$P4_USB/mzd-carrier"

# 9c-1: Tampered bundle fails closed BEFORE prompt with 0 writes & 0 reboot
P4_ROOT_E2E="$TMP_ROOT/p4-root-e2e"
mk_d2_root "$P4_ROOT_E2E"
: > "$P4_USB/FORCE_VERIFY_FAIL"
: > "$P4_REBOOT_LOG"
if MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-badb" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-badb" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=try \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E" >/dev/null 2>&1; then
    fail "Phase 4: invalid OS bundle must abort fail-closed!"
else
    pass "Phase 4: tampered OS bundle aborts fail-closed before UI (0 writes, 0 reboot)"
fi
rm -f "$P4_USB/FORCE_VERIFY_FAIL"

# 9c-2: Cancel -> 0 writes, 0 reboot, 0 stamp, exact `<Name> <Version>` label
: > "$P4_CARRIER_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_CANCEL=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-can" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-can" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_CANCEL" "OEM_BUNDLE_LABEL: Greenlight 0.5.0" "Phase 4 Cancel: parses <Name> <Version> label"
assert_contains "$OUT_P4_CANCEL" "OEM_PROMPT_DONE: action=cancel status=ok writes=0" "Phase 4 Cancel: exits cleanly with writes=0"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P4_ROOT_E2E/jci/scripts/stage_1.sh" \
    && [ ! -e "$TMP_ROOT/p4-stamp-can" ] \
    && [ "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" -eq 0 ]; then
    pass "Phase 4 Cancel: 0-byte-diff stage_1.sh, 0 reboot, 0 stamp (re-plug prompts again)"
else
    fail "Phase 4 Cancel: unexpected write, stamp, or reboot!"
fi

# 9c-3: Omitted `name` -> `<unnamed>` fallback
printf 'schema = 1\n' > "$P4_USB/cmu-boot.toml"
OUT_P4_UNN=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-unn" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-unn" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=cancel \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_UNN" "OEM_BUNDLE_LABEL: <unnamed>" "Phase 4: omitted cmu-boot.toml name falls back to <unnamed>"

# Restore named+versioned manifest for Try & Install tests
cat > "$P4_USB/cmu-boot.toml" << 'EOF'
schema = 1
name = "Greenlight"
version = "0.5.0"
board = "mazda-gen1-imx6q"
kernel = "boot/zImage"
dtb = "boot/imx6q-mazda-cmu.dtb"
initramfs = "boot/initramfs.cpio.zst"
cmdline = "mzd.direct_ibc=1"
EOF

# 9c-4: Try -> runs `mzd-carrier boot --boot-dir <USB>` with ZERO flash writes!
: > "$P4_CARRIER_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_TRY=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-try" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-try" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=try \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
P4_USB_CANON="$(cd "$P4_USB" && pwd -P)"
assert_contains "$OUT_P4_TRY" "OEM_PROMPT_DONE: action=try status=ok writes=0" "Phase 4 Try: completes with writes=0"
assert_contains "$(cat "$P4_CARRIER_LOG")" "CARRIER: boot --boot-dir $P4_USB_CANON --quiesce-mount $P4_USB_CANON --no-bootloop-track --extra-cmdline mzd_boot.live_usb=1" "Phase 4 Try (Bug #1/#6/#8): invokes mzd-carrier boot with --quiesce-mount, --no-bootloop-track & --extra-cmdline mzd_boot.live_usb=1"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P4_ROOT_E2E/jci/scripts/stage_1.sh"; then
    pass "Phase 4 Try: leaves /jci/scripts/stage_1.sh 0-byte-diff untouched"
else
    fail "Phase 4 Try: unexpectedly modified stage_1.sh!"
fi

# 9c-5: Install (Mode-A Live-USB, no option-a2-ffx00) -> installs reversible hook + verify + single reboot
: > "$P4_REBOOT_LOG"
OUT_P4_INST_A=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-ia" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-ia" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_INST_A" "OEM_PROMPT_DONE: action=install mode=live-usb status=ok" "Phase 4 Install (Mode A): installs hook & passes verify"
assert_eq "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Phase 4 Install (Mode A): triggers single reboot into OS"

# 9c-6: Install (Two-Stage stick -> Direct Stage 2 `kexec-stock --via-kexec-module --stage2-overlay`):
# ZERO car flash writes and ZERO USB MZD_RECOVERY writes on Stock! Snapshots read-only Stock
# sectors 0..=7,783 strictly in RAM and jumps straight into Pure-Stock-3.0.35 Stage 2!
mkdir -p "$P4_USB/boot"
P4_MOCK_FFX00="$TMP_ROOT/p4-mock-ffx00.bin"
P4_MOCK_FFX00_NONSTOCK="$TMP_ROOT/p4-mock-ffx00-nonstock.bin"
P4_MOCK_BOOT1="$TMP_ROOT/p4-mock-boot1.bin"
python3 -B - "$P4_USB/boot/zImage" "$P4_USB/boot/imx6q-mazda-cmu.dtb" "$P4_USB/boot/initramfs.cpio.zst" "$P4_USB/boot/oc_kexec_jump.ko" "$P4_USB/boot/mzd-stage1.bin" "$P4_USB/boot/stage2-overlay.cpio.gz" "$P4_MOCK_FFX00" "$P4_MOCK_FFX00_NONSTOCK" "$P4_MOCK_BOOT1" << 'PY'
import struct, sys
z_path, d_path, i_path, ko_path, s1_path, ov_path, ffx_path, ffx_ns_path, b1_path = sys.argv[1:10]
z = bytearray(128)
z[0x24:0x28] = b"\x18\x28\x6f\x01"
z[0x28:0x2c] = struct.pack("<I", 0)
z[0x2c:0x30] = struct.pack("<I", len(z))
open(z_path, "wb").write(z)
dtb = struct.pack(">IIIIIIIIII", 0xd00dfeed, 40, 40, 40, 0, 17, 16, 0, 0, 0)
open(d_path, "wb").write(dtb)
open(i_path, "wb").write(b"\x28\xb5\x2f\xfd" + b"\x00" * 60)
open(ko_path, "wb").write(b"\x7fELF-mock-oc-kexec-jump")
open(s1_path, "wb").write(b"MZD1-mock-stage1")
open(ov_path, "wb").write(b"\x1f\x8b-mock-stage2-overlay")
s0 = bytearray(512)
struct.pack_into("<II", s0, 0, 0x424F4F54, 1)
struct.pack_into("<IIIII", s0, 0x40, 0, 20, 4096, 1, 100)
open(ffx_path, "wb").write(s0)
ns0 = bytearray(512)
struct.pack_into("<II", ns0, 0, 0x424F4F54, 1)
struct.pack_into("<IIIII", ns0, 0x40, 0, 20, 4096, 8208, 100)
open(ffx_ns_path, "wb").write(ns0)
open(b1_path, "wb").write(b"\x00" * 4096)
PY
P4_KO_SHA=$(sha256sum "$P4_USB/boot/oc_kexec_jump.ko" 2>/dev/null | awk '{print $1}' || shasum -a 256 "$P4_USB/boot/oc_kexec_jump.ko" | awk '{print $1}')
P4_OV_SHA=$(sha256sum "$P4_USB/boot/stage2-overlay.cpio.gz" 2>/dev/null | awk '{print $1}' || shasum -a 256 "$P4_USB/boot/stage2-overlay.cpio.gz" | awk '{print $1}')
cp -f "$P4_USB/cmu-boot.toml" "$TMP_ROOT/p4-manifest-live.bak"
cat > "$P4_USB/cmu-boot.toml" << EOF
schema = 1
name = "Greenlight"
version = "0.5.0"
board = "mazda-gen1-imx6q"
kernel = "boot/zImage"
dtb = "boot/imx6q-mazda-cmu.dtb"
initramfs = "boot/initramfs.cpio.zst"
kexec_module = "boot/oc_kexec_jump.ko"
stage1_bin = "boot/mzd-stage1.bin"
stage2_overlay = "boot/stage2-overlay.cpio.gz"
cmdline = "mzd.direct_ibc=1"

[sha256]
kexec_module = "${P4_KO_SHA}"
stage2_overlay = "${P4_OV_SHA}"
EOF

P4_CONFIRM_CARRIER_LOG="$TMP_ROOT/p4-confirm-carrier.log"
P4_CAPTURED_S0="$TMP_ROOT/p4-captured-s0.bin"
rm -f "$P4_CONFIRM_CARRIER_LOG" "$P4_CAPTURED_S0"
rm -rf "$P4_USB/MZD_RECOVERY"
cp -f "$P4_USB/mzd-carrier" "$TMP_ROOT/p4-carrier-confirm.bak"
cat > "$P4_USB/mzd-carrier" << EOF
#!/bin/sh
if [ "\$1" = "verify" ]; then
    echo "CARRIER_VERIFY_OK"
    exit 0
fi
if [ "\$1" = "kexec-stock" ]; then
    printf 'CARRIER_KEXEC_STOCK: %s\n' "\$*" > "${P4_CONFIRM_CARRIER_LOG}"
    while [ \$# -gt 0 ]; do
        if [ "\$1" = "--ffx00-image" ] && [ -f "\${2:-}" ]; then
            dd if="\$2" of="${P4_CAPTURED_S0}" bs=512 count=1 2>/dev/null
            break
        fi
        shift
    done
    exit 0
fi
exit 1
EOF
chmod +x "$P4_USB/mzd-carrier"

: > "$P4_A2_LOG"
: > "$P4_REBOOT_LOG"
OUT_P4_INST_B=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-ib" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-ib" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_INST_B" "OEM_STOCK_SNAPSHOT: captured_ram_ro_0_7783" "Phase 4 Install: snapshots read-only Stock 0..=7,783 image in RAM before kexec"
assert_contains "$OUT_P4_INST_B" "OEM_PROMPT_DONE: action=install mode=stage2-direct status=ok writes=0" "Phase 4 Install: routes directly to Stage 2 confirm (0 car writes)"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "kexec-stock --ffx00-image " "Phase 4 Install: invokes mzd-carrier kexec-stock"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "--initial-screen confirm-install" "Phase 4 Install: opens Stage 2 confirm-install directly"
assert_contains "$(cat "$P4_CONFIRM_CARRIER_LOG")" "--quiesce-mount " "Phase 4 Install: passes --quiesce-mount on USB dir"
if [ ! -e "$P4_USB/MZD_RECOVERY" ]; then
    pass "Phase 4 Install: writes zero MZD_RECOVERY files to USB before user confirms"
else
    fail "Phase 4 Install: unexpectedly created MZD_RECOVERY before Stage 2 confirm!"
fi
assert_eq "$(wc -l < "$P4_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Phase 4 Install: atomic kexec skips separate Stock reboot"

# 9c-6b (P1-1): Bad/truncated ffx00 read MUST abort fail-closed BEFORE kexec-stock!
P4_BAD_FFX="$TMP_ROOT/p4-bad-ffx00.bin"
printf 'NOT_TOOB_TRUNCATED' > "$P4_BAD_FFX"
rm -f "$P4_CONFIRM_CARRIER_LOG"
P11_RC=0
OUT_P4_P11=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-p11" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-p11" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_BAD_FFX" \
    MZD_OEM_BOOT1_TARGET="$P4_MOCK_BOOT1" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E" 2>&1
) || P11_RC=$?
if [ "$P11_RC" -ne 0 ] \
    && printf '%s' "$OUT_P4_P11" | grep -Fq "OEM_STAGE2_DIRECT_ABORT: truncated_ffx00_snapshot=" \
    && [ ! -e "$P4_CONFIRM_CARRIER_LOG" ]; then
    pass "Phase 4 Install (P1-1): aborts fail-closed before kexec on bad ffx00 read"
else
    fail "Phase 4 Install (P1-1): expected fail-closed abort on bad ffx00 read (rc=$P11_RC carrier=$([ -e "$P4_CONFIRM_CARRIER_LOG" ] && echo ran || echo skipped))"
fi
rm -f "$P4_BAD_FFX"

# 9c-6c (P1-1): Real MZF1 boot1 recovery (+76 offset + SHA-256 verification) with torn Slot A -> healthy Slot B
# splices verified factory Sector 0 into RAM-staged stage2-stock-ffx00.ram.bin on non-Stock ffx00!
P4_MZF1_REF="$TMP_ROOT/p4-mzf1-ref-sector0.bin"
P4_MZF1_BOOT1="$TMP_ROOT/p4-mzf1-torn-boot1.bin"
python3 -B - "$P4_MZF1_REF" "$P4_MZF1_BOOT1" << 'PY'
import hashlib, struct, sys, zlib
ref_path, b1_path = sys.argv[1:3]
s0 = bytearray(512)
struct.pack_into("<II", s0, 0, 0x424F4F54, 1)
s0[16:24] = b"MZF1REF!"
struct.pack_into("<IIIII", s0, 0x40, 0, 20, 4096, 1, 100)
open(ref_path, "wb").write(s0)
stock_sha = hashlib.sha256(b"stock-protected").digest()
s0_sha = hashlib.sha256(s0).digest()
rec = bytearray(592)
rec[0:4] = b"MZF1"
rec[4:8] = struct.pack("<I", 1)
rec[8] = 0x00
rec[12:44] = stock_sha
rec[44:76] = s0_sha
rec[76:588] = s0
crc = zlib.crc32(rec[0:588]) & 0xffffffff
rec[588:592] = struct.pack("<I", crc)
torn = bytearray(rec)
torn[76 + 20] ^= 0xff
boot1 = bytearray(8192)
boot1[1024:1024 + 592] = torn
boot1[3072:3072 + 592] = rec
open(b1_path, "wb").write(boot1)
PY
rm -rf "$P4_USB/MZD_RECOVERY" "$P4_USB/factory-sector0.bin" "$P4_CAPTURED_S0"
OUT_P4_MZF1=$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p4-lock-mzf1" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p4-stamp-mzf1" \
    MZD_USB_PROMPT_MODE=oem \
    MZD_USB_PROMPT_FOREGROUND=1 \
    MZD_OEM_MOCK_CHOICE=install \
    MZD_OEM_REVERSE_GPIO="$P4_REV_FILE" \
    MZD_OEM_VOLTAGE_FILE="$P4_VOLT_FILE" \
    MZD_OEM_FFX00_TARGET="$P4_MOCK_FFX00_NONSTOCK" \
    MZD_OEM_BOOT1_TARGET="$P4_MZF1_BOOT1" \
    MZD_USB_REBOOT_CMD="$P4_MOCK_REBOOT" \
    sh "$P4_USB/mzd-bootstrap/run.sh" --root "$P4_ROOT_E2E"
)
assert_contains "$OUT_P4_MZF1" "OEM_FACTORY_BACKUP: recovered_from_mzf1" "Phase 4 Install (P1-1): recovers factory Sector 0 from healthy MZF1 Slot B when Slot A is torn"
if cmp -s "$P4_MZF1_REF" "$P4_CAPTURED_S0"; then
    pass "Phase 4 Install (P1-1): spliced MZF1 factory Sector 0 into RAM-staged ffx00 matches exact 512 B reference (+76 offset + SHA-256)"
else
    fail "Phase 4 Install (P1-1): spliced MZF1 Sector 0 mismatch!"
fi
rm -f "$P4_CAPTURED_S0"
rm -rf "$P4_USB/MZD_RECOVERY"
mv -f "$TMP_ROOT/p4-manifest-live.bak" "$P4_USB/cmu-boot.toml"
mv -f "$TMP_ROOT/p4-carrier-confirm.bak" "$P4_USB/mzd-carrier"
