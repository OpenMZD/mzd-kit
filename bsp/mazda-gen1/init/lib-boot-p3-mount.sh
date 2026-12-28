#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Path A ext4 Persistence Mount, Atomic File, Unwind & RO->RW Promotion Helpers.

# Return 0 iff this boot entered via Path A internal slot (`p3-booted` stamp present).
# Usage: is_path_a_p3_booted [run_boot_dir]
is_path_a_p3_booted() {
    ip3_dir="${1:-/run/mzd-boot}"
    [ -f "${ip3_dir}/p3-booted" ] && [ ! -L "${ip3_dir}/p3-booted" ]
}

# Resolve the active Two-Stage writable OS/persist ext4 block device (`/dev/mmcblk0p4`).
# Legacy 3-partition (`p3` data) fallback is retired — `p3` is strictly the 16 MiB kernel-RO Stage 2
# partition. Honors explicit `MZD_P3_DEV` override when set (offline unit tests / custom paths).
# Usage: resolve_path_a_data_dev [p4_dev] [test_allow_nonblock]
resolve_path_a_data_dev() {
    rpd_p4="${1:-/dev/mmcblk0p4}"
    rpd_allow_nb="${2:-0}"
    if [ -n "${MZD_P3_DEV:-}" ]; then
        printf '%s\n' "$MZD_P3_DEV"
        return 0
    fi
    if [ -n "$rpd_p4" ] && [ ! -L "$rpd_p4" ]; then
        if [ -b "$rpd_p4" ] || { [ "$rpd_allow_nb" = "1" ] && [ -e "$rpd_p4" ]; }; then
            printf '%s\n' "$rpd_p4"
            return 0
        fi
    fi
    return 1
}

# Check whether a Path A `mmcblk0p4`/`mmcblk0p3` ext4 persistence mountpoint (default
# `/mnt/p3-persist`) is currently mounted as `ext4` (either `ro` or `rw`) from the expected block
# device in `/proc/mounts` (non-symlink directory, exact device match, fstype `ext4`).
# Usage: is_p3_persist_mounted [persist_mnt] [proc_mounts] [p3_dev]
is_p3_persist_mounted() {
    pm_mnt="${1:-${MZD_P3_PERSIST_MNT:-/mnt/p3-persist}}"
    pm_proc="${2:-${MZD_PROC_MOUNTS:-/proc/mounts}}"
    pm_dev="${3:-}"
    if [ -z "$pm_dev" ]; then
        pm_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    while [ "$pm_mnt" != "/" ]; do
        case "$pm_mnt" in
            */) pm_mnt="${pm_mnt%/}" ;;
            *) break ;;
        esac
    done
    [ -n "$pm_mnt" ] && [ -n "$pm_dev" ] && [ ! -L "$pm_mnt" ] && [ -d "$pm_mnt" ] || return 1
    [ -r "$pm_proc" ] || return 1
    while read -r _pm_d _pm_m _pm_fs _pm_opts _; do
        if [ "$_pm_d" = "$pm_dev" ] && [ "$_pm_m" = "$pm_mnt" ] && [ "$_pm_fs" = "ext4" ]; then
            return 0
        fi
    done < "$pm_proc"
    return 1
}

# Check whether a Path A `mmcblk0p3` ext4 persistence mountpoint (default `/mnt/p3-persist`) is
# currently mounted read-write from the expected block device in `/proc/mounts` (non-symlink
# directory, exact device match, fstype `ext4`, exact `rw` option token).
# Usage: is_p3_persist_mounted_rw [persist_mnt] [proc_mounts] [p3_dev]
is_p3_persist_mounted_rw() {
    pm_mnt="${1:-${MZD_P3_PERSIST_MNT:-/mnt/p3-persist}}"
    pm_proc="${2:-${MZD_PROC_MOUNTS:-/proc/mounts}}"
    pm_dev="${3:-}"
    if [ -z "$pm_dev" ]; then
        pm_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    while [ "$pm_mnt" != "/" ]; do
        case "$pm_mnt" in
            */) pm_mnt="${pm_mnt%/}" ;;
            *) break ;;
        esac
    done
    [ -n "$pm_mnt" ] && [ -n "$pm_dev" ] && [ ! -L "$pm_mnt" ] && [ -d "$pm_mnt" ] || return 1
    [ -r "$pm_proc" ] || return 1
    # Zero-fork pure POSIX shell scan of `/proc/mounts`.
    while read -r _pm_d _pm_m _pm_fs _pm_opts _; do
        if [ "$_pm_d" = "$pm_dev" ] && [ "$_pm_m" = "$pm_mnt" ] && [ "$_pm_fs" = "ext4" ]; then
            case ",${_pm_opts}," in
                *,rw,*) return 0 ;;
            esac
        fi
    done < "$pm_proc"
    return 1
}

# Validate and create a non-symlink directory with strict permissions for Path A `p3` persistence.
# Sets `P3_ENSURE_DIR_CREATED=1` when `mkdir` actually created the directory (so steady-state
# boots can skip redundant blocking `sync` calls).
_p3_ensure_dir() {
    ed_path="$1"
    ed_mode="${2:-0700}"
    P3_ENSURE_DIR_CREATED=0
    if [ -L "$ed_path" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing symlink directory $ed_path" >&2
        return 1
    fi
    if [ -e "$ed_path" ] && [ ! -d "$ed_path" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing non-directory $ed_path" >&2
        return 1
    fi
    if [ ! -d "$ed_path" ]; then
        if ! mkdir "$ed_path" 2>/dev/null; then
            echo "MZD_P3_PERSIST_FAIL: mkdir failed for $ed_path" >&2
            return 1
        fi
        P3_ENSURE_DIR_CREATED=1
    fi
    if [ -L "$ed_path" ] || [ ! -d "$ed_path" ]; then
        echo "MZD_P3_PERSIST_FAIL: post-create validation failed for $ed_path" >&2
        return 1
    fi
    chmod "$ed_mode" "$ed_path" 2>/dev/null || true
    return 0
}

# Atomically write a small regular non-symlink file (`umask`, temp file + `mv -f`).
_p3_write_file_atomic() {
    wa_dst="$1"
    wa_val="$2"
    wa_umask="${3:-077}"
    if [ -L "$wa_dst" ] || [ -d "$wa_dst" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing non-regular target $wa_dst" >&2
        return 1
    fi
    wa_parent=$(dirname "$wa_dst")
    if [ -L "$wa_parent" ] || [ ! -d "$wa_parent" ]; then
        echo "MZD_P3_PERSIST_FAIL: invalid parent directory for $wa_dst" >&2
        return 1
    fi
    wa_tmp="${wa_dst}.tmp.$$"
    rm -f "$wa_tmp" 2>/dev/null || true
    if ! ( umask "$wa_umask" && printf '%s\n' "$wa_val" > "$wa_tmp" ) 2>/dev/null; then
        rm -f "$wa_tmp" 2>/dev/null || true
        echo "MZD_P3_PERSIST_FAIL: write failed for $wa_dst" >&2
        return 1
    fi
    if ! mv -f "$wa_tmp" "$wa_dst" 2>/dev/null; then
        rm -f "$wa_tmp" 2>/dev/null || true
        echo "MZD_P3_PERSIST_FAIL: rename failed for $wa_dst" >&2
        return 1
    fi
    return 0
}

# Mount Path A `mmcblk0p4`/`mmcblk0p3` ext4 strictly read-only for zero-write steady-state boot.
# Usage: mount_ext4_p3_ro_persist <dev> <mnt>
mount_ext4_p3_ro_persist() {
    mp_dev="$1"
    mp_mnt="$2"
    mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev,noexec "$mp_dev" "$mp_mnt" 2>/dev/null
}

# Remount an already-mounted `/mnt/p3-persist` ext4 superblock read-write (`commit=1` with
# fallback), preserving `noatime,nodiratime,nosuid,nodev,noexec` while keeping `/` `MNT_READONLY`.
# Usage: remount_ext4_p3_persist_rw <mnt>
remount_ext4_p3_persist_rw() {
    rm_mnt="$1"
    if mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 "$rm_mnt" 2>/dev/null; then
        return 0
    fi
    mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec "$rm_mnt" 2>/dev/null
}

# Mount Path A `mmcblk0p3` ext4 read-write for persistent bind-mounts (`/mnt/p3-persist`).
# After Path A `switch_root`, `/` is a `MNT_READONLY` bind-mount sharing `mmcblk0p3`'s `SB_RDONLY`
# ext4 superblock, so a direct `rw` mount returns `-EBUSY`. Falling back to `ro` -> `remount,rw`
# with `commit=1` clears `SB_RDONLY` while keeping `/` strictly read-only (`MNT_READONLY`).
# Usage: mount_ext4_p3_rw_persist <dev> <mnt>
mount_ext4_p3_rw_persist() {
    mp_dev="$1"
    mp_mnt="$2"
    if mount -t ext4 -o rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 "$mp_dev" "$mp_mnt" 2>/dev/null; then
        return 0
    fi
    if mount -t ext4 -o rw,noatime,nodiratime,nosuid,nodev,noexec "$mp_dev" "$mp_mnt" 2>/dev/null; then
        return 0
    fi
    if mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev,noexec "$mp_dev" "$mp_mnt" 2>/dev/null; then
        if mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 "$mp_mnt" 2>/dev/null; then
            return 0
        fi
        if mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec "$mp_mnt" 2>/dev/null; then
            return 0
        fi
        umount "$mp_mnt" 2>/dev/null || umount -l "$mp_mnt" 2>/dev/null || true
    fi
    return 1
}

# Unwind partial mounts on `init_path_a_p3_persistence` error (never leaves half-mounted state).
_p3_persist_unwind() {
    uw_mnt="$1"
    uw_mounted="$2"
    uw_bt="$3"
    uw_bt_ok="$4"
    uw_cp="$5"
    uw_cp_ok="$6"
    uw_mzd="$7"
    uw_mzd_ok="$8"
    uw_sh="$9"
    shift 9
    uw_sh_ok="${1:-0}"
    if [ "$uw_sh_ok" -eq 1 ]; then
        umount "$uw_sh" 2>/dev/null || umount -l "$uw_sh" 2>/dev/null || true
    fi
    if [ "$uw_mzd_ok" -eq 1 ]; then
        umount "$uw_mzd" 2>/dev/null || umount -l "$uw_mzd" 2>/dev/null || true
    fi
    if [ "$uw_cp_ok" -eq 1 ]; then
        umount "$uw_cp" 2>/dev/null || umount -l "$uw_cp" 2>/dev/null || true
    fi
    if [ "$uw_bt_ok" -eq 1 ]; then
        umount "$uw_bt" 2>/dev/null || umount -l "$uw_bt" 2>/dev/null || true
    fi
    if [ "$uw_mounted" -eq 1 ]; then
        sync
        umount "$uw_mnt" 2>/dev/null || umount -l "$uw_mnt" 2>/dev/null || true
    fi
    return 0
}

# Promote `/mnt/p3-persist` AND its 4 `/var` persist bind mounts from `ro` -> `rw` while keeping
# `/` strictly kernel-locked `MNT_READONLY`.
# On Linux 6.x/7.x, bind mounts cloned from an `ro` mount inherit their own per-vfsmount
# `MNT_READONLY` flag, so clearing `SB_RDONLY` on `/mnt/p3-persist` MUST be followed by clearing
# `MNT_READONLY` on each of the 4 persist bind mounts (`remount,rw,bind,noatime,nodiratime,...`).
# Usage: promote_p3_persist_bind_mounts_rw <dev> <mnt> <bt_dst> <cp_dst> <mzd_dst> <sh_dst> [proc_mounts]
promote_p3_persist_bind_mounts_rw() {
    pr_dev="$1"
    pr_mnt="$2"
    pr_bt="$3"
    pr_cp="$4"
    pr_mzd="$5"
    pr_sh="$6"
    pr_proc="${7:-${MZD_PROC_MOUNTS:-/proc/mounts}}"

    if ! is_p3_persist_mounted_rw "$pr_mnt" "$pr_proc" "$pr_dev"; then
        if ! remount_ext4_p3_persist_rw "$pr_mnt"; then
            echo "MZD_P4_RW_PROMOTE_FAIL: superblock remount RW failed for $pr_dev on $pr_mnt" >&2
            return 1
        fi
    fi
    # Defense-in-depth: if `$pr_mnt` ever carried per-vfsmount `MNT_READONLY=1`, clearing
    # `SB_RDONLY` above still leaves it `ro` until `MS_REMOUNT|MS_BIND` with `MS_RDONLY=0` runs.
    if ! is_p3_persist_mounted_rw "$pr_mnt" "$pr_proc" "$pr_dev"; then
        if ! mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$pr_mnt" 2>/dev/null; then
            echo "MZD_P4_RW_PROMOTE_FAIL: bind remount RW failed for $pr_dev on $pr_mnt" >&2
            return 1
        fi
    fi
    if ! is_p3_persist_mounted_rw "$pr_mnt" "$pr_proc" "$pr_dev"; then
        echo "MZD_P4_RW_PROMOTE_FAIL: $pr_mnt not RW in $pr_proc after remount" >&2
        return 1
    fi

    for _pr_bm in "$pr_bt" "$pr_cp" "$pr_mzd" "$pr_sh"; do
        [ -n "$_pr_bm" ] || continue
        if [ -L "$_pr_bm" ] || [ ! -d "$_pr_bm" ]; then
            echo "MZD_P4_RW_PROMOTE_FAIL: refusing non-directory/symlink bind mount $_pr_bm" >&2
            return 1
        fi
        if ! is_p3_persist_mounted_rw "$_pr_bm" "$pr_proc" "$pr_dev"; then
            if ! mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$_pr_bm" 2>/dev/null; then
                echo "MZD_P4_RW_PROMOTE_FAIL: bind remount RW failed for $_pr_bm" >&2
                return 1
            fi
        fi
    done
    return 0
}

# Background worker spawned once Frame-1 (`guest-ready`) paints on steady-state paired RO `p4`
# boots (`0 ms` delay, overlapping `guest-ready -> guest-warmed`!) or after `guest-warmed` on
# unpaired boots (`150 ms` stagger): promotes `/mnt/p3-persist` + 4 bind mounts RW (absorbing
# Toshiba MMC04G's cold-12V first-write FTL stall off the UI critical path) and atomically stamps
# `/run/mzd-init/p4-rw-ready`. Fails loudly (NEVER stamps marker on failure!).
# Usage: promote_p3_persist_rw_async <dev> <mnt> <run_init> <bt_dst> <cp_dst> <mzd_dst> <sh_dst> [proc_mounts] [delay_us]
promote_p3_persist_rw_async() {
    pa_dev="$1"
    pa_mnt="$2"
    pa_run_init="$3"
    pa_bt="$4"
    pa_cp="$5"
    pa_mzd="$6"
    pa_sh="$7"
    pa_proc="${8:-${MZD_PROC_MOUNTS:-/proc/mounts}}"
    pa_delay_us="${9:-200000}"

    if [ -n "$pa_delay_us" ] && [ "$pa_delay_us" -gt 0 ] 2>/dev/null; then
        usleep "$pa_delay_us" 2>/dev/null || true
    fi

    if ! promote_p3_persist_bind_mounts_rw "$pa_dev" "$pa_mnt" "$pa_bt" "$pa_cp" "$pa_mzd" "$pa_sh" "$pa_proc"; then
        return 1
    fi

    pa_ready="${pa_run_init}/p4-rw-ready"
    if ! _p3_write_file_atomic "$pa_ready" "dev=${pa_dev} mnt=${pa_mnt}" 022; then
        echo "MZD_P4_RW_PROMOTE_FAIL: failed stamping $pa_ready" >&2
        return 1
    fi
    boot_stage "p4_rw_ready"
    echo "MZD_P4_RW_PROMOTED_OK: dev=${pa_dev} mnt=${pa_mnt}"
    return 0
}

# Bounded wait for `/run/mzd-init/p4-rw-ready` before starting RW-requiring services
# (`bluetoothd`, unpaired `cprxd`). Rejects symlinks and logs a loud timeout diagnostic (NEVER silent!).
# Usage: wait_for_p4_rw_ready [marker_path] [max_ticks_10ms]
wait_for_p4_rw_ready() {
    wr_marker="${1:-/run/mzd-init/p4-rw-ready}"
    wr_max="${2:-800}"
    wr_i=0
    while [ "$wr_i" -lt "$wr_max" ]; do
        if [ -f "$wr_marker" ] && [ ! -L "$wr_marker" ]; then
            return 0
        fi
        usleep 10000 2>/dev/null || sleep 1
        wr_i=$((wr_i + 1))
    done
    echo "MZD_P4_RW_WAIT_TIMEOUT: ${wr_marker} not ready after $((wr_max * 10)) ms; continuing with current mount state" >&2
    return 1
}
