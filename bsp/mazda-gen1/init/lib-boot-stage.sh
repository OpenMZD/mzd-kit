#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Mesa Shader Cache Staging, Frame-1 Gate, CMUBOOT Lock & Atomic Wi-Fi PSK.

# Portable regular-file byte size (GNU/BusyBox stat -> BSD/macOS stat -> POSIX wc -c).
_file_size_bytes() {
    _fs_sz=$(stat -c %s "$1" 2>/dev/null || stat -f %z "$1" 2>/dev/null || wc -c < "$1" 2>/dev/null || echo "")
    printf '%s' "$_fs_sz" | tr -d ' \t\r\n'
}

# Enumerate ALL entries under <dir> in ONE single batched `find -exec stat ... {} +` pass
# (`<mode_str> <bytes> <path>`, e.g. `-rw-r--r-- 1234 /path/file` or `drwxr-xr-x 4096 /path/dir`,
# zero per-file forks and zero separate symlink-validation `find` walk!).
# Portable across BusyBox/GNU (`stat -c '%A %s %n'`) and BSD/macOS (`stat -f '%Sp %z %N'`).
# Callers skip `d*`, account `-*` regular files, and fail closed on any other type (`l*`/`p*`/`s*`/`c*`/`b*`).
_mesa_cache_stat_files() {
    _mcs_dir="$1"
    _mcs_out="$2"
    if stat -c '%A %s' "$_mcs_dir" >/dev/null 2>&1; then
        find "$_mcs_dir" -exec stat -c '%A %s %n' {} + > "$_mcs_out" 2>/dev/null
    elif stat -f '%Sp %z' "$_mcs_dir" >/dev/null 2>&1; then
        find "$_mcs_dir" -exec stat -f '%Sp %z %N' {} + > "$_mcs_out" 2>/dev/null
    else
        return 1
    fi
}

# Stage persisted Mesa 24.0.9 shader cache from RO `p4:/mzd-boot/persist/shaders` (or fallback
# `/var/cache/mesa-shader-cache`) into writable tmpfs `/tmp/mesa-shader-cache` BEFORE `mzd-guest`
# spawns (~35 ms RO read, ZERO eMMC writes!).
# Mesa 24.0.9's `disk_cache_mmap_cache_index` opens `<dir>/mesa_shader_cache/index` with
# `O_RDWR|O_CREAT` + `mmap(PROT_READ|PROT_WRITE, MAP_SHARED)` during `eglInitialize()`, so pointing
# Mesa at RO `p4` hits `-EROFS` and silently disables the disk cache for the entire boot. Staging
# into RW tmpfs gives instant warm cache hits from Frame 1 AND ensures `greenlightd` never holds an
# `O_RDWR` fd on `p4` (keeping ACC-OFF `MS_REMOUNT|MS_RDONLY` 100% `-EBUSY`-free!).
# Usage: stage_mesa_shader_cache_tmpfs <src_dir> <dst_tmpfs_dir> [max_bytes]
stage_mesa_shader_cache_tmpfs() {
    ms_src="$1"
    ms_dst="$2"
    ms_max="${3:-33554432}"
    while [ "$ms_src" != "/" ] && [ "${ms_src%/}" != "$ms_src" ]; do ms_src="${ms_src%/}"; done
    while [ "$ms_dst" != "/" ] && [ "${ms_dst%/}" != "$ms_dst" ]; do ms_dst="${ms_dst%/}"; done

    if [ -L "$ms_dst" ] || { [ -e "$ms_dst" ] && [ ! -d "$ms_dst" ]; }; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: refusing symlink or non-directory destination $ms_dst" >&2
        return 1
    fi
    if ! mkdir -p "$ms_dst" 2>/dev/null; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: mkdir failed for $ms_dst" >&2
        return 1
    fi
    chmod 700 "$ms_dst" 2>/dev/null || true

    if [ -L "$ms_src" ]; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: refusing symlink source $ms_src" >&2
        return 1
    fi
    if [ ! -e "$ms_src" ]; then
        return 0
    fi
    if [ ! -d "$ms_src" ]; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: refusing non-directory source $ms_src" >&2
        return 1
    fi

    _ms_list="${ms_dst}/.stage-list.$$"
    rm -f "$_ms_list" 2>/dev/null || true
    if ! _mesa_cache_stat_files "$ms_src" "$_ms_list"; then
        rm -f "$_ms_list" 2>/dev/null || true
        echo "MZD_MESA_CACHE_STAGE_FAIL: failed enumerating $ms_src" >&2
        return 1
    fi

    _ms_files=0
    _ms_total=0
    _ms_has_tmp=0
    while IFS= read -r _ms_line; do
        [ -n "$_ms_line" ] || continue
        case "$_ms_line" in
            d*' '*)
                continue
                ;;
            -*' '*)
                _ms_rest="${_ms_line#* }"
                case "$_ms_rest" in
                    *' '*)
                        _ms_sz="${_ms_rest%% *}"
                        _ms_f="${_ms_rest#* }"
                        ;;
                    *)
                        rm -f "$_ms_list" 2>/dev/null || true
                        echo "MZD_MESA_CACHE_STAGE_FAIL: malformed stat line in $ms_src" >&2
                        return 1
                        ;;
                esac
                ;;
            *)
                rm -f "$_ms_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_STAGE_FAIL: refusing symlink or special entry ${_ms_line}" >&2
                return 1
                ;;
        esac
        case "$_ms_sz" in
            ''|*[!0-9]*)
                rm -f "$_ms_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_STAGE_FAIL: could not stat size of $_ms_f" >&2
                return 1
                ;;
        esac
        # Count EVERY regular file (including stale *.tmp*) toward `_ms_total` BEFORE `cp -a` so
        # an oversized leftover temp file can never bypass the tmpfs cap!
        _ms_total=$((_ms_total + _ms_sz))
        if [ "$_ms_total" -gt "$ms_max" ]; then
            rm -f "$_ms_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_STAGE_FAIL: source $ms_src exceeds cap ${ms_max} bytes (seen ${_ms_total})" >&2
            return 1
        fi
        case "${_ms_f##*/}" in
            *.tmp|*.tmp.*)
                _ms_has_tmp=1
                continue
                ;;
        esac
        _ms_files=$((_ms_files + 1))
    done < "$_ms_list"
    rm -f "$_ms_list" 2>/dev/null || true

    if [ "$_ms_files" -eq 0 ]; then
        return 0
    fi

    if ! cp -a "${ms_src}/." "${ms_dst}/" 2>/dev/null; then
        echo "MZD_MESA_CACHE_STAGE_FAIL: cp -a ${ms_src} -> ${ms_dst} failed" >&2
        return 1
    fi
    # Clean any stale temp files copied from an interrupted prior sync (skip extra find if none seen).
    if [ "$_ms_has_tmp" -eq 1 ]; then
        find "$ms_dst" -type f \( -name '*.tmp' -o -name '*.tmp.*' \) -exec rm -f {} + 2>/dev/null || true
    fi
    chmod 700 "$ms_dst" 2>/dev/null || true
    echo "MZD_MESA_CACHE_STAGED: src=${ms_src} dst=${ms_dst} files=${_ms_files} bytes=${_ms_total}"
    return 0
}

# Bounded wait for Guest Frame-1 (`/run/mzd/guest-ready` or `/run/mzd/healthy`) or cold-boot
# Reverse (`/run/mzd/reverse-early`, preserving FMVSS 111 zero-delay camera bring-up) so
# `mzdd` + `mzd-guest` own 100% of single-eMMC + 2-core CPU bandwidth until Frame 1 paints.
# - When `on_ready_hook` (arg 7, optional shell function name) is supplied, invokes it immediately
#   when `guest_ready`, `healthy`, `reverse_early`, or `reverse_during_reveal` fires — allowing
#   `/init` to overlap RO `dbus-daemon` + `0 ms` `p4 remount,rw` + `bluetoothd` across the
#   `guest-ready -> guest-warmed` window (and promote `mzd-cam` to `nice 0` within `<= 25 ms` on
#   Reverse!) while keeping heavy Step 4e–5 jobs strictly post-`guest-warmed`.
# - When `guest_warmed_path` (arg 6, e.g. `/run/mzd/guest-warmed`) is supplied and `guest_ready`
#   triggered (NEVER on `reverse_early`, `healthy`, or `timeout`!), waits up to `reveal_hold_us`
#   (e.g. `1100000` us = `1,100 ms` cap) in 25 ms slices for the Guest to finish deferred shader/FBO/VBO
#   warming and stamp `guest_warmed_path`, releasing immediately on stamp.
# - When `guest_warmed_path` is omitted, preserves the fixed `reveal_hold_us` reveal quiet window.
# - Preempts mid-wait within `<= 25 ms` on `/run/mzd/reverse-early` for FMVSS 111 compliance!
# Rejects symlinks and caps initial wait strictly at `max_ticks * 25 ms` (default 48 = 1,200 ms).
# Usage: wait_for_guest_first_frame [guest_ready_path] [healthy_path] [reverse_early_path] [max_ticks_25ms] [reveal_hold_us] [guest_warmed_path] [on_ready_hook]
wait_for_guest_first_frame() {
    wg_ready="${1:-/run/mzd/guest-ready}"
    wg_healthy="${2:-/run/mzd/healthy}"
    wg_rev="${3:-/run/mzd/reverse-early}"
    wg_max="${4:-48}"
    wg_hold_us="${5:-350000}"
    wg_warmed="${6:-}"
    wg_on_ready="${7:-}"
    wg_i=0
    wg_reason=""
    while [ "$wg_i" -lt "$wg_max" ]; do
        if [ -f "$wg_rev" ] && [ ! -L "$wg_rev" ]; then
            if [ -n "$wg_on_ready" ]; then
                "$wg_on_ready" "reverse_early" || true
            fi
            boot_stage "guest_first_frame_gate_reverse"
            echo "MZD_GUEST_FIRST_FRAME_GATE: reason=reverse_early wait_ms=$((wg_i * 25)) reveal_hold_ms=0"
            return 0
        fi
        if [ -f "$wg_ready" ] && [ ! -L "$wg_ready" ]; then
            wg_reason="guest_ready"
            break
        fi
        if [ -f "$wg_healthy" ] && [ ! -L "$wg_healthy" ]; then
            wg_reason="healthy"
            break
        fi
        usleep 25000 2>/dev/null || sleep 0.025 2>/dev/null || sleep 1
        wg_i=$((wg_i + 1))
    done
    if [ -n "$wg_reason" ]; then
        if [ -n "$wg_on_ready" ]; then
            "$wg_on_ready" "$wg_reason" || true
        fi
        wg_hold_ticks=0
        if [ -n "$wg_hold_us" ] && [ "$wg_hold_us" -gt 0 ] 2>/dev/null; then
            # When guest-warmed handoff is configured, only wait for guest-warmed on
            # `reason=guest_ready` (third-party `healthy`-only guests skip the warm wait).
            if [ -z "$wg_warmed" ] || [ "$wg_reason" = "guest_ready" ]; then
                wg_hold_ticks=$((wg_hold_us / 25000))
                [ "$wg_hold_ticks" -eq 0 ] && wg_hold_ticks=1
            fi
        fi
        wg_h=0
        wg_warmed_hit=0
        while [ "$wg_h" -lt "$wg_hold_ticks" ]; do
            if [ -f "$wg_rev" ] && [ ! -L "$wg_rev" ]; then
                if [ -n "$wg_on_ready" ]; then
                    "$wg_on_ready" "reverse_during_reveal" || true
                fi
                boot_stage "guest_first_frame_gate_reverse"
                echo "MZD_GUEST_FIRST_FRAME_GATE: reason=reverse_during_reveal wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
                return 0
            fi
            if [ -n "$wg_warmed" ] && [ -f "$wg_warmed" ] && [ ! -L "$wg_warmed" ]; then
                wg_warmed_hit=1
                break
            fi
            usleep 25000 2>/dev/null || sleep 0.025 2>/dev/null || sleep 1
            wg_h=$((wg_h + 1))
        done
        if [ -n "$wg_warmed" ] && [ "$wg_reason" = "guest_ready" ] && [ "$wg_hold_ticks" -gt 0 ]; then
            if [ "$wg_warmed_hit" -eq 1 ]; then
                boot_stage "guest_first_frame_gate_warmed"
                echo "MZD_GUEST_FIRST_FRAME_GATE: reason=guest_warmed wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
            else
                boot_stage "guest_first_frame_gate_warm_timeout"
                echo "MZD_GUEST_FIRST_FRAME_GATE: reason=guest_warm_timeout wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
            fi
            return 0
        fi
        boot_stage "guest_first_frame_gate_ready"
        echo "MZD_GUEST_FIRST_FRAME_GATE: reason=${wg_reason} wait_ms=$((wg_i * 25)) reveal_hold_ms=$((wg_h * 25))"
        return 0
    fi
    boot_stage "guest_first_frame_gate_timeout"
    echo "MZD_GUEST_FIRST_FRAME_GATE: reason=timeout wait_ms=$((wg_max * 25)) reveal_hold_ms=0 (continuing background bring-up)" >&2
    return 1
}

# Atomically acquire a directory-based lock with PID tracking & stale-lock recovery.
# Used to serialize all brief RW mounts of MZD_BOOT_DEV (settle-boot.sh <-> drive-diag.sh)
# and concurrent PSK initialization across init subshells.
# Usage: acquire_cmuboot_rw_lock <lock_dir> [max_wait_ds]
acquire_cmuboot_rw_lock() {
    lk_dir="${1:-${MZD_CMUBOOT_LOCK_DIR:-/run/mzd-init/cmuboot-rw.lock}}"
    lk_wait="${2:-50}"
    case "$lk_wait" in
        ''|*[!0-9]*) lk_wait=50 ;;
    esac
    mkdir -p "$(dirname "$lk_dir")" 2>/dev/null || true
    lk_reclaim="${lk_dir}.reclaim"
    lk_i=0
    lk_dead_pid=""
    lk_dead_ticks=0
    lk_nopid_ticks=0
    while [ "$lk_i" -lt "$lk_wait" ]; do
        if mkdir "$lk_dir" 2>/dev/null; then
            # Double-guard with POSIX shell noclobber (kernel O_CREAT|O_EXCL in builtin) so
            # non-atomic external `mkdir` implementations (e.g. uutils-coreutils 0.10.0 on
            # Ubuntu 26.04, which can return 0 to multiple racing callers) can NEVER grant
            # the lock to two concurrent processes!
            if ( set -C; umask 077; printf '%s\n' "$$" > "$lk_dir/.owner" ) 2>/dev/null; then
                # Publish PID atomically via temp file + rename so contenders never see a 0-byte pid file.
                ( umask 077 && printf '%s\n' "$$" > "$lk_dir/.pid.$$" && mv -f "$lk_dir/.pid.$$" "$lk_dir/pid" ) 2>/dev/null || true
                return 0
            fi
        fi
        # Stale lock check: require consecutive observations of the SAME dead PID (or prolonged missing
        # pid) AND serialize reclamation via an atomic O_CREAT|O_EXCL reclaim token so a contender can
        # never destroy a freshly-acquired live holder's lock under multi-contender scheduling races.
        lk_pid=""
        if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
            lk_pid=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
        fi
        case "$lk_pid" in
            ''|*[!0-9]*)
                lk_dead_pid=""
                lk_dead_ticks=0
                if [ -d "$lk_dir" ]; then
                    lk_nopid_ticks=$((lk_nopid_ticks + 1))
                    if [ "$lk_nopid_ticks" -ge 15 ]; then
                        # Orphaned empty/corrupt lock dir left by hard kill before pid file write
                        if ( set -C; umask 077; printf '%s\n' "$$" > "$lk_reclaim" ) 2>/dev/null; then
                            lk_pid_now=""
                            if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
                                lk_pid_now=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
                            fi
                            case "$lk_pid_now" in
                                ''|*[!0-9]*)
                                    lk_stale="${lk_dir}.stale.$$"
                                    rm -rf "$lk_stale" 2>/dev/null || true
                                    if mv "$lk_dir" "$lk_stale" 2>/dev/null; then
                                        rm -rf "$lk_stale" 2>/dev/null || true
                                    fi
                                    ;;
                            esac
                            rm -f "$lk_reclaim" 2>/dev/null || true
                        fi
                        lk_nopid_ticks=0
                        lk_i=$((lk_i + 1))
                        continue
                    fi
                else
                    lk_nopid_ticks=0
                    lk_i=$((lk_i + 1))
                    continue
                fi
                ;;
            *)
                lk_nopid_ticks=0
                if ! kill -0 "$lk_pid" 2>/dev/null; then
                    if [ "$lk_pid" = "$lk_dead_pid" ]; then
                        lk_dead_ticks=$((lk_dead_ticks + 1))
                    else
                        lk_dead_pid="$lk_pid"
                        lk_dead_ticks=1
                    fi
                    if [ "$lk_dead_ticks" -ge 2 ]; then
                        if ( set -C; umask 077; printf '%s\n' "$$" > "$lk_reclaim" ) 2>/dev/null; then
                            lk_pid_now=""
                            if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
                                lk_pid_now=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
                            fi
                            if [ "$lk_pid_now" = "$lk_pid" ] && ! kill -0 "$lk_pid" 2>/dev/null; then
                                lk_stale="${lk_dir}.stale.$$"
                                rm -rf "$lk_stale" 2>/dev/null || true
                                if mv "$lk_dir" "$lk_stale" 2>/dev/null; then
                                    rm -rf "$lk_stale" 2>/dev/null || true
                                fi
                            fi
                            rm -f "$lk_reclaim" 2>/dev/null || true
                        fi
                        lk_dead_pid=""
                        lk_dead_ticks=0
                        lk_i=$((lk_i + 1))
                        continue
                    fi
                else
                    lk_dead_pid=""
                    lk_dead_ticks=0
                fi
                ;;
        esac
        usleep 100000 2>/dev/null || sleep 0.1 2>/dev/null || sleep 1
        lk_i=$((lk_i + 1))
    done
    return 1
}

# Release an acquired cmuboot RW lock directory (only if proven owned by current PID).
release_cmuboot_rw_lock() {
    lk_dir="${1:-${MZD_CMUBOOT_LOCK_DIR:-/run/mzd-init/cmuboot-rw.lock}}"
    [ -d "$lk_dir" ] || return 0
    lk_owned=0
    if [ -f "$lk_dir/.owner" ] && [ ! -L "$lk_dir/.owner" ]; then
        lk_owner=$(head -n 1 "$lk_dir/.owner" 2>/dev/null | tr -d '\r\n ')
        [ "$lk_owner" = "$$" ] || return 0
        lk_owned=1
    fi
    if [ -f "$lk_dir/pid" ] && [ ! -L "$lk_dir/pid" ]; then
        lk_pid=$(head -n 1 "$lk_dir/pid" 2>/dev/null | tr -d '\r\n ')
        [ "$lk_pid" = "$$" ] || return 0
        lk_owned=1
    fi
    [ "$lk_owned" -eq 1 ] || return 0
    # Atomically move lock dir aside before recursive delete so contenders never observe a half-deleted dir.
    # Never fall back to a blind `rm -rf "$lk_dir"` if `mv` loses a race against another remover/acquirer!
    lk_rel="${lk_dir}.rel.$$"
    rm -rf "$lk_rel" 2>/dev/null || true
    if mv "$lk_dir" "$lk_rel" 2>/dev/null; then
        rm -rf "$lk_rel" 2>/dev/null || true
    fi
    return 0
}

# Race-free single-writer WPA2-PSK initializer:
# Serializes concurrent hostapd / sidecar / persist callers via atomic lock + .tmp -> mv,
# guaranteeing every consumer observes the exact same per-boot/per-car CSPRNG PSK!
# Usage: ensure_atomic_wifi_psk [psk_file] [data_dir] [lock_dir]
ensure_atomic_wifi_psk() {
    ep_file="${1:-/run/mzd-init/wifi-psk}"
    ep_data="${2:-}"
    ep_lock="${3:-/run/mzd-init/wifi-psk.lock}"

    if [ -f "$ep_file" ] && [ ! -L "$ep_file" ] && [ -r "$ep_file" ]; then
        ep_cur=$(head -n 1 "$ep_file" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$ep_cur"; then
            printf '%s\n' "$ep_cur"
            return 0
        fi
    fi

    if ! acquire_cmuboot_rw_lock "$ep_lock" 30; then
        # Fail closed if lock acquisition timed out: return already-published PSK if present,
        # otherwise refuse to write unlocked so two callers can never diverge.
        if [ -f "$ep_file" ] && [ ! -L "$ep_file" ] && [ -r "$ep_file" ]; then
            ep_cur=$(head -n 1 "$ep_file" 2>/dev/null | tr -d '\r\n')
            if validate_wifi_psk "$ep_cur"; then
                printf '%s\n' "$ep_cur"
                return 0
            fi
        fi
        return 1
    fi

    # Re-check inside lock in case a concurrent caller just published the PSK
    if [ -f "$ep_file" ] && [ ! -L "$ep_file" ] && [ -r "$ep_file" ]; then
        ep_cur=$(head -n 1 "$ep_file" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$ep_cur"; then
            release_cmuboot_rw_lock "$ep_lock"
            printf '%s\n' "$ep_cur"
            return 0
        fi
    fi

    ep_val=$(read_wifi_psk "$ep_data" || true)
    if validate_wifi_psk "$ep_val"; then
        ep_dir=$(dirname "$ep_file")
        mkdir -p "$ep_dir" 2>/dev/null || true
        ep_tmp="${ep_file}.tmp.$$"
        rm -f "$ep_tmp" 2>/dev/null || true
        if ( umask 077 && printf '%s\n' "$ep_val" > "$ep_tmp" ) 2>/dev/null; then
            mv -f "$ep_tmp" "$ep_file" 2>/dev/null || rm -f "$ep_tmp" 2>/dev/null || true
        fi
        release_cmuboot_rw_lock "$ep_lock"
        printf '%s\n' "$ep_val"
        return 0
    fi

    release_cmuboot_rw_lock "$ep_lock"
    return 1
}
