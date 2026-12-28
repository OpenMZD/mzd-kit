#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Sections 1-2: POSIX syntax, zero-brick audit & bootstrap hook runtime
# Sourced by boot/usb-bootstrapper/tests/test-mzd-bootstrap.sh.

# ---------------------------------------------------------------------------
# 1. POSIX sh syntax & static Zero-Brick hygiene
# ---------------------------------------------------------------------------
echo "[1/8] POSIX sh syntax & static zero-brick audit"
for s in "$HOOK" "$HOOK_LIB" "$CLI" "$CLI_LIB" "$USB_BUILDER" "$SERIAL_TOOL" "$RUN_TPL" "$TWEAKS_TPL"; do
    if sh -n "$s"; then
        pass "sh -n $(basename "$s")"
    else
        fail "sh -n $(basename "$s")"
    fi
done

if ! awk '!/^[[:space:]]*#/' "$HOOK" "$HOOK_LIB" "$CLI" "$CLI_LIB" "$USB_BUILDER" "$SERIAL_TOOL" "$RUN_TPL" "$TWEAKS_TPL" | grep -Eq '/dev/mmcblk|/dev/mtd|/dev/ubi|flash_erase|nandwrite|fw_setenv'; then
    pass "Zero internal flash / MTD / eMMC / U-Boot env writes across bootstrap scripts"
else
    fail "Forbidden internal flash reference found in bootstrap scripts"
fi

# ---------------------------------------------------------------------------
# 2. Runtime bootstrap hook safety, fall-through, RO data_persist & co-residency guard
# ---------------------------------------------------------------------------
echo "[2/8] mzd-bootstrap-hook.sh runtime behavior & clean fall-through"

# 2a. SD card absent -> Pull-SD-to-Stock exit 0
EMPTY_CAND="$TMP_ROOT/empty-sd"
mkdir -p "$EMPTY_CAND"
STATE_A="$TMP_ROOT/state-absent"
if MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_MOUNT_CANDIDATES="$EMPTY_CAND" MZD_BOOT_STATE_FILE="$STATE_A" sh "$HOOK"; then
    pass "Pull-SD-to-Stock: missing SD falls through cleanly (exit 0)"
else
    fail "Hook failed when SD absent"
fi
if [ ! -e "$STATE_A" ]; then
    pass "Missing SD does not write 'ran' state stamp"
else
    fail "Missing SD unexpectedly wrote state stamp"
fi

# 2b. Mock CMUBOOT with noexec/non-+x binary + exit codes 10..15 + data_persist RO -> RW recovery
MOCK_SD="$TMP_ROOT/mock-cmuboot"
MOCK_BIN_DIR="$TMP_ROOT/mock-bin"
MOCK_TMP="$TMP_ROOT/mock-tmp"
MOCK_MOUNTS="$TMP_ROOT/mock-proc-mounts"
MOUNT_LOG="$TMP_ROOT/mount-calls.log"
BOOT_CALLS="$TMP_ROOT/boot-calls.log"
mkdir -p "$MOCK_SD" "$MOCK_BIN_DIR" "$MOCK_TMP"

cat > "$MOCK_BIN_DIR/mount" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$MOUNT_LOG"
exit 0
EOF
chmod 755 "$MOCK_BIN_DIR/mount"

printf 'schema = 1\n' > "$MOCK_SD/cmu-boot.toml"

for code in 10 11 12 13 14 15; do
    : > "$MOUNT_LOG"
    : > "$BOOT_CALLS"
    STATE_C="$TMP_ROOT/state-rc-${code}"
    cat > "$MOCK_SD/mzd-carrier" << EOF
#!/bin/sh
printf 'CALL rc=${code} args=%s\n' "\$*" >> "$BOOT_CALLS"
exit ${code}
EOF
    # Deliberately non-+x (simulating FAT32 fmask=0133) + pre-mounted ro + noexec + data_persist ro!
    chmod 644 "$MOCK_SD/mzd-carrier"
    cat > "$MOCK_MOUNTS" << EOF
/dev/sda1 $MOCK_SD vfat ro,noexec,fmask=0133 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0
EOF
    PATH="$MOCK_BIN_DIR:$PATH" \
        MZD_HOOK_SKIP_DEV_SCAN=1 \
        MZD_HOOK_MOUNT_CANDIDATES="$MOCK_SD" \
        MZD_HOOK_TMP_DIR="$MOCK_TMP" \
        MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
        MZD_HOOK_LOCK_DIR="$TMP_ROOT/lock-rc-${code}" \
        MZD_HOOK_DEFER_LOCK_DIR="$TMP_ROOT/defer-rc-${code}" \
        MZD_HOOK_DEFER_MAX_S=1 \
        MZD_BOOT_STATE_FILE="$STATE_C" \
        sh "$HOOK"
    if grep -Fq "CALL rc=${code} args=boot --boot-dir $MOCK_SD --quiesce-mount $MOCK_SD" "$BOOT_CALLS"; then
        pass "Exit code ${code} invoked non-+x mzd-carrier via 0700 /tmp with --quiesce-mount & fell through cleanly (exit 0)"
    else
        fail "Hook did not invoke carrier with --quiesce-mount for exit code ${code} (got: $(cat "$BOOT_CALLS"))"
    fi
    if [ ! -e "$TMP_ROOT/lock-rc-${code}" ]; then
        pass "Single-instance lock cleaned up on fall-through (rc=${code})"
    else
        fail "Stale single-instance lock left behind (rc=${code})"
    fi
done

# Verify cleanup removed all staged tmp binaries, restored CMUBOOT RO, AND remounted data_persist RW!
if [ -z "$(ls -A "$MOCK_TMP")" ]; then
    pass "Staged 0700 /tmp carrier copy cleaned up completely on fall-through"
else
    fail "Stale staged carrier copy left behind in $MOCK_TMP"
fi
if grep -Fq -- "-o remount,rw $MOCK_SD" "$MOUNT_LOG" && grep -Fq -- "-o remount,ro $MOCK_SD" "$MOUNT_LOG"; then
    pass "Pre-mounted RO CMUBOOT remounted RW during handoff and restored RO on fall-through"
else
    fail "Expected RW then RO remount for pre-mounted RO CMUBOOT (log: $(cat "$MOUNT_LOG"))"
fi
if grep -Fq -- "-o remount,rw /tmp/mnt/data_persist" "$MOUNT_LOG"; then
    pass "Clean fall-through invariant: /tmp/mnt/data_persist restored RW when left RO"
else
    fail "Hook failed to restore /tmp/mnt/data_persist RW on fall-through (log: $(cat "$MOUNT_LOG"))"
fi

# 2b-legacy: Legacy `greenlight-boot` carrier binary still dispatched cleanly when `mzd-carrier` is absent
LEGACY_SD="$TMP_ROOT/legacy-carrier-sd"
mkdir -p "$LEGACY_SD"
printf 'schema = 1\n' > "$LEGACY_SD/cmu-boot.toml"
: > "$BOOT_CALLS"
cat > "$LEGACY_SD/greenlight-boot" << EOF
#!/bin/sh
printf 'LEGACY_CARRIER_CALL args=%s\n' "\$*" >> "$BOOT_CALLS"
exit 14
EOF
chmod 644 "$LEGACY_SD/greenlight-boot"
PATH="$MOCK_BIN_DIR:$PATH" \
    MZD_HOOK_SKIP_DEV_SCAN=1 \
    MZD_HOOK_MOUNT_CANDIDATES="$LEGACY_SD" \
    MZD_HOOK_TMP_DIR="$MOCK_TMP" \
    MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
    MZD_HOOK_LOCK_DIR="$TMP_ROOT/lock-legacy" \
    MZD_BOOT_STATE_FILE="$TMP_ROOT/state-legacy" \
    sh "$HOOK"
if grep -Fq "LEGACY_CARRIER_CALL args=boot --boot-dir $LEGACY_SD --quiesce-mount $LEGACY_SD" "$BOOT_CALLS"; then
    pass "Legacy greenlight-boot binary dispatched cleanly as fallback when mzd-carrier is absent"
else
    fail "Legacy greenlight-boot fallback dispatch failed (got: $(cat "$BOOT_CALLS"))"
fi

# 2c. Shared `/tmp/.mzd-boot-state=ran` co-residency guard skips double-invocation!
: > "$BOOT_CALLS"
STATE_RAN="$TMP_ROOT/state-ran"
printf 'ran\n' > "$STATE_RAN"
PATH="$MOCK_BIN_DIR:$PATH" \
    MZD_HOOK_SKIP_DEV_SCAN=1 \
    MZD_HOOK_MOUNT_CANDIDATES="$MOCK_SD" \
    MZD_HOOK_TMP_DIR="$MOCK_TMP" \
    MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
    MZD_BOOT_STATE_FILE="$STATE_RAN" \
    sh "$HOOK"
if [ ! -s "$BOOT_CALLS" ]; then
    pass "Co-residency guard: /tmp/.mzd-boot-state=ran prevents double-invocation"
else
    fail "Hook double-invoked mzd-carrier despite state=ran"
fi

# 2d. Symlinked mzd-carrier & oversized (>8 MiB) binary rejected cleanly
SYM_SD="$TMP_ROOT/sym-sd"
mkdir -p "$SYM_SD"
printf 'schema = 1\n' > "$SYM_SD/cmu-boot.toml"
ln -s /bin/sh "$SYM_SD/mzd-carrier"
: > "$BOOT_CALLS"
MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_MOUNT_CANDIDATES="$SYM_SD" MZD_BOOT_STATE_FILE="$TMP_ROOT/state-sym" sh "$HOOK"
if [ ! -s "$BOOT_CALLS" ]; then
    pass "Symlinked mzd-carrier rejected cleanly"
else
    fail "Hook executed symlinked mzd-carrier!"
fi

BIG_SD="$TMP_ROOT/big-sd"
mkdir -p "$BIG_SD"
printf 'schema = 1\n' > "$BIG_SD/cmu-boot.toml"
dd if=/dev/zero of="$BIG_SD/mzd-carrier" bs=1024 count=8200 >/dev/null 2>&1
chmod 755 "$BIG_SD/mzd-carrier"
if MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_MOUNT_CANDIDATES="$BIG_SD" MZD_BOOT_STATE_FILE="$TMP_ROOT/state-big" sh "$HOOK"; then
    pass "Oversized (>8 MiB) carrier binary rejected cleanly"
else
    fail "Oversized carrier binary did not fail closed"
fi

# P2-2: Malformed non-numeric MZD_HOOK_WAIT_S sanitized safely (never aborts dash arithmetic)
if MZD_HOOK_SKIP_DEV_SCAN=1 MZD_HOOK_WAIT_S="not-a-number" MZD_HOOK_MOUNT_CANDIDATES="$EMPTY_CAND" MZD_BOOT_STATE_FILE="$TMP_ROOT/state-badwait" sh "$HOOK"; then
    pass "P2-2: malformed MZD_HOOK_WAIT_S sanitized safely"
else
    fail "P2-2: malformed MZD_HOOK_WAIT_S crashed hook"
fi
if grep -Fq 'mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$dev" "$MOUNT_DIR"' "$HOOK"; then
    pass "P2-2: device scan probes unknown /dev/sd[a-d]1 RO first before CMUBOOT remount RW"
else
    fail "P2-2: device scan must probe RO first"
fi

# Real-silicon Catch #2: default WAIT_S=25 + single-instance lock guard prevents concurrent race
if grep -Fq 'WAIT_S="${MZD_HOOK_WAIT_S:-25}"' "$HOOK"; then
    pass "Catch #2: default MZD_HOOK_WAIT_S raised to 25s (catches 0424:4040 SD enumeration at T=17.9-23.4s)"
else
    fail "Catch #2: expected default MZD_HOOK_WAIT_S=25 in hook"
fi
HELD_LOCK="$TMP_ROOT/lock-already-held"
mkdir -p "$HELD_LOCK"
: > "$BOOT_CALLS"
PATH="$MOCK_BIN_DIR:$PATH" \
    MZD_HOOK_SKIP_DEV_SCAN=1 \
    MZD_HOOK_MOUNT_CANDIDATES="$MOCK_SD" \
    MZD_HOOK_TMP_DIR="$MOCK_TMP" \
    MZD_HOOK_PROC_MOUNTS="$MOCK_MOUNTS" \
    MZD_HOOK_LOCK_DIR="$HELD_LOCK" \
    MZD_BOOT_STATE_FILE="$TMP_ROOT/state-locked" \
    sh "$HOOK"
if [ ! -s "$BOOT_CALLS" ] && [ -d "$HELD_LOCK" ]; then
    pass "Catch #2: pre-held single-instance lock prevents concurrent execution without removing holder lock"
else
    fail "Catch #2: concurrent lock guard failed"
fi
rmdir "$HELD_LOCK" 2>/dev/null || true
