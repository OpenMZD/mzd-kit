#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Shared fixtures & polling helpers for `test-bootstrap-reverse-retry.sh`.

cleanup_all() {
    local p pf
    for p in $BG_PIDS; do
        kill -TERM "$p" 2>/dev/null || true
    done
    # Also terminate any watcher recorded in test defer locks under TMP_ROOT
    for pf in "$TMP_ROOT"/*/defer.lock/pid "$TMP_ROOT"/*/defer*.lock/pid; do
        [ -f "$pf" ] || continue
        p="$(head -n 1 "$pf" 2>/dev/null | tr -d ' \t\r\n' || true)"
        case "$p" in
            ''|*[!0-9]*) ;;
            *) kill -TERM "$p" 2>/dev/null || true ;;
        esac
    done
    sleep 0.1 2>/dev/null || true
    for p in $BG_PIDS; do
        kill -KILL "$p" 2>/dev/null || true
    done
    for pf in "$TMP_ROOT"/*/defer.lock/pid "$TMP_ROOT"/*/defer*.lock/pid; do
        [ -f "$pf" ] || continue
        p="$(head -n 1 "$pf" 2>/dev/null | tr -d ' \t\r\n' || true)"
        case "$p" in
            ''|*[!0-9]*) ;;
            *) kill -KILL "$p" 2>/dev/null || true ;;
        esac
    done
    rm -rf "$TMP_ROOT"
}

pass() {
    echo "  [PASS] $1"
    PASS=$((PASS + 1))
}

fail() {
    echo "  [FAIL] $1" >&2
    FAIL=$((FAIL + 1))
}

line_count() {
    if [ -f "$1" ]; then
        wc -l < "$1" | tr -d ' \t\r\n'
    else
        echo "0"
    fi
}

wait_for_line_count() {
    local file="$1"
    local expected="$2"
    local max_iters="$3"
    local i=0
    while [ "$i" -lt "$max_iters" ]; do
        if [ "$(line_count "$file")" -eq "$expected" ]; then
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
}

wait_for_absent() {
    local target="$1"
    local max_iters="$2"
    local i=0
    while [ "$i" -lt "$max_iters" ]; do
        if [ ! -e "$target" ]; then
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
}

init_mock_bin() {
    MOCK_BIN="${TMP_ROOT}/mock-bin"
    mkdir -p "$MOCK_BIN"
    cat > "${MOCK_BIN}/usleep" << 'EOF'
#!/bin/sh
us="${1:-50000}"
case "$us" in
    ''|*[!0-9]*) us=50000 ;;
esac
# Convert microseconds to seconds cleanly for POSIX sleep
sec=$(awk -v u="$us" 'BEGIN { s = u / 1000000.0; if (s < 0.01) s = 0.01; printf "%.3f\n", s }')
sleep "$sec"
EOF
    cat > "${MOCK_BIN}/mount" << 'EOF'
#!/bin/sh
[ -n "${MOCK_MOUNT_LOG:-}" ] && printf '%s\n' "$*" >> "$MOCK_MOUNT_LOG"
exit 0
EOF
    chmod 755 "${MOCK_BIN}/usleep" "${MOCK_BIN}/mount"
}

# Build an isolated mock CMUBOOT directory with programmable exit-code sequence
setup_case() {
    local dir="$1"
    local seq="$2"
    mkdir -p "$dir/sd" "$dir/tmp" "$dir/gpio/Reverse"
    printf 'schema = 1\n' > "$dir/sd/cmu-boot.toml"
    printf '%s\n' "$seq" > "$dir/rc-seq.txt"
    : > "$dir/calls.log"
    : > "$dir/mount.log"
    cat > "$dir/proc-mounts" << EOF
/dev/sda1 $dir/sd vfat ro,noexec,fmask=0133 0 0
/dev/mmcblk0p5 /tmp/mnt/data_persist ext4 ro,relatime 0 0
EOF
    cat > "$dir/sd/mzd-carrier" << EOF
#!/bin/sh
n=\$(wc -l < "$dir/calls.log" 2>/dev/null | tr -d ' \t\r\n')
case "\$n" in ''|*[!0-9]*) n=0 ;; esac
n=\$((n + 1))
rc=\$(awk -v k="\$n" 'NR == k { print \$1; found = 1; exit } END { if (!found) print 0 }' "$dir/rc-seq.txt")
printf 'CALL #%s rc=%s args=%s\n' "\$n" "\$rc" "\$*" >> "$dir/calls.log"
exit "\$rc"
EOF
    # Deliberately non-+x like FAT32 fmask=0133
    chmod 644 "$dir/sd/mzd-carrier"
}

run_hook_case() {
    local dir="$1"
    local gpio_path="$2"
    local escape_path="$3"
    local max_s="$4"
    local poll_us="$5"
    PATH="${MOCK_BIN}:${PATH}" \
    MOCK_MOUNT_LOG="$dir/mount.log" \
    MZD_HOOK_SKIP_DEV_SCAN=1 \
    MZD_HOOK_MOUNT_CANDIDATES="$dir/sd" \
    MZD_HOOK_TMP_DIR="$dir/tmp" \
    MZD_HOOK_PROC_MOUNTS="$dir/proc-mounts" \
    MZD_HOOK_LOCK_DIR="$dir/hook.lock" \
    MZD_HOOK_DEFER_LOCK_DIR="$dir/defer.lock" \
    MZD_HOOK_DEFER_LOG="$dir/defer.log" \
    MZD_HOOK_BOOT_LOG="$dir/boot.log" \
    MZD_HOOK_REVERSE_GPIO="$gpio_path" \
    MZD_HOOK_ESCAPE_FLAGS="$escape_path" \
    MZD_HOOK_DEFER_MAX_S="$max_s" \
    MZD_HOOK_DEFER_POLL_US="$poll_us" \
    MZD_BOOT_STATE_FILE="$dir/state" \
        sh "$HOOK"
}
