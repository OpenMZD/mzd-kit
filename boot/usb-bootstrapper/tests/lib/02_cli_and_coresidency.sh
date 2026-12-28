#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Sections 3-4: CLI install/verify/uninstall & Open Connect co-residency matrix
# Sourced by boot/usb-bootstrapper/tests/test-mzd-bootstrap.sh.

# ---------------------------------------------------------------------------
# 3. Standalone install / verify / status / uninstall (byte-identical restore!)
# ---------------------------------------------------------------------------
echo "[3/8] Bone-stock install, verify, trailing exit 0, symlink guard & byte-identical uninstall"
ROOT_STOCK="$TMP_ROOT/root-stock"
mkdir -p "$ROOT_STOCK/jci/scripts"
cat > "$ROOT_STOCK/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
chmod 755 "$ROOT_STOCK/jci/scripts/stage_1.sh"
cp -p "$ROOT_STOCK/jci/scripts/stage_1.sh" "$TMP_ROOT/stock-orig-ref"

OUT_INST="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_INST" "MZD_BOOTSTRAP_INSTALLED" "Fresh install succeeds on stock root"

# Hook must appear strictly BEFORE trailing `exit 0` AND launch asynchronously (0 ms stock delay!)
HOOK_LINE=$(grep -n 'mzd-bootstrap-hook.sh' "$ROOT_STOCK/jci/scripts/stage_1.sh" | head -n 1 | cut -d: -f1)
EXIT_LINE=$(grep -n '^exit 0$' "$ROOT_STOCK/jci/scripts/stage_1.sh" | head -n 1 | cut -d: -f1)
if [ "$HOOK_LINE" -lt "$EXIT_LINE" ]; then
    pass "Hook inserted before trailing exit 0 (line $HOOK_LINE < $EXIT_LINE)"
else
    fail "Hook placed after exit 0 ($HOOK_LINE >= $EXIT_LINE)"
fi
if grep -Fq 'setsid /jci/scripts/mzd-bootstrap-hook.sh </dev/null >/tmp/mzd-bootstrap-hook.log 2>&1 &' "$ROOT_STOCK/jci/scripts/stage_1.sh"; then
    pass "Catch #2: stage_1.sh launches bootstrap hook detached via setsid & (0 ms stock delay)"
else
    fail "Catch #2: stage_1.sh hook is not detached async!"
fi

# Catch #4: zero BusyBox-incompatible `grep -Fxq` / `grep -Eqi` / `head -c` in mzd-bootstrap{,-lib}.sh!
if ! awk '!/^[[:space:]]*#/' "$CLI" "$CLI_LIB" | grep -Eq 'grep[[:space:]]+-[a-zA-Z]*[FxE]|head[[:space:]]+-c'; then
    pass "Catch #4: zero BusyBox-incompatible grep -F/-x/-E or head -c calls in mzd-bootstrap{,-lib}.sh"
else
    fail "Catch #4: BusyBox-incompatible grep/head flag still present in mzd-bootstrap{,-lib}.sh!"
fi

# Catch #2 upgrade test: older synchronous `# BEGIN MZD-BOOT BOOTSTRAP` block upgrades cleanly to async!
ROOT_SYNC_UP="$TMP_ROOT/root-sync-upgrade"
mkdir -p "$ROOT_SYNC_UP/jci/scripts"
cat > "$ROOT_SYNC_UP/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN MZD-BOOT BOOTSTRAP
if [ -x /jci/scripts/mzd-bootstrap-hook.sh ]; then /jci/scripts/mzd-bootstrap-hook.sh || true; fi
# END MZD-BOOT BOOTSTRAP
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_SYNC_UP/jci/scripts/stage_1.sh.mzd-boot-orig"
cp -f "$HOOK" "$ROOT_SYNC_UP/jci/scripts/mzd-bootstrap-hook.sh"
chmod 755 "$ROOT_SYNC_UP/jci/scripts/stage_1.sh" "$ROOT_SYNC_UP/jci/scripts/mzd-bootstrap-hook.sh"
OUT_UP="$(sh "$CLI" install --root "$ROOT_SYNC_UP")"
assert_contains "$OUT_UP" "MZD_BOOTSTRAP_UPGRADED" "Catch #2: older synchronous bootstrap block upgrades cleanly to async"
if grep -Fq 'setsid /jci/scripts/mzd-bootstrap-hook.sh </dev/null >/tmp/mzd-bootstrap-hook.log 2>&1 &' "$ROOT_SYNC_UP/jci/scripts/stage_1.sh" \
    && [ "$(grep -Fc '# BEGIN MZD-BOOT BOOTSTRAP' "$ROOT_SYNC_UP/jci/scripts/stage_1.sh")" -eq 1 ]; then
    pass "Catch #2: upgraded stage_1.sh has single async detached block"
else
    fail "Catch #2: sync->async upgrade failed"
fi
OUT_UP_VER="$(sh "$CLI" verify --root "$ROOT_SYNC_UP")"
assert_contains "$OUT_UP_VER" "VERIFY_OK" "Catch #2: verify passes after sync->async upgrade"

OUT_IDEM="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_IDEM" "ALREADY_INSTALLED" "Re-running install is idempotent"

# P2-1: Outdated/modified hook content with async marker already present refreshes HOOK_DST via cmp -s!
printf '#!/bin/sh\n# older hook\nexit 0\n' > "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh"
chmod 755 "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh"
OUT_HUP="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_HUP" "MZD_BOOTSTRAP_HOOK_UPDATED" "P2-1: modified HOOK_DST refreshes cleanly when async marker already present"
if cmp -s "$HOOK" "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh" \
    && [ "$(grep -Fc '# BEGIN MZD-BOOT BOOTSTRAP' "$ROOT_STOCK/jci/scripts/stage_1.sh")" -eq 1 ]; then
    pass "P2-1: hook refresh matched HOOK_SRC without duplicating marker block"
else
    fail "P2-1: hook refresh failed or duplicated marker block"
fi

# P2-3: Removing HOOK_DST while marker exists triggers self-heal repair instead of false ALREADY_INSTALLED
rm -f "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh"
OUT_HEAL="$(sh "$CLI" install --root "$ROOT_STOCK")"
assert_contains "$OUT_HEAL" "MZD_BOOTSTRAP_REPAIRED" "P2-3: missing HOOK_DST self-heals instead of false ALREADY_INSTALLED"
if [ -x "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh" ] \
    && [ "$(grep -Fc '# BEGIN MZD-BOOT BOOTSTRAP' "$ROOT_STOCK/jci/scripts/stage_1.sh")" -eq 1 ]; then
    pass "P2-3: self-heal restored +x hook without duplicating marker block"
else
    fail "P2-3: self-heal failed or duplicated marker block"
fi

OUT_VER="$(sh "$CLI" verify --root "$ROOT_STOCK")"
assert_contains "$OUT_VER" "VERIFY_OK" "verify passes after install"

OUT_STAT="$(sh "$CLI" status --root "$ROOT_STOCK")"
assert_contains "$OUT_STAT" "installed:                yes" "status reports installed=yes"
assert_contains "$OUT_STAT" "open_connect_detected:    no" "status reports open_connect_detected=no"

OUT_UN="$(sh "$CLI" uninstall --root "$ROOT_STOCK")"
assert_contains "$OUT_UN" "RESTORED_STAGE1_EXACT_BACKUP" "uninstall restores exact factory backup"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_STOCK/jci/scripts/stage_1.sh"; then
    pass "Uninstalled stage_1.sh is byte-identical to factory stock"
else
    fail "Uninstalled stage_1.sh differs from factory stock"
fi
if [ ! -e "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook.sh" ] \
    && [ ! -e "$ROOT_STOCK/jci/scripts/mzd-bootstrap-hook-lib.sh" ] \
    && [ ! -e "$ROOT_STOCK/jci/scripts/stage_1.sh.mzd-boot-orig" ]; then
    pass "Zero residual files left behind after uninstall"
else
    fail "Residual bootstrap files remain after uninstall"
fi

# Symlink refusal test on stage_1.sh
ROOT_SYM="$TMP_ROOT/root-sym"
mkdir -p "$ROOT_SYM/jci/scripts"
ln -s /etc/hosts "$ROOT_SYM/jci/scripts/stage_1.sh"
if sh "$CLI" install --root "$ROOT_SYM" >/dev/null 2>&1; then
    fail "Installer must refuse symlinked stage_1.sh"
else
    pass "Installer refuses symlinked stage_1.sh"
fi

# Unbalanced marker protection on uninstall (restores from backup instead of truncating!)
ROOT_UNBAL="$TMP_ROOT/root-unbal"
mkdir -p "$ROOT_UNBAL/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_UNBAL/jci/scripts/stage_1.sh"
sh "$CLI" install --root "$ROOT_UNBAL" >/dev/null
# Corrupt stage_1.sh by removing END marker
grep -v '^# END MZD-BOOT BOOTSTRAP$' "$ROOT_UNBAL/jci/scripts/stage_1.sh" > "$ROOT_UNBAL/jci/scripts/stage_1.sh.corrupt"
mv -f "$ROOT_UNBAL/jci/scripts/stage_1.sh.corrupt" "$ROOT_UNBAL/jci/scripts/stage_1.sh"
OUT_UNBAL="$(sh "$CLI" uninstall --root "$ROOT_UNBAL")"
assert_contains "$OUT_UNBAL" "RESTORED_STAGE1_FROM_BACKUP_AFTER_UNBALANCED_MARKERS" "Unbalanced markers safely restore from backup"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_UNBAL/jci/scripts/stage_1.sh"; then
    pass "stage_1.sh intact after unbalanced-marker recovery"
else
    fail "stage_1.sh damaged after unbalanced-marker recovery"
fi

# ---------------------------------------------------------------------------
# 4. Mandatory Invariant: Side-by-Side Open Connect Co-Residency Matrix & Legacy Migration
# ---------------------------------------------------------------------------
echo "[4/8] Open Connect side-by-side co-residency matrix & legacy migration"

# Case A: Open Connect already dispatches `mzd-carrier` (or legacy `greenlight-boot`) -> install defers cleanly!
ROOT_OC_A="$TMP_ROOT/root-oc-a"
mkdir -p "$ROOT_OC_A/jci/scripts" "$ROOT_OC_A/tmp/mnt/data_persist/dev/openconnect"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_A/jci/scripts/stage_1.sh"
cat > "$ROOT_OC_A/jci/scripts/boot-select.sh" << 'EOF'
#!/bin/sh
# Open Connect boot-select carrier
/mnt/cmuboot/mzd-carrier boot --boot-dir /mnt/cmuboot
EOF
chmod 755 "$ROOT_OC_A/jci/scripts/boot-select.sh"
cp -p "$ROOT_OC_A/jci/scripts/boot-select.sh" "$TMP_ROOT/oc-boot-select-ref"

OUT_OC_A="$(sh "$CLI" install --root "$ROOT_OC_A")"
assert_contains "$OUT_OC_A" "OPEN_CONNECT_COEXIST_DEFER" "Case A: defers cleanly when Open Connect already dispatches mzd-carrier"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_A/jci/scripts/stage_1.sh" \
    && cmp -s "$TMP_ROOT/oc-boot-select-ref" "$ROOT_OC_A/jci/scripts/boot-select.sh" \
    && [ ! -e "$ROOT_OC_A/jci/scripts/mzd-bootstrap-hook.sh" ]; then
    pass "Case A: zero modifications to stock or Open Connect files"
else
    fail "Case A: unexpectedly modified files during defer"
fi
OUT_VER_A="$(sh "$CLI" verify --root "$ROOT_OC_A")"
assert_contains "$OUT_VER_A" "VERIFY_OK: deferred cleanly" "Case A: verify passes in deferred co-residency mode"

# Case B: Open Connect installed WITHOUT carrier dispatch -> non-destructive co-resident install & uninstall
ROOT_OC_B="$TMP_ROOT/root-oc-b"
mkdir -p "$ROOT_OC_B/jci/scripts" "$ROOT_OC_B/usr/bin"
cat > "$ROOT_OC_B/jci/scripts/startup-hook.sh" << 'EOF'
#!/bin/sh
# Open Connect startup-hook (no carrier module)
echo "OPEN_CONNECT_ALIVE"
EOF
cat > "$ROOT_OC_B/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# Open Connect stage_1 customization
/jci/scripts/startup-hook.sh || true
exit 0
EOF
chmod 755 "$ROOT_OC_B/jci/scripts/startup-hook.sh" "$ROOT_OC_B/jci/scripts/stage_1.sh"
cp -p "$ROOT_OC_B/jci/scripts/stage_1.sh" "$TMP_ROOT/oc-b-stage1-ref"
cp -p "$ROOT_OC_B/jci/scripts/startup-hook.sh" "$TMP_ROOT/oc-b-startup-ref"

OUT_OC_B="$(sh "$CLI" install --root "$ROOT_OC_B")"
assert_contains "$OUT_OC_B" "co-resident with Open Connect" "Case B: installs co-resident hook when Open Connect lacks carrier"
if grep -Fq '/jci/scripts/startup-hook.sh' "$ROOT_OC_B/jci/scripts/stage_1.sh" \
    && cmp -s "$TMP_ROOT/oc-b-startup-ref" "$ROOT_OC_B/jci/scripts/startup-hook.sh"; then
    pass "Case B: Open Connect hook & files 100% preserved after install"
else
    fail "Case B: Open Connect damaged by install"
fi
sh "$CLI" uninstall --root "$ROOT_OC_B" >/dev/null
if cmp -s "$TMP_ROOT/oc-b-stage1-ref" "$ROOT_OC_B/jci/scripts/stage_1.sh" \
    && cmp -s "$TMP_ROOT/oc-b-startup-ref" "$ROOT_OC_B/jci/scripts/startup-hook.sh"; then
    pass "Case B: uninstall removes ONLY mzd-bootstrap, leaving Open Connect intact"
else
    fail "Case B: uninstall broke Open Connect!"
fi

# Case C: mzd-bootstrap installed FIRST, then Open Connect edits stage_1.sh LATER!
ROOT_OC_C="$TMP_ROOT/root-oc-c"
mkdir -p "$ROOT_OC_C/jci/scripts"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_C/jci/scripts/stage_1.sh"
sh "$CLI" install --root "$ROOT_OC_C" >/dev/null
# Simulate Open Connect appending a custom hook line AFTER mzd-bootstrap was installed
printf '# OPEN_CONNECT_ADDED_LATER\n/jci/scripts/oc-custom.sh || true\n' >> "$ROOT_OC_C/jci/scripts/stage_1.sh"
OUT_OC_C="$(sh "$CLI" uninstall --root "$ROOT_OC_C")"
assert_contains "$OUT_OC_C" "REMOVED_MZD_BOOTSTRAP_BLOCK_ONLY" "Case C: detects later third-party edits and strips ONLY mzd-boot block"
if grep -Fq '# OPEN_CONNECT_ADDED_LATER' "$ROOT_OC_C/jci/scripts/stage_1.sh" \
    && grep -Fq '/jci/scripts/oc-custom.sh' "$ROOT_OC_C/jci/scripts/stage_1.sh" \
    && ! grep -Fq 'MZD-BOOT BOOTSTRAP' "$ROOT_OC_C/jci/scripts/stage_1.sh"; then
    pass "Case C: Open Connect edits added AFTER install survive mzd-bootstrap uninstall!"
else
    fail "Case C: uninstall clobbered Open Connect edits added after install!"
fi

# Case D: Legacy `# BEGIN GREENLIGHT CARRIER HOOK` detected cleanly & migrated with --upgrade-legacy
ROOT_LEG="$TMP_ROOT/root-legacy"
mkdir -p "$ROOT_LEG/jci/scripts"
cat > "$ROOT_LEG/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT CARRIER HOOK
if [ -x /jci/scripts/greenlight-carrier-hook.sh ]; then /jci/scripts/greenlight-carrier-hook.sh || true; fi
# END GREENLIGHT CARRIER HOOK
# Stock Mazda Connect v74 stage_1.sh
echo "STOCK_STAGE_1_BODY"
exit 0
EOF
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG/jci/scripts/stage_1.sh.greenlight-orig"
printf '#!/bin/sh\nexit 0\n' > "$ROOT_LEG/jci/scripts/greenlight-carrier-hook.sh"
chmod 755 "$ROOT_LEG/jci/scripts/stage_1.sh" "$ROOT_LEG/jci/scripts/greenlight-carrier-hook.sh"

OUT_LEG1="$(sh "$CLI" install --root "$ROOT_LEG")"
assert_contains "$OUT_LEG1" "LEGACY_HOOK_PRESENT" "Case D: refuses double-hooking legacy carrier hook without --upgrade-legacy"
OUT_LEG2="$(sh "$CLI" install --root "$ROOT_LEG" --upgrade-legacy)"
assert_contains "$OUT_LEG2" "MZD_BOOTSTRAP_INSTALLED" "Case D: --upgrade-legacy migrates legacy carrier hook cleanly"
if ! grep -Fq 'GREENLIGHT CARRIER HOOK' "$ROOT_LEG/jci/scripts/stage_1.sh" \
    && grep -Fq 'MZD-BOOT BOOTSTRAP' "$ROOT_LEG/jci/scripts/stage_1.sh" \
    && [ ! -e "$ROOT_LEG/jci/scripts/greenlight-carrier-hook.sh" ]; then
    pass "Case D: legacy carrier hook replaced cleanly without duplication"
else
    fail "Case D: legacy carrier migration left duplicates"
fi
sh "$CLI" uninstall --root "$ROOT_LEG" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG/jci/scripts/stage_1.sh"; then
    pass "Case D: uninstall after legacy carrier upgrade still restores true factory original"
else
    fail "Case D: uninstall after legacy carrier upgrade lost factory original"
fi

# Case D2: Legacy `# BEGIN GREENLIGHT BOOTSTRAP` migrated with --upgrade-legacy AND directly uninstallable to 0-byte-diff stock!
ROOT_LEG_BS="$TMP_ROOT/root-legacy-bs"
mkdir -p "$ROOT_LEG_BS/jci/scripts"
cat > "$ROOT_LEG_BS/jci/scripts/stage_1.sh" << 'EOF'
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
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_BS/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
printf '#!/bin/sh\nexit 0\n' > "$ROOT_LEG_BS/jci/scripts/greenlight-bootstrap-hook.sh"
chmod 755 "$ROOT_LEG_BS/jci/scripts/stage_1.sh" "$ROOT_LEG_BS/jci/scripts/greenlight-bootstrap-hook.sh"

OUT_LEGBS1="$(sh "$CLI" install --root "$ROOT_LEG_BS")"
assert_contains "$OUT_LEGBS1" "LEGACY_HOOK_PRESENT" "Case D2: detects legacy GREENLIGHT BOOTSTRAP without --upgrade-legacy"
OUT_LEGBS2="$(sh "$CLI" install --root "$ROOT_LEG_BS" --upgrade-legacy)"
assert_contains "$OUT_LEGBS2" "MZD_BOOTSTRAP_INSTALLED" "Case D2: --upgrade-legacy migrates GREENLIGHT BOOTSTRAP -> MZD-BOOT BOOTSTRAP"
if ! grep -Fq 'GREENLIGHT BOOTSTRAP' "$ROOT_LEG_BS/jci/scripts/stage_1.sh" \
    && grep -Fq 'MZD-BOOT BOOTSTRAP' "$ROOT_LEG_BS/jci/scripts/stage_1.sh" \
    && [ ! -e "$ROOT_LEG_BS/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$ROOT_LEG_BS/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ] \
    && [ -f "$ROOT_LEG_BS/jci/scripts/stage_1.sh.mzd-boot-orig" ]; then
    pass "Case D2: legacy bootstrap files cleaned and factory backup preserved as stage_1.sh.mzd-boot-orig"
else
    fail "Case D2: legacy bootstrap migration left unexpected files"
fi
sh "$CLI" uninstall --root "$ROOT_LEG_BS" >/dev/null
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_BS/jci/scripts/stage_1.sh"; then
    pass "Case D2: uninstall after legacy bootstrap upgrade restores 0-byte-diff factory stage_1.sh"
else
    fail "Case D2: uninstall after legacy bootstrap upgrade lost factory original"
fi

# Direct uninstall of legacy GREENLIGHT BOOTSTRAP (without upgrading first) -> 0-byte-diff stock restore!
ROOT_LEG_DIRECT="$TMP_ROOT/root-legacy-direct-un"
mkdir -p "$ROOT_LEG_DIRECT/jci/scripts"
cat > "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh" << 'EOF'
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
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig"
printf '#!/bin/sh\nexit 0\n' > "$ROOT_LEG_DIRECT/jci/scripts/greenlight-bootstrap-hook.sh"
chmod 755 "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh" "$ROOT_LEG_DIRECT/jci/scripts/greenlight-bootstrap-hook.sh"
OUT_LEG_DIR_UN="$(sh "$CLI" uninstall --root "$ROOT_LEG_DIRECT")"
assert_contains "$OUT_LEG_DIR_UN" "RESTORED_STAGE1_EXACT_BACKUP" "Case D2: direct uninstall of legacy GREENLIGHT BOOTSTRAP restores exact factory backup"
if cmp -s "$TMP_ROOT/stock-orig-ref" "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh" \
    && [ ! -e "$ROOT_LEG_DIRECT/jci/scripts/greenlight-bootstrap-hook.sh" ] \
    && [ ! -e "$ROOT_LEG_DIRECT/jci/scripts/stage_1.sh.greenlight-bootstrap-orig" ]; then
    pass "Case D2: direct legacy uninstall leaves 0 residual files and 0-byte-diff stock stage_1.sh"
else
    fail "Case D2: direct legacy uninstall left residuals or modified stage_1.sh"
fi

# Case E (P1-1): Real Mazda Gen-1 Open Connect paths (`/usr/bin/open-connect-boot-select` &
# `/tmp/mnt/data_persist/open-connect/*`) detected & deferred cleanly (both mzd-carrier and legacy greenlight-boot)!
ROOT_OC_REAL="$TMP_ROOT/root-oc-real"
mkdir -p "$ROOT_OC_REAL/jci/scripts" "$ROOT_OC_REAL/usr/bin" "$ROOT_OC_REAL/tmp/mnt/data_persist/open-connect"
cp -p "$TMP_ROOT/stock-orig-ref" "$ROOT_OC_REAL/jci/scripts/stage_1.sh"
# Simulate ELF binary containing `greenlight-boot` string at /usr/bin/open-connect-boot-select
printf '\177ELF\001\001\001\000greenlight-boot\000' > "$ROOT_OC_REAL/usr/bin/open-connect-boot-select"
chmod 755 "$ROOT_OC_REAL/usr/bin/open-connect-boot-select"
cat > "$ROOT_OC_REAL/tmp/mnt/data_persist/open-connect/startup-hook.sh" << 'EOF'
#!/bin/sh
/usr/bin/open-connect-boot-select
EOF
chmod 755 "$ROOT_OC_REAL/tmp/mnt/data_persist/open-connect/startup-hook.sh"
OUT_REAL_STAT="$(sh "$CLI" status --root "$ROOT_OC_REAL")"
assert_contains "$OUT_REAL_STAT" "open_connect_detected:    yes" "P1-1: detects /usr/bin/open-connect-boot-select & /tmp/mnt/data_persist/open-connect"
assert_contains "$OUT_REAL_STAT" "open_connect_dispatches:  yes" "P1-1: detects carrier dispatch inside non-.sh open-connect-boot-select binary"
OUT_REAL_INST="$(sh "$CLI" install --root "$ROOT_OC_REAL")"
assert_contains "$OUT_REAL_INST" "OPEN_CONNECT_COEXIST_DEFER" "P1-1: defers cleanly on real Open Connect paths"

# Case F (P2-1): `--upgrade-legacy` refuses destructive strip when legacy END marker is missing
ROOT_LEG_UNBAL="$TMP_ROOT/root-leg-unbal"
mkdir -p "$ROOT_LEG_UNBAL/jci/scripts"
cat > "$ROOT_LEG_UNBAL/jci/scripts/stage_1.sh" << 'EOF'
#!/bin/sh
# BEGIN GREENLIGHT CARRIER HOOK
echo "STOCK_BODY_MUST_SURVIVE"
EOF
chmod 755 "$ROOT_LEG_UNBAL/jci/scripts/stage_1.sh"
if sh "$CLI" install --root "$ROOT_LEG_UNBAL" --upgrade-legacy >/dev/null 2>&1; then
    fail "P2-1: --upgrade-legacy must fail closed on unbalanced legacy marker"
else
    pass "P2-1: --upgrade-legacy refuses unbalanced legacy marker without truncating stage_1.sh"
fi
if grep -Fq 'STOCK_BODY_MUST_SURVIVE' "$ROOT_LEG_UNBAL/jci/scripts/stage_1.sh"; then
    pass "P2-1: stage_1.sh untouched after unbalanced legacy rejection"
else
    fail "P2-1: stage_1.sh damaged!"
fi
