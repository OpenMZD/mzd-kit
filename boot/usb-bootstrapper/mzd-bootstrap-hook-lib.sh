#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Self-Update & Post-Reverse Deferred Boot Watcher Library
#
# Sourced by `mzd-bootstrap-hook.sh` on Stock Mazda Connect Gen-1 Linux 3.0.35.
# Pure POSIX `/bin/sh` (BusyBox 1.19/1.20 safe: zero bashisms, zero `grep -F/-x/-E`,
# zero `head -c`, zero `printf ... >/dev/null`).

# Atomically install one RAM-staged file onto `$dst` with `chmod 755`, `sync`, and `cmp -s`.
atomic_replace_hook_file() {
    src_file="$1"
    dst_file="$2"
    UPD_DST_TMP="${dst_file}.upd.$$"
    if [ -L "$UPD_DST_TMP" ] || [ -L "$dst_file" ]; then
        UPD_DST_TMP=""
        return 1
    fi
    if cp -f "$src_file" "$UPD_DST_TMP" 2>/dev/null \
        && chmod 755 "$UPD_DST_TMP" 2>/dev/null \
        && sync \
        && mv -f "$UPD_DST_TMP" "$dst_file" 2>/dev/null \
        && sync \
        && cmp -s "$src_file" "$dst_file" 2>/dev/null; then
        UPD_DST_TMP=""
        return 0
    fi
    rm -f "$UPD_DST_TMP" 2>/dev/null || true
    UPD_DST_TMP=""
    return 1
}

# Mode A Bootstrap Upgrade:
# Returns 0 ONLY when `$SELF_SCRIPT` (and sibling `mzd-bootstrap-hook-lib.sh` when present in
# USB `SHA256SUMS`) was atomically updated from a SHA-256 & syntax-verified copy on
# `$BOOT_DIR/mzd-bootstrap/`. Caller must then `cleanup` and re-exec once with
# `MZD_HOOK_SELF_UPDATED=1`. Returns 1 on up-to-date no-op or any validation failure.
maybe_self_update_hook() {
    lib_heal_only=0
    if [ "${MZD_HOOK_SELF_UPDATED:-0}" = "1" ]; then
        [ "${MZD_HOOK_LIB_HEALED:-0}" != "1" ] || return 1
        lib_heal_only=1
    fi
    [ "$DISABLE_SELF_UPDATE" != "1" ] || return 1
    [ -n "$SELF_DIR" ] && [ -d "$SELF_DIR" ] && [ ! -L "$SELF_DIR" ] || return 1
    [ -n "$SELF_SCRIPT" ] && [ -f "$SELF_SCRIPT" ] && [ ! -L "$SELF_SCRIPT" ] || return 1
    [ -n "$BOOT_DIR" ] && [ -d "$BOOT_DIR" ] && [ ! -L "$BOOT_DIR" ] || return 1

    # Respect uninstall and escape-hatch markers (never mutate rootfs when escaping/uninstalling).
    if [ -e "$BOOT_DIR/UNINSTALL_MZD_BOOTSTRAP" ] || [ -L "$BOOT_DIR/UNINSTALL_MZD_BOOTSTRAP" ] \
        || [ -e "$BOOT_DIR/UNINSTALL_GREENLIGHT_BOOTSTRAP" ] || [ -L "$BOOT_DIR/UNINSTALL_GREENLIGHT_BOOTSTRAP" ]; then
        return 1
    fi
    if has_escape_hatch_flag; then
        return 1
    fi

    upd_dir="$BOOT_DIR/mzd-bootstrap"
    upd_hook="$upd_dir/mzd-bootstrap-hook.sh"
    upd_lib="$upd_dir/mzd-bootstrap-hook-lib.sh"
    upd_sums="$upd_dir/SHA256SUMS"
    [ -d "$upd_dir" ] && [ ! -L "$upd_dir" ] || return 1
    [ -f "$upd_hook" ] && [ ! -L "$upd_hook" ] || return 1
    [ -f "$upd_sums" ] && [ ! -L "$upd_sums" ] || return 1

    # Reject symlinked sibling hook library on USB fail-closed.
    if [ -L "$upd_lib" ]; then
        self_update_log "SELF_UPDATE_REJECT: symlink_hook_lib"
        return 1
    fi
    has_upd_lib=0
    if [ -f "$upd_lib" ]; then
        has_upd_lib=1
    fi

    # Fast 0 ms identical check: already up to date -> zero flash writes.
    hook_same=0
    if cmp -s "$upd_hook" "$SELF_SCRIPT" 2>/dev/null; then
        hook_same=1
    fi
    lib_same=1
    if [ "$has_upd_lib" -eq 1 ]; then
        if [ ! -f "$SELF_HOOK_LIB" ] || [ -L "$SELF_HOOK_LIB" ] \
            || ! sh -n "$SELF_HOOK_LIB" >/dev/null 2>&1 \
            || ! cmp -s "$upd_lib" "$SELF_HOOK_LIB" 2>/dev/null; then
            lib_same=0
        fi
    fi
    if [ "$lib_heal_only" -eq 1 ]; then
        if [ "$hook_same" -ne 1 ] || [ "$has_upd_lib" -ne 1 ] || [ "$lib_same" -eq 1 ]; then
            return 1
        fi
    elif [ "$hook_same" -eq 1 ] && [ "$lib_same" -eq 1 ]; then
        return 1
    fi

    hook_sz=$(wc -c < "$upd_hook" 2>/dev/null | tr -d ' \t\r\n')
    sums_sz=$(wc -c < "$upd_sums" 2>/dev/null | tr -d ' \t\r\n')
    case "$hook_sz" in
        ""|*[!0-9]*) self_update_log "SELF_UPDATE_REJECT: bad_hook_size"; return 1 ;;
    esac
    case "$sums_sz" in
        ""|*[!0-9]*) self_update_log "SELF_UPDATE_REJECT: bad_sums_size"; return 1 ;;
    esac
    if [ "$hook_sz" -le 0 ] || [ "$hook_sz" -gt "$MAX_HOOK_BYTES" ] \
        || [ "$sums_sz" -le 0 ] || [ "$sums_sz" -gt "$MAX_HOOK_BYTES" ]; then
        self_update_log "SELF_UPDATE_REJECT: size_out_of_bounds hook=$hook_sz sums=$sums_sz"
        return 1
    fi
    if [ "$has_upd_lib" -eq 1 ]; then
        lib_sz=$(wc -c < "$upd_lib" 2>/dev/null | tr -d ' \t\r\n')
        case "$lib_sz" in
            ""|*[!0-9]*) self_update_log "SELF_UPDATE_REJECT: bad_lib_size"; return 1 ;;
        esac
        if [ "$lib_sz" -le 0 ] || [ "$lib_sz" -gt "$MAX_HOOK_BYTES" ]; then
            self_update_log "SELF_UPDATE_REJECT: lib_size_out_of_bounds lib=$lib_sz"
            return 1
        fi
    fi

    # Stage candidate files into private 0700 RAM temp dir FIRST (closes TOCTOU!).
    UPD_TMP="${TMP_EXEC_DIR}/mzd-hook-upd.$$"
    rm -rf "$UPD_TMP" 2>/dev/null || true
    if ! ( umask 077 && mkdir -p "$UPD_TMP" && chmod 700 "$UPD_TMP" \
        && cp -f "$upd_sums" "$UPD_TMP/SHA256SUMS" \
        && cp -f "$upd_hook" "$UPD_TMP/mzd-bootstrap-hook.sh" \
        && { [ "$has_upd_lib" -ne 1 ] || cp -f "$upd_lib" "$UPD_TMP/mzd-bootstrap-hook-lib.sh"; } ); then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: stage_failed"
        return 1
    fi

    # Parse SHA256SUMS fail-closed for exact single `mzd-bootstrap-hook.sh` (and lib) digests.
    exp_hash=""
    exp_lib_hash=""
    seen_hook=0
    seen_lib=0
    bad_sums=0
    while IFS= read -r line || [ -n "$line" ]; do
        [ -n "$line" ] || continue
        h=$(printf '%s\n' "$line" | awk '{print $1}')
        f=$(printf '%s\n' "$line" | awk '{print $2}')
        extra=$(printf '%s\n' "$line" | awk '{print $3}')
        if [ -n "$extra" ] || [ "${#h}" -ne 64 ]; then
            bad_sums=1
            break
        fi
        case "$h" in
            *[!0-9a-f]*) bad_sums=1; break ;;
        esac
        if [ "$f" = "mzd-bootstrap-hook.sh" ]; then
            exp_hash="$h"
            seen_hook=$((seen_hook + 1))
        elif [ "$f" = "mzd-bootstrap-hook-lib.sh" ]; then
            exp_lib_hash="$h"
            seen_lib=$((seen_lib + 1))
        fi
    done < "$UPD_TMP/SHA256SUMS"

    if [ "$bad_sums" -ne 0 ] || [ "$seen_hook" -ne 1 ] || [ -z "$exp_hash" ] \
        || [ "$seen_lib" -gt 1 ] \
        || { [ "$has_upd_lib" -eq 1 ] && [ "$seen_lib" -ne 1 ]; } \
        || { [ "$has_upd_lib" -ne 1 ] && [ "$seen_lib" -ne 0 ]; }; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: invalid_sha256sums seen=$seen_hook lib=$seen_lib"
        return 1
    fi

    if ! got_hash=$(compute_sha256 "$UPD_TMP/mzd-bootstrap-hook.sh"); then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: no_sha256_tool"
        return 1
    fi
    if [ "$got_hash" != "$exp_hash" ]; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: sha256_mismatch exp=$exp_hash got=$got_hash"
        return 1
    fi

    # Validate POSIX syntax and hook identity sentinel before touching installed hook.
    if ! sh -n "$UPD_TMP/mzd-bootstrap-hook.sh" >/dev/null 2>&1; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: syntax_check_failed"
        return 1
    fi
    first_line=$(head -n 1 "$UPD_TMP/mzd-bootstrap-hook.sh" 2>/dev/null || true)
    if [ "$first_line" != "#!/bin/sh" ] \
        || ! awk 'index($0, "has_valid_cmuboot") > 0 { ok = 1; exit } END { exit(ok ? 0 : 1) }' "$UPD_TMP/mzd-bootstrap-hook.sh" 2>/dev/null; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
        self_update_log "SELF_UPDATE_REJECT: sentinel_check_failed"
        return 1
    fi

    if [ "$has_upd_lib" -eq 1 ]; then
        if ! got_lib_hash=$(compute_sha256 "$UPD_TMP/mzd-bootstrap-hook-lib.sh"); then
            rm -rf "$UPD_TMP" 2>/dev/null || true
            UPD_TMP=""
            self_update_log "SELF_UPDATE_REJECT: no_sha256_tool"
            return 1
        fi
        if [ "$got_lib_hash" != "$exp_lib_hash" ]; then
            rm -rf "$UPD_TMP" 2>/dev/null || true
            UPD_TMP=""
            self_update_log "SELF_UPDATE_REJECT: lib_sha256_mismatch exp=$exp_lib_hash got=$got_lib_hash"
            return 1
        fi
        if ! sh -n "$UPD_TMP/mzd-bootstrap-hook-lib.sh" >/dev/null 2>&1; then
            rm -rf "$UPD_TMP" 2>/dev/null || true
            UPD_TMP=""
            self_update_log "SELF_UPDATE_REJECT: lib_syntax_check_failed"
            return 1
        fi
        lib_first=$(head -n 1 "$UPD_TMP/mzd-bootstrap-hook-lib.sh" 2>/dev/null || true)
        if [ "$lib_first" != "#!/bin/sh" ] \
            || ! awk 'index($0, "maybe_self_update_hook") > 0 { ok = 1; exit } END { exit(ok ? 0 : 1) }' "$UPD_TMP/mzd-bootstrap-hook-lib.sh" 2>/dev/null; then
            rm -rf "$UPD_TMP" 2>/dev/null || true
            UPD_TMP=""
            self_update_log "SELF_UPDATE_REJECT: lib_sentinel_check_failed"
            return 1
        fi
    fi

    # Remount `/` RW ONLY on live CMU `/jci/scripts/` when `/` is RO and remount is enabled.
    ROOT_REMOUNTED=0
    if [ "$SELF_UPDATE_NO_REMOUNT" != "1" ]; then
        case "$SELF_SCRIPT" in
            /jci/scripts/*)
                if mount_has_opt "/" "ro"; then
                    if mount -o remount,rw / 2>/dev/null; then
                        ROOT_REMOUNTED=1
                    else
                        rm -rf "$UPD_TMP" 2>/dev/null || true
                        UPD_TMP=""
                        self_update_log "SELF_UPDATE_REJECT: root_remount_rw_failed"
                        return 1
                    fi
                fi
                ;;
        esac
    fi

    had_orig_lib=0
    if [ "$has_upd_lib" -eq 1 ] && [ "$lib_same" -ne 1 ] \
        && [ -f "$SELF_HOOK_LIB" ] && [ ! -L "$SELF_HOOK_LIB" ]; then
        if cp -f "$SELF_HOOK_LIB" "$UPD_TMP/orig-hook-lib.sh" 2>/dev/null; then
            had_orig_lib=1
        fi
    fi

    upd_ok=1
    lib_replaced=0
    if [ "$has_upd_lib" -eq 1 ] && [ "$lib_same" -ne 1 ]; then
        if atomic_replace_hook_file "$UPD_TMP/mzd-bootstrap-hook-lib.sh" "$SELF_HOOK_LIB"; then
            lib_replaced=1
        else
            upd_ok=0
        fi
    fi
    if [ "$upd_ok" -eq 1 ] && [ "$hook_same" -ne 1 ]; then
        if ! atomic_replace_hook_file "$UPD_TMP/mzd-bootstrap-hook.sh" "$SELF_SCRIPT"; then
            upd_ok=0
            if [ "$lib_replaced" -eq 1 ]; then
                if [ "$had_orig_lib" -eq 1 ]; then
                    atomic_replace_hook_file "$UPD_TMP/orig-hook-lib.sh" "$SELF_HOOK_LIB" || true
                else
                    rm -f "$SELF_HOOK_LIB" 2>/dev/null || true
                    sync
                fi
            fi
        fi
    fi

    if [ "$ROOT_REMOUNTED" -eq 1 ]; then
        sync
        mount -o remount,ro / 2>/dev/null || true
        ROOT_REMOUNTED=0
    fi
    rm -rf "$UPD_TMP" 2>/dev/null || true
    UPD_TMP=""

    if [ "$upd_ok" -eq 1 ]; then
        self_update_log "SELF_UPDATE_OK: sha256=$exp_hash"
        return 0
    fi
    self_update_log "SELF_UPDATE_REJECT: atomic_replace_failed"
    return 1
}

release_defer_lock() {
    if [ "$DEFER_LOCK_OWNED" -eq 1 ]; then
        rm -f "$DEFER_LOCK_DIR/pid" 2>/dev/null || true
        rmdir "$DEFER_LOCK_DIR" 2>/dev/null || true
        DEFER_LOCK_OWNED=0
    fi
}

cleanup_defer() {
    cleanup
    release_defer_lock
}

# Atomic single-watcher lock guard (`/tmp/mzd-boot-defer.lock`) with single bounded
# dead-PID stale reclaim (zero infinite loop; never disturbs a live watcher).
acquire_defer_lock() {
    [ ! -L "$DEFER_LOCK_DIR" ] || return 1
    if mkdir "$DEFER_LOCK_DIR" 2>/dev/null; then
        return 0
    fi
    if [ -d "$DEFER_LOCK_DIR" ] && [ -f "$DEFER_LOCK_DIR/pid" ] && [ ! -L "$DEFER_LOCK_DIR/pid" ]; then
        old_pid=$(head -n 1 "$DEFER_LOCK_DIR/pid" 2>/dev/null | tr -d ' \t\r\n')
        case "$old_pid" in
            ""|*[!0-9]*) ;;
            *)
                if ! kill -0 "$old_pid" 2>/dev/null; then
                    rm -f "$DEFER_LOCK_DIR/pid" 2>/dev/null || true
                    rmdir "$DEFER_LOCK_DIR" 2>/dev/null || true
                    if mkdir "$DEFER_LOCK_DIR" 2>/dev/null; then
                        return 0
                    fi
                fi
                ;;
        esac
    fi
    return 1
}

watch_usb_present() {
    if [ -n "$WATCH_BOOT_DIR" ]; then
        has_valid_cmuboot "$WATCH_BOOT_DIR"
        return $?
    fi
    for cand in $MOUNT_CANDIDATES; do
        if has_valid_cmuboot "$cand"; then
            return 0
        fi
    done
    if [ -n "$WATCH_BOOT_DEV" ] && [ -b "$WATCH_BOOT_DEV" ]; then
        return 0
    fi
    return 1
}

reacquire_watch_boot_dir() {
    BOOT_DIR=""
    if [ -n "$WATCH_BOOT_DIR" ]; then
        if has_valid_cmuboot "$WATCH_BOOT_DIR"; then
            BOOT_DIR="$WATCH_BOOT_DIR"
            return 0
        fi
        return 1
    fi
    for cand in $MOUNT_CANDIDATES; do
        if has_valid_cmuboot "$cand"; then
            BOOT_DIR="$cand"
            return 0
        fi
    done
    if [ -n "$WATCH_BOOT_DEV" ] && [ -b "$WATCH_BOOT_DEV" ]; then
        mkdir -p "$MOUNT_DIR" 2>/dev/null || true
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$WATCH_BOOT_DEV" "$MOUNT_DIR" 2>/dev/null; then
            if has_valid_cmuboot "$MOUNT_DIR"; then
                if mount -o remount,rw,noatime,sync,nosuid,nodev "$MOUNT_DIR" 2>/dev/null; then
                    # shellcheck disable=SC2034 # Shared mount state cleaned up by mzd-bootstrap-hook.sh::cleanup
                    MOUNTED_BY_HOOK=1
                    BOOT_DIR="$MOUNT_DIR"
                    return 0
                fi
            fi
            umount "$MOUNT_DIR" 2>/dev/null || true
        fi
    fi
    return 1
}

# Detached Post-Reverse Deferred Boot Watcher Mode (--defer-reverse-watch)
run_defer_reverse_watch() {
    trap cleanup_defer EXIT TERM INT
    if [ "${MZD_HOOK_DEFER_HANDED_OFF:-0}" = "1" ]; then
        if [ ! -d "$DEFER_LOCK_DIR" ] || [ -L "$DEFER_LOCK_DIR" ]; then
            exit 0
        fi
        DEFER_LOCK_OWNED=1
    else
        if ! acquire_defer_lock; then
            exit 0
        fi
        DEFER_LOCK_OWNED=1
    fi
    ( umask 077 && printf '%s\n' "$$" > "$DEFER_LOCK_DIR/pid" ) 2>/dev/null || true

    if [ -z "$WATCH_BOOT_DIR" ] && [ -z "$WATCH_BOOT_DEV" ]; then
        defer_log "DEFER_ABORT: missing_watch_target"
        exit 0
    fi

    defer_log "DEFER_WATCH_START: max_s=$DEFER_MAX_S poll_us=$DEFER_POLL_US boot_dir=${WATCH_BOOT_DIR:-none} boot_dev=${WATCH_BOOT_DEV:-none}"

    use_usleep=0
    if command -v usleep >/dev/null 2>&1; then
        use_usleep=1
        poll_ms=$((DEFER_POLL_US / 1000))
        [ "$poll_ms" -lt 10 ] && poll_ms=10
        max_ticks=$(( (DEFER_MAX_S * 1000 + poll_ms - 1) / poll_ms ))
    else
        max_ticks="$DEFER_MAX_S"
    fi
    [ "$max_ticks" -lt 1 ] && max_ticks=1

    tick=0
    clear_streak=0
    retries=0
    while [ "$tick" -lt "$max_ticks" ]; do
        if [ "$use_usleep" -eq 1 ]; then
            usleep "$DEFER_POLL_US" 2>/dev/null || sleep 1
        else
            sleep 1
        fi
        tick=$((tick + 1))

        if ! watch_usb_present; then
            defer_log "DEFER_ABORT: usb_removed tick=$tick"
            exit 0
        fi
        if has_escape_hatch_flag; then
            defer_log "DEFER_ABORT: escape_hatch tick=$tick"
            exit 0
        fi

        if is_reverse_clear; then
            clear_streak=$((clear_streak + 1))
        else
            clear_streak=0
            continue
        fi
        if [ "$clear_streak" -lt "$DEFER_CLEAR_READS" ]; then
            continue
        fi

        # 2 consecutive clear reads (~1.0s settle): acquire hook lock and re-invoke mzd-carrier
        lk_try=0
        while [ "$lk_try" -lt 4 ]; do
            if mkdir "$LOCK_DIR" 2>/dev/null; then
                LOCK_ACQUIRED=1
                break
            fi
            if [ "$use_usleep" -eq 1 ]; then
                usleep 250000 2>/dev/null || sleep 1
            else
                sleep 1
            fi
            lk_try=$((lk_try + 1))
        done
        if [ "$LOCK_ACQUIRED" -ne 1 ]; then
            clear_streak=0
            continue
        fi

        if ! reacquire_watch_boot_dir; then
            cleanup
            defer_log "DEFER_ABORT: usb_removed tick=$tick"
            exit 0
        fi
        if ! prepare_carrier_exec; then
            cleanup
            defer_log "DEFER_ABORT: prepare_failed tick=$tick"
            exit 0
        fi
        # Final pre-exec FMVSS 111 check: if Reverse re-asserted during mount/stage, yield immediately
        if ! is_reverse_clear; then
            cleanup
            clear_streak=0
            continue
        fi

        retries=$((retries + 1))
        defer_log "DEFER_RETRY: attempt=$retries boot_dir=$BOOT_DIR tick=$tick"
        run_carrier_bin 1
        cleanup

        if [ "$CARRIER_RC" -eq 0 ]; then
            defer_log "DEFER_RETRY_OK: attempt=$retries"
            exit 0
        elif [ "$CARRIER_RC" -eq 13 ]; then
            defer_log "DEFER_RETRY_DEFERRED: attempt=$retries rc=13"
            if [ "$retries" -ge "$DEFER_MAX_RETRIES" ]; then
                defer_log "DEFER_MAX_RETRIES: exhausted=$retries"
                exit 0
            fi
            clear_streak=0
            continue
        else
            defer_log "DEFER_ABORT: non_defer_exit rc=$CARRIER_RC"
            exit 0
        fi
    done

    defer_log "DEFER_TIMEOUT: max_s=$DEFER_MAX_S ticks=$tick"
    exit 0
}

spawn_defer_reverse_watcher() {
    w_dir="$1"
    w_dev="$2"
    if [ "$DEFER_MAX_S" -gt 0 ] \
        && [ -f "$SELF_SCRIPT" ] && [ ! -L "$SELF_SCRIPT" ] \
        && [ -f "$SELF_HOOK_LIB" ] && [ ! -L "$SELF_HOOK_LIB" ] \
        && { [ -n "$w_dir" ] || [ -n "$w_dev" ]; }; then
        if [ -n "$REVERSE_GPIO_OVERRIDE" ] || [ -d /sys/class/gpio ] || [ -d /sys/devices/virtual/gpio ]; then
            if acquire_defer_lock; then
                if [ -n "$DEFER_LOG_FILE" ] && [ ! -L "$DEFER_LOG_FILE" ] && [ ! -d "$DEFER_LOG_FILE" ]; then
                    MZD_HOOK_DEFER_HANDED_OFF=1 \
                        sh "$SELF_SCRIPT" --defer-reverse-watch "$w_dir" "$w_dev" </dev/null >>"$DEFER_LOG_FILE" 2>&1 &
                else
                    echo "MZD_HOOK_WARN: unsafe DEFER_LOG_FILE='${DEFER_LOG_FILE}'; watcher inheriting stderr" >&2
                    MZD_HOOK_DEFER_HANDED_OFF=1 \
                        sh "$SELF_SCRIPT" --defer-reverse-watch "$w_dir" "$w_dev" </dev/null >&2 &
                fi
                w_pid=$!
                if [ -n "$w_pid" ]; then
                    ( umask 077 && printf '%s\n' "$w_pid" > "$DEFER_LOCK_DIR/pid" ) 2>/dev/null || true
                else
                    DEFER_LOCK_OWNED=1
                    release_defer_lock
                fi
            fi
        fi
    fi
}
