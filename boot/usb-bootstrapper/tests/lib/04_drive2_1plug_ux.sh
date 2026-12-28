#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Section 8: Drive #2 1-plug UX, jci-dialog & boot-loop-proof gated reboot
# Sourced by boot/usb-bootstrapper/tests/test-mzd-bootstrap.sh.

# ---------------------------------------------------------------------------
# 8. Drive #2 1-Plug Bootstrap UX: jci-dialog + Boot-Loop-Proof Gated Reboot
# ---------------------------------------------------------------------------
echo "[8/8] Drive #2 1-plug UX (jci-dialog, fresh-install gated reboot, ALREADY_INSTALLED zero-loop & --no-reboot)"

# 8a. Static verification: zero broken com.jci.aapa.Notify, real /jci/tools/jci-dialog + live lockdown
if ! grep -Fq 'com.jci.aapa' "$RUN_SCRIPT" && ! grep -Fq 'com.jci.aapa' "$POLISH_USB/tweaks.sh"; then
    pass "Drive #2: removed broken com.jci.aapa.Notify from both run.sh and tweaks.sh"
else
    fail "Drive #2: stale com.jci.aapa.Notify still present!"
fi
if grep -Fq 'JCI_DIALOG_BIN="/jci/tools/jci-dialog"' "$RUN_SCRIPT" \
    && grep -Fq 'killall jci-dialog' "$RUN_SCRIPT" \
    && grep -Fq 'XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}"' "$RUN_SCRIPT" \
    && grep -Fq '/jci/tools/jci-dialog' "$POLISH_USB/tweaks.sh"; then
    pass "Drive #2: run.sh and tweaks.sh use Stock /jci/tools/jci-dialog with XDG_RUNTIME_DIR=/tmp & killall"
else
    fail "Drive #2: missing /jci/tools/jci-dialog integration!"
fi

# Build mock jci-dialog & mock reboot (asserting USB log + stamp were flushed BEFORE reboot!)
D2_USB="$TMP_ROOT/drive2-livecd-usb"
sh "$USB_BUILDER" --out-dir "$D2_USB" >/dev/null
printf 'schema = 1\n' > "$D2_USB/cmu-boot.toml"
printf '#!/bin/sh\nexit 0\n' > "$D2_USB/mzd-carrier"
chmod 644 "$D2_USB/cmu-boot.toml" "$D2_USB/mzd-carrier"
D2_RUN="$D2_USB/mzd-bootstrap/run.sh"

D2_DIALOG_LOG="$TMP_ROOT/d2-dialog.log"
D2_REBOOT_LOG="$TMP_ROOT/d2-reboot.log"
D2_MOCK_DIALOG="$TMP_ROOT/mock-jci-dialog"
D2_MOCK_REBOOT="$TMP_ROOT/mock-reboot"

cat > "$D2_MOCK_DIALOG" << EOF
#!/bin/sh
printf 'DIALOG: %s\n' "\$*" >> "$D2_DIALOG_LOG"
exit 0
EOF
cat > "$D2_MOCK_REBOOT" << EOF
#!/bin/sh
log_has_done=0
if [ -f "$D2_USB/mzd-bootstrap-install.log" ] && grep -Fq "USB_BOOTSTRAP_DONE: action=install status=ok" "$D2_USB/mzd-bootstrap-install.log"; then
    log_has_done=1
fi
printf 'REBOOT: log_flushed=%s\n' "\$log_has_done" >> "$D2_REBOOT_LOG"
exit 0
EOF
chmod 755 "$D2_MOCK_DIALOG" "$D2_MOCK_REBOOT"

mk_d2_root() {
    rdir="$1"
    rm -rf "$rdir"
    mkdir -p "$rdir/jci/scripts" "$rdir/tmp"
    cp -p "$TMP_ROOT/stock-orig-ref" "$rdir/jci/scripts/stage_1.sh"
    cp -p "$V74_ROOT/jci/version.ini" "$rdir/jci/version.ini"
}

# 8b. Fresh install + Live-CD -> jci-dialog + log flushed BEFORE single auto-reboot!
D2_ROOT_1="$TMP_ROOT/d2-root-fresh"
mk_d2_root "$D2_ROOT_1"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
rm -f "$D2_USB/mzd-bootstrap-install.log" "$TMP_ROOT/d2-stamp-1"
OUT_D2_FRESH="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-1" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-1" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1"
)"
assert_contains "$OUT_D2_FRESH" "AUTO_REBOOT: fresh_install=1 live_cd=1" "Drive #2: fresh Live-CD install triggers gated auto-reboot"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Drive #2: fresh Live-CD install calls reboot exactly once"
assert_contains "$(cat "$D2_REBOOT_LOG")" "REBOOT: log_flushed=1" "Drive #2: USB install log flushed & synced BEFORE reboot"
assert_contains "$(cat "$D2_DIALOG_LOG")" "--info --title=mzd-boot --text=mzd-boot installed! Rebooting... --no-cancel" "Drive #2: fresh Live-CD install displays jci-dialog reboot notice"
assert_eq "$(grep -Fc 'USB_BOOTSTRAP_DONE: action=install status=ok' "$D2_USB/mzd-bootstrap-install.log")" "1" "Drive #2: flush-before-reboot does not double-write USB log on exit"

# 8c. ALREADY_INSTALLED + Live-CD + NO boot-state -> ZERO reboot + visible ready jci-dialog!
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
rm -f "$TMP_ROOT/d2-stamp-2"
OUT_D2_HOTPLUG="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-2" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-2" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1"
)"
assert_contains "$OUT_D2_HOTPLUG" "ALREADY_INSTALLED" "Drive #2: second run on installed root reports ALREADY_INSTALLED"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: ALREADY_INSTALLED NEVER auto-reboots (boot-loop-proof)"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot." "Drive #2: ALREADY_INSTALLED hot-plug (no boot-state) shows ready jci-dialog"

# 8d. ALREADY_INSTALLED + Live-CD + /tmp/.mzd-boot-state PRESENT -> silent (0 reboot, 0 dialog)!
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
rm -f "$TMP_ROOT/d2-stamp-3"
printf 'ran\n' > "$D2_ROOT_1/tmp/.mzd-boot-state"
OUT_D2_SILENT="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-3" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-3" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1"
)"
assert_contains "$OUT_D2_SILENT" "NOTIFY_SKIPPED: already_installed and boot_state_present" "Drive #2: ALREADY_INSTALLED with boot-state logs silent skip"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: ALREADY_INSTALLED with boot-state never reboots"
assert_eq "$(wc -l < "$D2_DIALOG_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: ALREADY_INSTALLED with boot-state stays silent (zero nag)"

# 8e. Fresh install + Live-CD + --no-reboot CLI flag -> 0 reboot!
D2_ROOT_NORB1="$TMP_ROOT/d2-root-noreboot-cli"
mk_d2_root "$D2_ROOT_NORB1"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
OUT_D2_NORB1="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-nr1" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-nr1" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_NORB1" --no-reboot
)"
assert_contains "$OUT_D2_NORB1" "AUTO_REBOOT_SKIPPED: no_reboot_flag" "Drive #2: --no-reboot suppresses fresh-install auto-reboot"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: --no-reboot calls reboot 0 times"

# 8f. Fresh install + Live-CD + MZD_USB_NO_REBOOT=1 env var -> 0 reboot!
D2_ROOT_NORB2="$TMP_ROOT/d2-root-noreboot-env"
mk_d2_root "$D2_ROOT_NORB2"
: > "$D2_REBOOT_LOG"
OUT_D2_NORB2="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-nr2" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-nr2" \
    MZD_USB_NO_REBOOT=1 \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_NORB2"
)"
assert_contains "$OUT_D2_NORB2" "AUTO_REBOOT_SKIPPED: no_reboot_flag" "Drive #2: MZD_USB_NO_REBOOT=1 suppresses fresh-install auto-reboot"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: MZD_USB_NO_REBOOT=1 calls reboot 0 times"

# 8g. Fresh install + Live-CD + /tmp/.mzd-boot-state ALREADY present -> 0 reboot!
D2_ROOT_BS="$TMP_ROOT/d2-root-bootstate"
mk_d2_root "$D2_ROOT_BS"
printf 'ran\n' > "$D2_ROOT_BS/tmp/.mzd-boot-state"
: > "$D2_REBOOT_LOG"
OUT_D2_BS="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-bs" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-bs" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_BS"
)"
assert_contains "$OUT_D2_BS" "AUTO_REBOOT_SKIPPED: boot_state_present" "Drive #2: existing .mzd-boot-state blocks auto-reboot even on fresh install"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: boot-state guard calls reboot 0 times"

# 8h. MZD_BOOTSTRAP_UPGRADED & MZD_BOOTSTRAP_REPAIRED + Live-CD -> gated auto-reboot!
D2_ROOT_UP="$TMP_ROOT/d2-root-upgrade"
mk_d2_root "$D2_ROOT_UP"
cat > "$D2_ROOT_UP/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN MZD-BOOT BOOTSTRAP
if [ -x /jci/scripts/mzd-bootstrap-hook.sh ]; then /jci/scripts/mzd-bootstrap-hook.sh || true; fi
# END MZD-BOOT BOOTSTRAP
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$HOOK" "$D2_ROOT_UP/jci/scripts/mzd-bootstrap-hook.sh"
chmod 755 "$D2_ROOT_UP/jci/scripts/stage_1.sh" "$D2_ROOT_UP/jci/scripts/mzd-bootstrap-hook.sh"
: > "$D2_REBOOT_LOG"
OUT_D2_UP="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-up" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-up" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_UP"
)"
assert_contains "$OUT_D2_UP" "MZD_BOOTSTRAP_UPGRADED" "Drive #2: sync->async upgrade detected"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Drive #2: UPGRADED + Live-CD triggers single auto-reboot"

# Remove hook script on upgraded root -> REPAIRED triggers auto-reboot!
rm -f "$D2_ROOT_UP/jci/scripts/mzd-bootstrap-hook.sh"
: > "$D2_REBOOT_LOG"
OUT_D2_REP="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-rep" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-rep" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_UP"
)"
assert_contains "$OUT_D2_REP" "MZD_BOOTSTRAP_REPAIRED" "Drive #2: missing hook triggers self-heal repair"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "Drive #2: REPAIRED + Live-CD triggers single auto-reboot"

# 8i. OPEN_CONNECT_COEXIST_DEFER + Live-CD -> NEVER auto-reboots!
D2_ROOT_OC="$TMP_ROOT/d2-root-oc"
mk_d2_root "$D2_ROOT_OC"
mkdir -p "$D2_ROOT_OC/usr/bin"
printf '\177ELF\001\001\001\000mzd-carrier\000' > "$D2_ROOT_OC/usr/bin/open-connect-boot-select"
chmod 755 "$D2_ROOT_OC/usr/bin/open-connect-boot-select"
: > "$D2_REBOOT_LOG"
OUT_D2_OC="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-oc" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-oc" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_OC"
)"
assert_contains "$OUT_D2_OC" "OPEN_CONNECT_COEXIST_DEFER" "Drive #2: Open Connect defer detected on Live-CD USB"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: OPEN_CONNECT_COEXIST_DEFER NEVER auto-reboots"

# 8j. Bootstrap-only USB (no Live-CD) & symlinked Live-CD payloads -> NEVER auto-reboots!
D2_USB_NO_LIVE="$TMP_ROOT/drive2-bs-only-usb"
sh "$USB_BUILDER" --out-dir "$D2_USB_NO_LIVE" >/dev/null
D2_ROOT_BSO="$TMP_ROOT/d2-root-bso"
mk_d2_root "$D2_ROOT_BSO"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-bso" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-bso" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_USB_NO_LIVE/mzd-bootstrap/run.sh" --root "$D2_ROOT_BSO" >/dev/null
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: bootstrap-only USB (no Live-CD) does not auto-reboot"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot installed! Unplug USB, insert your mzd-boot SD/USB drive" "Drive #2: bootstrap-only USB shows SD-insert jci-dialog"

# Symlinked mzd-carrier on USB must NOT count as valid Live-CD!
printf 'schema = 1\n' > "$D2_USB_NO_LIVE/cmu-boot.toml"
ln -s /bin/sh "$D2_USB_NO_LIVE/mzd-carrier"
D2_ROOT_SYM="$TMP_ROOT/d2-root-sym"
mk_d2_root "$D2_ROOT_SYM"
: > "$D2_REBOOT_LOG"
MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-sym" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-sym" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_USB_NO_LIVE/mzd-bootstrap/run.sh" --root "$D2_ROOT_SYM" >/dev/null
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: symlinked Live-CD payloads rejected (no auto-reboot)"

# 8k. Uninstall on Live-CD USB -> 0 reboot + uninstall jci-dialog!
: > "$D2_USB/UNINSTALL_MZD_BOOTSTRAP"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
MZD_USB_LOCK_DIR="$TMP_ROOT/d2-lock-un" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/d2-stamp-un" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$D2_ROOT_1" >/dev/null
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "0" "Drive #2: uninstall on Live-CD USB never auto-reboots"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot uninstalled. Stock Mazda Connect restored." "Drive #2: uninstall displays jci-dialog notice"

# 8l. P1-1 regression: 1-step zero-serial upgrade of pre-#30 `# BEGIN GREENLIGHT BOOTSTRAP` via BOTH run.sh & tweaks.sh!
rm -f "$D2_USB/UNINSTALL_MZD_BOOTSTRAP"
mk_legacy_greenlight_root() {
    rdir="$1"
    mk_d2_root "$rdir"
    cat > "$rdir/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT BOOTSTRAP
if [ -x /jci/scripts/greenlight-bootstrap-hook.sh ]; then
    setsid /jci/scripts/greenlight-bootstrap-hook.sh </dev/null >/dev/null 2>&1 &
fi
# END GREENLIGHT BOOTSTRAP
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
    cp -p "$TMP_ROOT/stock-orig-ref" "$rdir/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
    printf '#!/bin/sh\nexit 0\n' > "$rdir/jci/scripts/greenlight-bootstrap-hook.sh"
    chmod 755 "$rdir/jci/scripts/stage_1.sh" "$rdir/jci/scripts/greenlight-bootstrap-hook.sh"
}

# 8l-1: 74.00.324A+ zero-serial run.sh 1-step upgrade + verify + Live-CD auto-reboot + 0-byte-diff uninstall
P1_RUN_ROOT="$TMP_ROOT/p1-legacy-run-root"
mk_legacy_greenlight_root "$P1_RUN_ROOT"
: > "$D2_DIALOG_LOG"
: > "$D2_REBOOT_LOG"
OUT_P1_RUN="$(
    MZD_USB_LOCK_DIR="$TMP_ROOT/p1-lock-run" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p1-stamp-run" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$P1_RUN_ROOT"
)"
assert_contains "$OUT_P1_RUN" "MZD_BOOTSTRAP_INSTALLED" "P1-1: run.sh migrates pre-#30 GREENLIGHT BOOTSTRAP in 1 step"
assert_contains "$OUT_P1_RUN" "VERIFY_OK" "P1-1: run.sh passes post-upgrade verify on legacy CMU"
assert_contains "$OUT_P1_RUN" "USB_BOOTSTRAP_DONE: action=install status=ok" "P1-1: run.sh completes legacy upgrade status=ok"
assert_eq "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" "1" "P1-1: run.sh Live-CD legacy upgrade triggers single auto-reboot"
assert_contains "$(cat "$D2_DIALOG_LOG")" "mzd-boot installed! Rebooting..." "P1-1: run.sh displays jci-dialog reboot notice after legacy upgrade"
if ! grep -Fq 'GREENLIGHT BOOTSTRAP' "$P1_RUN_ROOT/jci/scripts/stage_1.sh" \
    && grep -Fq 'MZD-BOOT BOOTSTRAP' "$P1_RUN_ROOT/jci/scripts/stage_1.sh" \
    && [ ! -e "$P1_RUN_ROOT/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$P1_RUN_ROOT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ] \
    && cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_RUN_ROOT/jci/scripts/stage_1.sh.mzd-boot-orig"; then
    pass "P1-1: run.sh preserved true factory backup and cleaned legacy files"
else
    fail "P1-1: run.sh legacy migration state mismatch!"
fi
sh "$CLI" uninstall --root "$P1_RUN_ROOT" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_RUN_ROOT/jci/scripts/stage_1.sh"; then
    pass "P1-1: uninstall after run.sh legacy upgrade restores 0-byte-diff factory stage_1.sh"
else
    fail "P1-1: uninstall after run.sh legacy upgrade did not restore exact factory stage_1.sh"
fi

# 8l-2: Pre-59.00.502 tweaks.sh 1-step upgrade + verify + 0-byte-diff uninstall
P1_TW_ROOT="$TMP_ROOT/p1-legacy-tweaks-root"
mk_legacy_greenlight_root "$P1_TW_ROOT"
OUT_P1_TW="$(sh "$D2_USB/tweaks.sh" --root "$P1_TW_ROOT")"
assert_contains "$OUT_P1_TW" "MZD_BOOTSTRAP_INSTALLED" "P1-1: tweaks.sh migrates pre-#30 GREENLIGHT BOOTSTRAP in 1 step"
assert_contains "$OUT_P1_TW" "VERIFY_OK" "P1-1: tweaks.sh passes post-upgrade verify on legacy CMU"
assert_contains "$OUT_P1_TW" "USB_BOOTSTRAP_DONE: action=install status=ok" "P1-1: tweaks.sh completes legacy upgrade status=ok"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_TW_ROOT/jci/scripts/stage_1.sh.mzd-boot-orig" \
    && [ ! -e "$P1_TW_ROOT/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$P1_TW_ROOT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ]; then
    pass "P1-1: tweaks.sh preserved true factory backup and cleaned legacy files"
else
    fail "P1-1: tweaks.sh legacy migration state mismatch!"
fi
sh "$CLI" uninstall --root "$P1_TW_ROOT" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$P1_TW_ROOT/jci/scripts/stage_1.sh"; then
    pass "P1-1: uninstall after tweaks.sh legacy upgrade restores 0-byte-diff factory stage_1.sh"
else
    fail "P1-1: uninstall after tweaks.sh legacy upgrade did not restore exact factory stage_1.sh"
fi

# 8l-3: Unbalanced legacy GREENLIGHT BOOTSTRAP marker still fails closed via run.sh without touching stage_1.sh
P1_UNBAL_ROOT="$TMP_ROOT/p1-legacy-unbal-root"
mk_d2_root "$P1_UNBAL_ROOT"
cat > "$P1_UNBAL_ROOT/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT BOOTSTRAP
echo "UNBALANCED_BODY_MUST_SURVIVE"
EOF
chmod 755 "$P1_UNBAL_ROOT/jci/scripts/stage_1.sh"
: > "$D2_REBOOT_LOG"
if MZD_USB_LOCK_DIR="$TMP_ROOT/p1-lock-unbal" \
    MZD_USB_RUN_STAMP="$TMP_ROOT/p1-stamp-unbal" \
    MZD_USB_JCI_DIALOG="$D2_MOCK_DIALOG" \
    MZD_USB_REBOOT_CMD="$D2_MOCK_REBOOT" \
    sh "$D2_RUN" --root "$P1_UNBAL_ROOT" >/dev/null 2>&1; then
    fail "P1-1: run.sh must fail closed on unbalanced legacy marker!"
else
    if grep -Fq 'UNBALANCED_BODY_MUST_SURVIVE' "$P1_UNBAL_ROOT/jci/scripts/stage_1.sh" \
        && [ "$(wc -l < "$D2_REBOOT_LOG" | tr -d ' \t\r\n')" -eq 0 ]; then
        pass "P1-1: run.sh fails closed on unbalanced legacy marker with 0 writes and 0 reboot"
    else
        fail "P1-1: unbalanced legacy rejection damaged stage_1.sh or rebooted!"
    fi
fi
