#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Sections 5-7: USB bootstrapper builder, v74 trigger, serial installer & polish
# Sourced by boot/usb-bootstrapper/tests/test-mzd-bootstrap.sh.

# ---------------------------------------------------------------------------
# 5. Pre-59.00.502 Plug-and-Play FAT32 USB Bootstrapper (build-usb-bootstrapper.sh)
# ---------------------------------------------------------------------------
echo "[5/8] Pre-59.00.502 FAT32 USB bootstrapper build & offline execution"
USB_STAGE="$TMP_ROOT/usb drive with spaces"
OUT_USB_BUILD="$(sh "$USB_BUILDER" --out-dir "$USB_STAGE")"
assert_contains "$OUT_USB_BUILD" "USB_BOOTSTRAPPER_BUILT" "build-usb-bootstrapper.sh packages USB folder"
sh -n "$USB_STAGE/tweaks.sh" && pass "Generated tweaks.sh passes sh -n"

# Test non-CMU refusal guard (missing /jci/version.ini)
NON_CMU="$TMP_ROOT/non-cmu"
mkdir -p "$NON_CMU/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$NON_CMU/jci/scripts/stage_1.sh"
if sh "$USB_STAGE/tweaks.sh" --root "$NON_CMU" >/dev/null 2>&1; then
    fail "tweaks.sh must refuse rootfs missing /jci/version.ini"
else
    pass "tweaks.sh refuses non-CMU rootfs missing /jci/version.ini"
fi

# Test real mock pre-59.00.502 CMU rootfs (with spaces in path!) -> install + uninstall
PRE59_ROOT="$TMP_ROOT/pre59 cmu root"
mkdir -p "$PRE59_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$PRE59_ROOT/jci/scripts/stage_1.sh"
printf 'JCI_SWI_VERSION=59.00.449A-NA\n' > "$PRE59_ROOT/jci/version.ini"

OUT_TW_INST="$(sh "$USB_STAGE/tweaks.sh" --root "$PRE59_ROOT")"
assert_contains "$OUT_TW_INST" "USB_BOOTSTRAP_DONE: action=install status=ok" "tweaks.sh installs cleanly on mock pre-59.00.502 CMU (with spaces in paths)"
assert_contains "$OUT_TW_INST" "VERIFY_OK" "tweaks.sh runs post-install verify"
if [ -f "$USB_STAGE/mzd-bootstrap-install.log" ]; then
    pass "tweaks.sh writes audit log to USB root"
else
    fail "Missing USB install log"
fi

# Test plug-and-play uninstall toggle (UNINSTALL_MZD_BOOTSTRAP)
: > "$USB_STAGE/UNINSTALL_MZD_BOOTSTRAP"
OUT_TW_UN="$(sh "$USB_STAGE/tweaks.sh" --root "$PRE59_ROOT")"
assert_contains "$OUT_TW_UN" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "tweaks.sh UNINSTALL_MZD_BOOTSTRAP cleanly uninstalls"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$PRE59_ROOT/jci/scripts/stage_1.sh"; then
    pass "USB plug-and-play uninstall restores exact factory stage_1.sh"
else
    fail "USB plug-and-play uninstall did not restore stock stage_1.sh"
fi

# Protected directory & symlink guards on build-usb-bootstrapper.sh (P1-3: trailing '/', deep ancestor, dest files)
if sh "$USB_BUILDER" --out-dir /etc >/dev/null 2>&1; then
    fail "build-usb-bootstrapper.sh must refuse /etc"
else
    pass "build-usb-bootstrapper.sh refuses protected /etc directory"
fi
SYM_OUT="$TMP_ROOT/sym-etc"
ln -s /etc "$SYM_OUT"
if sh "$USB_BUILDER" --out-dir "$SYM_OUT/sub" >/dev/null 2>&1; then
    fail "build-usb-bootstrapper.sh must refuse symlinked ancestor pointing to /etc"
else
    pass "build-usb-bootstrapper.sh refuses symlinked ancestor pointing to /etc"
fi

# P1-3(1): Trailing '/' on symlinked target directory MUST NOT bypass symlink check!
VICTIM_DIR="$TMP_ROOT/victim-dir"
mkdir -p "$VICTIM_DIR"
SYM_DIR="$TMP_ROOT/sym-dir"
ln -s "$VICTIM_DIR" "$SYM_DIR"
if sh "$USB_BUILDER" --out-dir "$SYM_DIR/" >/dev/null 2>&1; then
    fail "P1-3: trailing slash bypassed symlink guard on --out-dir!"
else
    pass "P1-3: trailing slash on symlinked --out-dir rejected cleanly"
fi
if [ -z "$(ls -A "$VICTIM_DIR")" ]; then
    pass "P1-3: victim directory completely untouched"
else
    fail "P1-3: files leaked into victim directory via trailing slash!"
fi

# P1-3(2): Pre-existing symlink at destination file (tweaks.sh -> precious.txt) MUST NOT overwrite target!
DEST_SYM_DIR="$TMP_ROOT/dest-sym-dir"
mkdir -p "$DEST_SYM_DIR"
PRECIOUS="$TMP_ROOT/precious.txt"
printf 'DO_NOT_OVERWRITE\n' > "$PRECIOUS"
ln -s "$PRECIOUS" "$DEST_SYM_DIR/tweaks.sh"
if sh "$USB_BUILDER" --out-dir "$DEST_SYM_DIR" >/dev/null 2>&1; then
    fail "P1-3: pre-existing tweaks.sh symlink must be rejected"
else
    pass "P1-3: pre-existing destination file symlink rejected cleanly"
fi
assert_eq "$(cat "$PRECIOUS")" "DO_NOT_OVERWRITE" "P1-3: precious target file untouched"

# P1-3(3): tweaks.sh fails closed if post-install verify fails (never swallows error as status=ok)
if grep -Fq 'status=verify_failed' "$USB_STAGE/tweaks.sh" && ! grep -Fq 'run_bootstrap verify || true' "$USB_STAGE/tweaks.sh"; then
    pass "P1-3: tweaks.sh fails closed when post-install verify returns non-zero"
else
    fail "P1-3: tweaks.sh still swallows verify failure!"
fi

# ---------------------------------------------------------------------------
# 5b. Zero-Serial 74.00.324A+ jci-autoupdate + .up Trigger, run.sh & --zip
# ---------------------------------------------------------------------------
echo "[5b/8] Zero-serial 74.00.324A+ jci-autoupdate + .up trigger, run.sh, openssl fallback & --zip"
V74_UP_TRIGGER='$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up'

if [ -f "$USB_STAGE/jci-autoupdate" ] && [ ! -s "$USB_STAGE/jci-autoupdate" ] \
    && [ -f "$USB_STAGE/$V74_UP_TRIGGER" ] && [ ! -s "$USB_STAGE/$V74_UP_TRIGGER" ] \
    && [ -x "$USB_STAGE/mzd-bootstrap/run.sh" ] \
    && [ -f "$USB_STAGE/LICENSE-MIT-Kenatia.txt" ]; then
    pass "build-usb-bootstrapper.sh emits 0-byte jci-autoupdate, 0-byte .up trigger, run.sh & LICENSE-MIT-Kenatia.txt"
else
    fail "Missing v74 zero-serial USB artifacts in $USB_STAGE"
fi

sh -n "$USB_STAGE/mzd-bootstrap/run.sh" && pass "Generated mzd-bootstrap/run.sh passes sh -n" || fail "run.sh failed sh -n"

# Verify .up trigger filename is FAT32/Windows/Linux-safe (<= 255 chars, zero /\:*?"<>|) and valid sh!
UP_LEN=${#V74_UP_TRIGGER}
if [ "$UP_LEN" -le 255 ] && ! printf '%s' "$V74_UP_TRIGGER" | grep -Eq '[/\\:*?"<>|]'; then
    pass ".up trigger filename is FAT32/Windows/Linux safe ($UP_LEN chars, zero illegal chars)"
else
    fail ".up trigger filename invalid for FAT32/Windows ($UP_LEN chars)"
fi
UP_BODY="${V74_UP_TRIGGER%.up}"
UP_BODY="${UP_BODY#\$(}"
UP_BODY="${UP_BODY%)}"
if printf '%s\n' "$UP_BODY" | sh -n; then
    pass ".up trigger payload passes POSIX sh -n syntax check"
else
    fail ".up trigger payload failed sh -n"
fi

# Test run.sh on mock 74.00.324A CMU (install -> verify -> double-run stamp suppression -> uninstall)
V74_USB="$TMP_ROOT/usb-v74"
sh "$USB_BUILDER" --out-dir "$V74_USB" >/dev/null
V74_ROOT="$TMP_ROOT/root-v74"
mkdir -p "$V74_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$V74_ROOT/jci/scripts/stage_1.sh"
cat > "$V74_ROOT/jci/version.ini" << 'EOF'
JCI_SW_FLAVOR="cmu150_NA"
JCI_SW_VER="MAZ_CMU-150_74.00.324"
JCI_SW_VER_PATCH="A"
EOF

# Non-CMU refusal on run.sh
if MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-noncmu" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$NON_CMU" >/dev/null 2>&1; then
    fail "run.sh must refuse rootfs missing /jci/version.ini"
else
    pass "run.sh refuses non-CMU rootfs missing /jci/version.ini"
fi

# Live-CMU location refusal (running without --root from non-/tmp/mnt/sd[a-d]1 must fail closed!)
if MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-loc" sh "$V74_USB/mzd-bootstrap/run.sh" >/dev/null 2>&1; then
    fail "run.sh must refuse execution without --root outside /tmp/mnt/sd[a-d]1"
else
    pass "run.sh refuses execution without --root outside /tmp/mnt/sd[a-d]1"
fi

# Install via run.sh + stamp suppression
V74_STAMP="$TMP_ROOT/v74-run-stamp"
OUT_V74_INST="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-1" MZD_USB_RUN_STAMP="$V74_STAMP" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
assert_contains "$OUT_V74_INST" "SHA256_VERIFY: PASS" "run.sh verifies SHA256SUMS fail-closed"
assert_contains "$OUT_V74_INST" "VERIFY_OK" "run.sh runs post-install verify cleanly on 74.00.324A"
assert_contains "$OUT_V74_INST" "USB_BOOTSTRAP_DONE: action=install status=ok" "run.sh completes install cleanly"
if [ -f "$V74_STAMP" ]; then
    OUT_V74_DUP="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-dup" MZD_USB_RUN_STAMP="$V74_STAMP" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
    if [ -z "$OUT_V74_DUP" ]; then
        pass "run.sh suppresses duplicate jci-autoupdate re-trigger in the same boot"
    else
        fail "run.sh unexpectedly re-ran despite per-boot stamp ($OUT_V74_DUP)"
    fi
else
    fail "run.sh did not write per-boot completion stamp"
fi

# Open Connect co-residency via run.sh: defers cleanly without modifying Open Connect!
V74_OC_ROOT="$TMP_ROOT/root-v74-oc"
mkdir -p "$V74_OC_ROOT/jci/scripts" "$V74_OC_ROOT/usr/bin"
cp -p "$TMP_ROOT/stock-orig-ref" "$V74_OC_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$V74_OC_ROOT/jci/version.ini"
printf '\177ELF\001\001\001\000mzd-carrier\000' > "$V74_OC_ROOT/usr/bin/open-connect-boot-select"
chmod 755 "$V74_OC_ROOT/usr/bin/open-connect-boot-select"
OUT_V74_OC="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-oc" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_OC_ROOT")"
assert_contains "$OUT_V74_OC" "OPEN_CONNECT_COEXIST_DEFER" "run.sh defers cleanly when Open Connect already dispatches mzd-carrier"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_OC_ROOT/jci/scripts/stage_1.sh"; then
    pass "run.sh leaves stock & Open Connect files 100% untouched on defer"
else
    fail "run.sh modified stage_1.sh during Open Connect defer!"
fi

# OpenSSL fallback test (simulates Stock Mazda 74.00.324A without sha256sum in PATH!)
if command -v openssl >/dev/null 2>&1; then
    NO_SHA_BIN="$TMP_ROOT/no-sha256sum-bin"
    mkdir -p "$NO_SHA_BIN"
    for tool in sh awk cp rm mkdir rmdir chmod wc tr cat dirname sync cmp openssl head dd mv grep; do
        tpath="$(command -v "$tool" 2>/dev/null || true)"
        [ -n "$tpath" ] && ln -s "$tpath" "$NO_SHA_BIN/$tool"
    done
    V74_SSL_ROOT="$TMP_ROOT/root-v74-ssl"
    mkdir -p "$V74_SSL_ROOT/jci/scripts"
    cp -p "$TMP_ROOT/stock-orig-ref" "$V74_SSL_ROOT/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$V74_SSL_ROOT/jci/version.ini"
    OUT_SSL="$(PATH="$NO_SHA_BIN" MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-ssl" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_SSL_ROOT")"
    assert_contains "$OUT_SSL" "SHA256_VERIFY: PASS" "run.sh verifies SHA256SUMS via openssl dgst -sha256 when sha256sum is absent"
    assert_contains "$OUT_SSL" "USB_BOOTSTRAP_DONE: action=install status=ok" "run.sh installs cleanly with openssl SHA-256 fallback"
fi

# Tampered payload fails closed on SHA-256 mismatch (never modifies stage_1.sh!)
V74_TAMP_USB="$TMP_ROOT/usb-v74-tampered"
sh "$USB_BUILDER" --out-dir "$V74_TAMP_USB" >/dev/null
printf '# TAMPERED\n' >> "$V74_TAMP_USB/mzd-bootstrap/mzd-bootstrap.sh"
V74_TAMP_ROOT="$TMP_ROOT/root-v74-tampered"
mkdir -p "$V74_TAMP_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$V74_TAMP_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$V74_TAMP_ROOT/jci/version.ini"
if MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-tamp" sh "$V74_TAMP_USB/mzd-bootstrap/run.sh" --root "$V74_TAMP_ROOT" >/dev/null 2>&1; then
    fail "run.sh must fail closed on tampered mzd-bootstrap.sh!"
else
    pass "run.sh fails closed on SHA-256 tamper"
fi
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_TAMP_ROOT/jci/scripts/stage_1.sh"; then
    pass "Tampered USB leaves target stage_1.sh 100% untouched"
else
    fail "Tampered USB modified stage_1.sh!"
fi

# Plug-and-play uninstall via UNINSTALL_MZD_BOOTSTRAP on run.sh
: > "$V74_USB/UNINSTALL_MZD_BOOTSTRAP"
OUT_V74_UN="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-un" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
assert_contains "$OUT_V74_UN" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "run.sh UNINSTALL_MZD_BOOTSTRAP cleanly uninstalls"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_ROOT/jci/scripts/stage_1.sh"; then
    pass "run.sh uninstall restores byte-identical stock stage_1.sh"
else
    fail "run.sh uninstall did not restore factory stock stage_1.sh"
fi

# Also verify legacy UNINSTALL_GREENLIGHT_BOOTSTRAP marker works cleanly on run.sh
rm -f "$V74_USB/UNINSTALL_MZD_BOOTSTRAP"
sh "$CLI" install --root "$V74_ROOT" >/dev/null
: > "$V74_USB/UNINSTALL_GREENLIGHT_BOOTSTRAP"
OUT_V74_UN_LEG="$(MZD_USB_LOCK_DIR="$TMP_ROOT/run-lock-un-leg" sh "$V74_USB/mzd-bootstrap/run.sh" --root "$V74_ROOT")"
assert_contains "$OUT_V74_UN_LEG" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "run.sh honors legacy UNINSTALL_GREENLIGHT_BOOTSTRAP marker"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$V74_ROOT/jci/scripts/stage_1.sh"; then
    pass "run.sh legacy uninstall marker restores byte-identical stock stage_1.sh"
else
    fail "run.sh legacy uninstall marker did not restore stock stage_1.sh"
fi

# Optional --zip output (reproducible extract-to-USB-root archive + path/symlink guards)
if command -v python3 >/dev/null 2>&1; then
    ZIP_1="$TMP_ROOT/mzd-usb-1.zip"
    ZIP_2="$TMP_ROOT/mzd-usb-2.zip"
    sh "$USB_BUILDER" --zip "$ZIP_1" >/dev/null
    sh "$USB_BUILDER" --zip "$ZIP_2" >/dev/null
    if cmp -s "$ZIP_1" "$ZIP_2"; then
        pass "build-usb-bootstrapper.sh --zip produces byte-for-byte reproducible archive"
    else
        fail "--zip archive was not byte-for-byte reproducible!"
    fi
    if python3 -B - "$ZIP_1" "$V74_UP_TRIGGER" <<'PY'
import sys, zipfile
zf = zipfile.ZipFile(sys.argv[1], "r")
names = set(zf.namelist())
required = {
    "jci-autoupdate",
    sys.argv[2],
    "tweaks.sh",
    "mzd-bootstrap/run.sh",
    "mzd-bootstrap/mzd-bootstrap.sh",
    "mzd-bootstrap/mzd-bootstrap-lib.sh",
    "mzd-bootstrap/mzd-bootstrap-hook.sh",
    "mzd-bootstrap/mzd-bootstrap-hook-lib.sh",
    "mzd-bootstrap/mzd-oem-prompt.sh",
    "mzd-bootstrap/mzd-oem-prompt-http.sh",
    "mzd-bootstrap/mzd-oem-prompt-bundle.sh",
    "mzd-bootstrap/mzd-oem-prompt-opera.sh",
    "mzd-bootstrap/mzd-oem-prompt-actions.sh",
    "mzd-bootstrap/mzd-oem-prompt.js",
    "mzd-bootstrap/SHA256SUMS",
    "LICENSE-MIT-Kenatia.txt",
    "README.txt",
}
missing = required - names
assert not missing, f"missing zip members: {missing}"
assert zf.getinfo("jci-autoupdate").file_size == 0
assert zf.getinfo(sys.argv[2]).file_size == 0
PY
    then
        pass "--zip contains jci-autoupdate, 0-byte .up trigger, run.sh, tweaks.sh & LICENSE-MIT-Kenatia.txt"
    else
        fail "--zip missing required v74 zero-serial members!"
    fi
    if sh "$USB_BUILDER" --zip /etc/evil.zip >/dev/null 2>&1 || sh "$USB_BUILDER" --zip "$SYM_DIR/out.zip" >/dev/null 2>&1; then
        fail "build-usb-bootstrapper.sh --zip must reject /etc and symlinked ancestors"
    else
        pass "build-usb-bootstrapper.sh --zip rejects protected paths & symlinked ancestors"
    fi
fi

# Real /tmp/mnt/sd[a-d]1 live .up trigger evaluation (when running inside isolated container with MZD_TEST_REAL_MNT=1!)
if [ "${MZD_TEST_REAL_MNT:-${GL_TEST_REAL_MNT:-0}}" = "1" ]; then
    echo "  [INFO] Running live Stock 74.00.324A jci-autoupdate .up filename evaluation under real BusyBox..."
    rm -rf /tmp/mnt/sda1 /tmp/mnt/sdb1 /tmp/mnt/sdc1 /tmp/mnt/sdd1
    mkdir -p /tmp/mnt/sda1
    sh "$USB_BUILDER" --out-dir /tmp/mnt/sda1 >/dev/null
    LIVE_ROOT="$TMP_ROOT/root-live-up"
    mkdir -p "$LIVE_ROOT/jci/scripts"
    cp -p "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$LIVE_ROOT/jci/version.ini"

    # Case 1: N=1 single USB -> literal .up filename triggers run.sh and installs cleanly!
    UP_FILE_ON_USB="$(cd /tmp/mnt/sda1 && ls *.up)"
    OUT_UP1="$(HOME=/root MZD_USB_ROOT_DIR="$LIVE_ROOT" MZD_USB_LOCK_DIR="$TMP_ROOT/live-up-lock-1" sh -c "eval \"printf '%s\\n' \\\"${UP_FILE_ON_USB%.up}\\\"\"")"
    assert_contains "$OUT_UP1" "USB_BOOTSTRAP_DONE: action=install status=ok" "Live BusyBox .up trigger (N=1) executed run.sh & installed cleanly"
    if sh "$CLI" verify --root "$LIVE_ROOT" >/dev/null; then
        pass "Live BusyBox .up trigger (N=1) passed post-install verify"
    else
        fail "Live BusyBox .up trigger (N=1) failed verify!"
    fi

    # Case 2: N=2 two USB sticks -> strict [ $N = 1 ] MUST refuse execution!
    mkdir -p /tmp/mnt/sdb1
    sh "$USB_BUILDER" --out-dir /tmp/mnt/sdb1 >/dev/null
    LIVE_ROOT_N2="$TMP_ROOT/root-live-n2"
    mkdir -p "$LIVE_ROOT_N2/jci/scripts"
    cp -p "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT_N2/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$LIVE_ROOT_N2/jci/version.ini"
    HOME=/root MZD_USB_ROOT_DIR="$LIVE_ROOT_N2" MZD_USB_LOCK_DIR="$TMP_ROOT/live-up-lock-2" sh -c "eval \"printf '%s\\n' \\\"${UP_FILE_ON_USB%.up}\\\"\" >/dev/null 2>&1 || true"
    if cmp -s "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT_N2/jci/scripts/stage_1.sh"; then
        pass "Live BusyBox .up trigger (N=2 ambiguous USBs) cleanly refused execution"
    else
        fail "Live BusyBox .up trigger executed despite N=2!"
    fi

    # Case 3: N=1 with UNINSTALL_MZD_BOOTSTRAP -> cleanly restores byte-identical stock!
    rm -rf /tmp/mnt/sdb1
    : > /tmp/mnt/sda1/UNINSTALL_MZD_BOOTSTRAP
    OUT_UP_UN="$(HOME=/root MZD_USB_ROOT_DIR="$LIVE_ROOT" MZD_USB_LOCK_DIR="$TMP_ROOT/live-up-lock-3" sh -c "eval \"printf '%s\\n' \\\"${UP_FILE_ON_USB%.up}\\\"\"")"
    assert_contains "$OUT_UP_UN" "USB_BOOTSTRAP_DONE: action=uninstall status=ok" "Live BusyBox .up trigger (N=1 uninstall) ran cleanly"
    if cmp -s "$TMP_ROOT/stock-orig-ref" "$LIVE_ROOT/jci/scripts/stage_1.sh"; then
        pass "Live BusyBox .up trigger (N=1 uninstall) restored exact stock stage_1.sh"
    else
        fail "Live BusyBox .up trigger uninstall did not restore stock!"
    fi
    rm -rf /tmp/mnt/sda1 /tmp/mnt/sdb1
fi

# ---------------------------------------------------------------------------
# 6. Guided v70/v74 serial installer (serial-install.sh)
# ---------------------------------------------------------------------------
echo "[6/8] Guided v70/v74 serial installer & USB stager"
SER_USB="$TMP_ROOT/serial-usb"
OUT_SER="$(sh "$SERIAL_TOOL" --stage-usb "$SER_USB" --print-only)"
assert_contains "$OUT_SER" "SERIAL_USB_STAGED" "serial-install.sh stages mzd-bootstrap onto USB"
assert_contains "$OUT_SER" "115200 baud, 8N1" "serial-install.sh prints 3.3V UART 115200 8N1 guide"
assert_contains "$OUT_SER" "74.00.324A" "serial-install.sh includes honest 74.00.324A credential note"
assert_contains "$OUT_SER" 'BS_DIR=$(dirname' "P1-2: serial guide computes BS_DIR cleanly"
if [ -f "$SER_USB/mzd-bootstrap/SHA256SUMS" ] \
    && [ -x "$SER_USB/mzd-bootstrap/mzd-bootstrap.sh" ] \
    && [ -x "$SER_USB/mzd-bootstrap/mzd-bootstrap-lib.sh" ] \
    && [ -x "$SER_USB/mzd-bootstrap/mzd-bootstrap-hook.sh" ] \
    && [ -x "$SER_USB/mzd-bootstrap/mzd-bootstrap-hook-lib.sh" ]; then
    pass "serial-install.sh stages executable scripts + SHA256SUMS"
else
    fail "serial-install.sh missing staged files"
fi

# P1-2: Empirically execute the printed Step 1 + Step 2 lookup against a mock /mnt/sda1 tree!
SER_MOCK_MNT="$TMP_ROOT/ser-mnt"
mkdir -p "$SER_MOCK_MNT/sda1"
cp -R "$SER_USB/mzd-bootstrap" "$SER_MOCK_MNT/sda1/"
RESOLVED_BS_DIR=$(dirname "$(ls "$SER_MOCK_MNT"/sd*/mzd-bootstrap/mzd-bootstrap.sh 2>/dev/null | head -n 1)")
if [ -f "$RESOLVED_BS_DIR/SHA256SUMS" ] && [ -f "$RESOLVED_BS_DIR/mzd-bootstrap.sh" ]; then
    pass "P1-2: printed Step 1 BS_DIR resolves directly to SHA256SUMS & scripts (no double path)"
else
    fail "P1-2: resolved BS_DIR ($RESOLVED_BS_DIR) missing SHA256SUMS"
fi

if sh "$SERIAL_TOOL" --stage-usb /etc --print-only >/dev/null 2>&1; then
    fail "serial-install.sh must refuse /etc"
else
    pass "serial-install.sh refuses protected /etc directory"
fi
if sh "$SERIAL_TOOL" --stage-usb "$SYM_DIR/" --print-only >/dev/null 2>&1; then
    fail "P1-3: serial-install.sh must reject trailing-slash symlinked --stage-usb"
else
    pass "P1-3: serial-install.sh rejects trailing-slash symlinked --stage-usb"
fi

# ---------------------------------------------------------------------------
# 7. Real-silicon 74.00.324A polish catches (rootfs filter & ro-USB log flush)
# ---------------------------------------------------------------------------
echo "[7/8] Real-silicon 74.00.324A polish (rootfs status filter & ro-USB buffered log)"

# Catch 2: /proc/mounts has `rootfs / rootfs rw 0 0` before `/dev/ffx01p1 / relfs ro,noatime 0 0`
MOCK_PROC_MOUNTS="$TMP_ROOT/stock-74-proc-mounts"
cat > "$MOCK_PROC_MOUNTS" << 'EOF'
rootfs / rootfs rw 0 0
/dev/ffx01p1 / relfs ro,noatime 0 0
proc /proc proc rw,relatime 0 0
/dev/sdb1 /tmp/mnt/sdb1 vfat ro,noatime,fmask=0022,dmask=0022 0 0
EOF
STATUS_REAL_MOUNTS="$(MZD_BOOTSTRAP_TEST_PROC_MOUNTS="$MOCK_PROC_MOUNTS" sh "$CLI" status --root "$V74_ROOT")"
assert_contains "$STATUS_REAL_MOUNTS" "root_mount_opts:          ro,noatime" "Catch 2: status ignores rootfs and reports /dev/ffx01p1 ro,noatime"
STATUS_MOCK_DEFAULT="$(sh "$CLI" status --root "$V74_ROOT")"
assert_contains "$STATUS_MOCK_DEFAULT" "root_mount_opts:          mock-root" "Catch 2: status still reports mock-root when test fixture unset"

# Catch 1: buffered RAM log flush, ro-USB remount logic, symlink guard, RO-dir resilience & zero-write stamp skip
POLISH_USB="$TMP_ROOT/polish-usb"
POLISH_ROOT="$TMP_ROOT/polish-root"
mkdir -p "$POLISH_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$POLISH_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$POLISH_ROOT/jci/version.ini"
sh "$USB_BUILDER" --out-dir "$POLISH_USB" >/dev/null

RUN_SCRIPT="$POLISH_USB/mzd-bootstrap/run.sh"
if grep -Fq 'mount -o remount,rw "$USB_DIR"' "$RUN_SCRIPT" \
    && grep -Fq 'mount -o remount,ro "$USB_DIR"' "$RUN_SCRIPT" \
    && grep -Fq '/tmp/mnt/sd[a-d]1)' "$RUN_SCRIPT"; then
    pass "Catch 1: run.sh buffers RAM log & scopes ro->rw->sync->ro log flush strictly to /tmp/mnt/sd[a-d]1"
else
    fail "Catch 1: run.sh missing scoped ro->rw->sync->ro USB log flush!"
fi

# Test exact awk ro-detection parser on Stock 74.00.324A /proc/mounts
USB_RO_OPTS="$(awk -v mp="/tmp/mnt/sdb1" '$2 == mp { opts = $4 } END { print opts }' "$MOCK_PROC_MOUNTS")"
case ",$USB_RO_OPTS," in
    *,ro,*) pass "Catch 1: /proc/mounts parser detects ro-automounted /tmp/mnt/sdb1" ;;
    *) fail "Catch 1: failed to detect ro on /tmp/mnt/sdb1 ($USB_RO_OPTS)" ;;
esac

# Writable USB: install flushes full RAM log cleanly & cleans lock dir
POLISH_LOCK="$TMP_ROOT/polish-lock"
POLISH_STAMP="$TMP_ROOT/polish-install.done"
rm -f "$POLISH_STAMP"
MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_ROOT" >/dev/null
if [ -f "$POLISH_USB/mzd-bootstrap-install.log" ] \
    && grep -Fq "SHA256_VERIFY: PASS" "$POLISH_USB/mzd-bootstrap-install.log" \
    && grep -Fq "USB_BOOTSTRAP_DONE: action=install status=ok" "$POLISH_USB/mzd-bootstrap-install.log" \
    && [ ! -d "$POLISH_LOCK" ]; then
    pass "Catch 1: buffered RAM log flushed complete install log & cleaned lock dir"
else
    fail "Catch 1: buffered install log incomplete or lock dir leaked!"
fi

# Double-trigger suppression: stamp present -> ZERO writes to mzd-bootstrap-install.log!
SZ_BEFORE="$(wc -c < "$POLISH_USB/mzd-bootstrap-install.log" | tr -d ' \t\r\n')"
MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_ROOT" >/dev/null
SZ_AFTER="$(wc -c < "$POLISH_USB/mzd-bootstrap-install.log" | tr -d ' \t\r\n')"
if [ "$SZ_BEFORE" = "$SZ_AFTER" ] && [ ! -d "$POLISH_LOCK" ]; then
    pass "Catch 1: suppressed double-trigger leaves USB log completely untouched ($SZ_BEFORE bytes)"
else
    fail "Catch 1: suppressed double-trigger mutated USB log ($SZ_BEFORE -> $SZ_AFTER)!"
fi

# Symlinked mzd-bootstrap-install.log MUST NOT be followed!
POLISH_VICTIM="$TMP_ROOT/polish-victim.txt"
printf 'UNTOUCHED\n' > "$POLISH_VICTIM"
rm -f "$POLISH_USB/mzd-bootstrap-install.log" "$POLISH_STAMP"
ln -s "$POLISH_VICTIM" "$POLISH_USB/mzd-bootstrap-install.log"
MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_ROOT" >/dev/null
if [ "$(cat "$POLISH_VICTIM")" = "UNTOUCHED" ]; then
    pass "Catch 1: flush_usb_log refuses pre-existing symlink at mzd-bootstrap-install.log"
else
    fail "Catch 1: flush_usb_log wrote through symlink!"
fi
rm -f "$POLISH_USB/mzd-bootstrap-install.log"

# Read-only USB dir (chmod 555 when non-root / simulated write failure): install still succeeds rc=0!
POLISH_RO_ROOT="$TMP_ROOT/polish-ro-root"
mkdir -p "$POLISH_RO_ROOT/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$POLISH_RO_ROOT/jci/scripts/stage_1.sh"
cp -p "$V74_ROOT/jci/version.ini" "$POLISH_RO_ROOT/jci/version.ini"
rm -f "$POLISH_STAMP"
chmod 555 "$POLISH_USB"
if MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_RO_ROOT" >/dev/null; then
    pass "Catch 1: run.sh still completes rc=0 when USB dir is read-only"
else
    fail "Catch 1: run.sh failed when USB dir was read-only!"
fi
chmod 755 "$POLISH_USB"

# Abort path MUST preserve non-zero rc AND still flush diagnostic ABORT line to USB log!
rm -f "$POLISH_USB/mzd-bootstrap-install.log" "$POLISH_STAMP"
POLISH_BAD_ROOT="$TMP_ROOT/polish-bad-root"
mkdir -p "$POLISH_BAD_ROOT"
if MZD_USB_LOCK_DIR="$POLISH_LOCK" MZD_USB_RUN_STAMP="$POLISH_STAMP" sh "$RUN_SCRIPT" --root "$POLISH_BAD_ROOT" >/dev/null 2>&1; then
    fail "Catch 1: run.sh must return non-zero on non-CMU rootfs!"
else
    if grep -Fq "ABORT: Not a Mazda Connect CMU rootfs" "$POLISH_USB/mzd-bootstrap-install.log"; then
        pass "Catch 1: abort path preserves non-zero rc and flushes ABORT diagnostic to USB log"
    else
        fail "Catch 1: abort path failed to flush diagnostic to USB log!"
    fi
fi
