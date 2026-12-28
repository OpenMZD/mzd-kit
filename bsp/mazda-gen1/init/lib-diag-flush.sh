#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Drive-Diag Boot Session Allocation, Disk Pruning & Atomic USB Flush.

strip_leading_zeros() {
    z_in="$1"
    while [ "${z_in#0}" != "$z_in" ] && [ "${#z_in}" -gt 1 ]; do
        z_in="${z_in#0}"
    done
    printf '%s\n' "$z_in"
}

is_valid_boot_session_id() {
    case "$1" in
        boot-[0-9]*)
            s_tail="${1#boot-}"
            case "$s_tail" in
                ''|*[!0-9]*) return 1 ;;
                *) return 0 ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

load_boot_session_id() {
    [ -n "$SESSION_FILE" ] || return 1
    [ -f "$SESSION_FILE" ] && [ ! -L "$SESSION_FILE" ] && [ -r "$SESSION_FILE" ] || return 1
    s_cand=$(head -n 1 "$SESSION_FILE" 2>/dev/null | tr -d '\r\n ')
    if is_valid_boot_session_id "$s_cand"; then
        BOOT_SESSION_DIR="$s_cand"
        return 0
    fi
    return 1
}

save_boot_session_id() {
    [ -n "$SESSION_FILE" ] || return 0
    is_valid_boot_session_id "$BOOT_SESSION_DIR" || return 1
    [ ! -L "$SESSION_FILE" ] || return 1
    s_dir=$(dirname "$SESSION_FILE")
    mkdir -p "$s_dir" 2>/dev/null || return 1
    s_tmp="${SESSION_FILE}.tmp.$$"
    rm -f "$s_tmp" 2>/dev/null || true
    if printf '%s\n' "$BOOT_SESSION_DIR" > "$s_tmp" 2>/dev/null; then
        mv -f "$s_tmp" "$SESSION_FILE" 2>/dev/null || rm -f "$s_tmp" 2>/dev/null || true
    else
        rm -f "$s_tmp" 2>/dev/null || true
    fi
    return 0
}

list_boot_dirs_sorted() {
    lb_root="$1"
    for bd in "$lb_root"/boot-[0-9]*; do
        [ -d "$bd" ] && [ ! -L "$bd" ] || continue
        bname=$(basename "$bd")
        num=${bname#boot-}
        case "$num" in
            ''|*[!0-9]*) continue ;;
        esac
        num_dec=$(strip_leading_zeros "$num")
        printf '%09d %s\n' "$num_dec" "$bname"
    done | sort -n | awk '{ print $2 }'
}

get_free_kb() {
    _gf_dir="$1"
    _gf_kb=""
    if [ -n "${MZD_DIAG_TEST_DF_CMD:-}" ]; then
        _gf_kb=$("$MZD_DIAG_TEST_DF_CMD" "$_gf_dir" 2>/dev/null | head -n 1 | tr -d ' \t\r\n' || true)
    elif command -v df >/dev/null 2>&1; then
        _gf_kb=$(df -Pk "$_gf_dir" 2>/dev/null | awk 'NR==2 { print $4 }' || true)
    else
        return 1
    fi
    case "$_gf_kb" in
        ''|*[!0-9]*) return 1 ;;
    esac
    printf '%s\n' "$_gf_kb"
    return 0
}

# Enforce USB free-space floor (default 64 MiB): prune oldest `boot-*` directories (strictly
# excluding current BOOT_SESSION_DIR) until free space >= MIN_FREE_KB; fail-safe if `df` unavailable.
prune_for_disk_space() {
    _pf_root="$1"
    [ "$MIN_FREE_KB" -gt 0 ] || return 0
    _pf_guard=0
    while [ "$_pf_guard" -lt 256 ]; do
        _pf_guard=$((_pf_guard + 1))
        _pf_free=$(get_free_kb "$_pf_root") || return 0
        [ "$_pf_free" -ge "$MIN_FREE_KB" ] && return 0
        _pf_victim=""
        for _pf_cand in $(list_boot_dirs_sorted "$_pf_root"); do
            if [ -n "$_pf_cand" ] && [ "$_pf_cand" != "$BOOT_SESSION_DIR" ]; then
                _pf_victim="$_pf_cand"
                break
            fi
        done
        [ -n "$_pf_victim" ] || return 0
        rm -rf "${_pf_root:?}/${_pf_victim}" 2>/dev/null || return 0
    done
    return 0
}

# Allocate monotonic per-boot directory mzd-drive-logs/boot-<NNN>/ ONCE per CMU boot
# (persisted in SESSION_FILE outside STAGE_DIR) and prune oldest dirs beyond MAX_BOOT_DIRS
# (plus 64 MiB USB free-space floor).
ensure_boot_session_dir() {
    logs_root="$1"
    mkdir -p "$logs_root" 2>/dev/null || return 1

    if [ -z "$BOOT_SESSION_DIR" ]; then
        max_n=0
        for bd in "$logs_root"/boot-[0-9]*; do
            [ -d "$bd" ] && [ ! -L "$bd" ] || continue
            bname=$(basename "$bd")
            num=${bname#boot-}
            case "$num" in
                ''|*[!0-9]*) continue ;;
            esac
            num_clean=$(strip_leading_zeros "$num")
            if [ "$num_clean" -gt "$max_n" ]; then
                max_n="$num_clean"
            fi
        done
        next_n=$((max_n + 1))
        BOOT_SESSION_DIR=$(printf 'boot-%03d' "$next_n")
        mkdir -p "$logs_root/$BOOT_SESSION_DIR/logs" 2>/dev/null || return 1
        # Reset latest/ & cached flush offsets once per new boot so stale files never linger!
        rm -rf "${logs_root:?}/latest" 2>/dev/null || true
        reset_flush_offsets

        # Free-space safety first, then count-based retention (default MAX_BOOT_DIRS=50)
        prune_for_disk_space "$logs_root"

        case "$MAX_BOOT_DIRS" in
            ''|*[!0-9]*) MAX_BOOT_DIRS=50 ;;
        esac
        if [ "$MAX_BOOT_DIRS" -gt 0 ]; then
            boot_list=$(list_boot_dirs_sorted "$logs_root")
            b_cnt=$(printf '%s\n' "$boot_list" | awk 'NF { c++ } END { print c + 0 }')
            if [ "$b_cnt" -gt "$MAX_BOOT_DIRS" ]; then
                drop_n=$((b_cnt - MAX_BOOT_DIRS))
                printf '%s\n' "$boot_list" | head -n "$drop_n" | while IFS= read -r old_b; do
                    [ -n "$old_b" ] && [ "$old_b" != "$BOOT_SESSION_DIR" ] || continue
                    rm -rf "${logs_root:?}/${old_b}" 2>/dev/null || true
                done
            fi
        fi
        save_boot_session_id || true
    fi
    return 0
}

# Apply one append-only log plan entry to a single destination root (boot-NNN or latest).
# Writes ONLY delta bytes on steady growth and 0 B when unchanged; self-heals on missing/mismatch.
# Returns 0 only when the destination matches the target state so caches never advance on I/O error.
_apply_append_entry_to_dst() {
    _aa_dst_root="$1"
    _aa_mode="$2"
    _aa_rel="$3"
    _aa_p3="$4"
    _aa_p4="$5"
    _aa_max="$6"
    _aa_src="$7"
    _aa_dst="${_aa_dst_root}/${_aa_rel}"
    [ ! -L "$_aa_dst" ] || return 1
    mkdir -p "$(dirname "$_aa_dst")" 2>/dev/null || return 1

    if [ "$_aa_mode" = "skip" ]; then
        if [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p4" ]; then
            return 0
        fi
        copy_bounded_log "$_aa_src" "$_aa_dst" "$_aa_max"
        [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p4" ]
        return $?
    fi

    if [ "$_aa_mode" = "append" ]; then
        if [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p3" ] && [ -f "$STAGE_DIR/delta/$_aa_rel" ]; then
            cat "$STAGE_DIR/delta/$_aa_rel" >> "$_aa_dst" 2>/dev/null && return 0
        fi
        copy_bounded_log "$_aa_src" "$_aa_dst" "$_aa_max"
        [ -f "$_aa_dst" ] && [ "$(_file_size "$_aa_dst")" -eq "$_aa_p4" ]
        return $?
    fi

    if [ -f "$STAGE_DIR/full/$_aa_rel" ]; then
        cp -f "$STAGE_DIR/full/$_aa_rel" "$_aa_dst" 2>/dev/null
        return $?
    fi
    copy_bounded_log "$_aa_src" "$_aa_dst" "$_aa_max"
    [ -f "$_aa_dst" ]
    return $?
}

# Sync one staged snapshot file to BOTH boot-NNN and latest, skipping USB writes completely
# (0 B written!) whenever SHA-256 + byte size match the last flushed snapshot and both targets exist.
_sync_snapshot_file_pair() {
    _ss_src="$1"
    _ss_rel="$2"
    _ss_boot="$3"
    _ss_latest="$4"
    [ -f "$_ss_src" ] && [ ! -L "$_ss_src" ] || return 0
    _ss_key=$(_offset_key "$_ss_rel")
    _ss_sig=$(_file_sig "$_ss_src" 2>/dev/null || true)
    _ss_prev=$(_read_cached_sig "$_ss_key" 2>/dev/null || true)

    if [ -n "$_ss_sig" ] && [ "$_ss_sig" = "$_ss_prev" ]; then
        _ss_sz="${_ss_sig%%|*}"
        if [ -f "${_ss_boot}/${_ss_rel}" ] && [ ! -L "${_ss_boot}/${_ss_rel}" ] \
            && [ -f "${_ss_latest}/${_ss_rel}" ] && [ ! -L "${_ss_latest}/${_ss_rel}" ] \
            && [ "$(_file_size "${_ss_boot}/${_ss_rel}")" -eq "$_ss_sz" ] \
            && [ "$(_file_size "${_ss_latest}/${_ss_rel}")" -eq "$_ss_sz" ]; then
            return 0
        fi
    fi

    _ss_ok=1
    if [ ! -L "${_ss_boot}/${_ss_rel}" ]; then
        cp -f "$_ss_src" "${_ss_boot}/${_ss_rel}" 2>/dev/null || _ss_ok=0
    else
        _ss_ok=0
    fi
    if [ ! -L "${_ss_latest}/${_ss_rel}" ]; then
        cp -f "$_ss_src" "${_ss_latest}/${_ss_rel}" 2>/dev/null || _ss_ok=0
    else
        _ss_ok=0
    fi
    if [ "$_ss_ok" -eq 1 ] && [ -n "$_ss_sig" ]; then
        _write_cached_sig "$_ss_key" "$_ss_sig"
    fi
    return 0
}

flush_snapshot_to_dir() {
    dest_root="$1"
    logs_root="$dest_root/$DIAG_ROOT_NAME"
    ensure_boot_session_dir "$logs_root" || return 1
    prune_for_disk_space "$logs_root"

    boot_dst="$logs_root/$BOOT_SESSION_DIR"
    latest_dst="$logs_root/latest"
    mkdir -p "$boot_dst/logs" "$latest_dst/logs" 2>/dev/null || return 1

    # 1. Snapshot files (`dmesg`, `cmdline`, `interrupts`, `adv7180`, `camera-pipe`, `bt-wifi-alsa`, `wlcore-post90`):
    #    skipped completely (0 B written) when unchanged since last flush!
    for f in dmesg.txt cmdline.txt interrupts.txt adv7180-regs.txt camera-pipe.txt bt-wifi-alsa.txt wlcore-post90.txt; do
        _sync_snapshot_file_pair "$STAGE_DIR/$f" "$f" "$boot_dst" "$latest_dst"
    done

    # 2. Append-only logs + `telemetry.jsonl`: fast byte-offset delta append (0 B when unchanged!)
    if [ -f "$STAGE_DIR/.append-plan" ]; then
        while IFS='|' read -r _ap_mode _ap_rel _ap_key _ap_p3 _ap_p4 _ap_max _ap_src; do
            [ -n "$_ap_mode" ] && [ -n "$_ap_rel" ] || continue
            _ap_ok=1
            _apply_append_entry_to_dst "$boot_dst" "$_ap_mode" "$_ap_rel" "$_ap_p3" "$_ap_p4" "$_ap_max" "$_ap_src" || _ap_ok=0
            _apply_append_entry_to_dst "$latest_dst" "$_ap_mode" "$_ap_rel" "$_ap_p3" "$_ap_p4" "$_ap_max" "$_ap_src" || _ap_ok=0
            if [ "$_ap_ok" -eq 1 ]; then
                _write_cached_offset "$_ap_key" "$_ap_p4"
            else
                # Invalidate cached offset on partial/mismatched write or live-growth fallback so
                # the next flush performs one clean atomic `full` resync and re-locks delta append!
                _write_cached_offset "$_ap_key" "-1"
            fi
        done < "$STAGE_DIR/.append-plan"
    fi

    # 3. Non-append service snapshots (`.prev`, `mzdd-flight-recorder.txt`, `crash-*.txt`)
    for lf in "$STAGE_DIR"/logs/*; do
        [ -f "$lf" ] && [ ! -L "$lf" ] || continue
        _sync_snapshot_file_pair "$lf" "logs/$(basename "$lf")" "$boot_dst" "$latest_dst"
    done

    # 4. Guest structured logs (`$MZD_GUEST_LOG_DIR`)
    if [ -d "$STAGE_DIR/logs/guest" ] && [ ! -L "$STAGE_DIR/logs/guest" ]; then
        if [ ! -L "$boot_dst/logs/guest" ] && [ ! -L "$latest_dst/logs/guest" ]; then
            mkdir -p "$boot_dst/logs/guest" "$latest_dst/logs/guest" 2>/dev/null || true
            for glf in "$STAGE_DIR"/logs/guest/*; do
                [ -f "$glf" ] && [ ! -L "$glf" ] || continue
                _sync_snapshot_file_pair "$glf" "logs/guest/$(basename "$glf")" "$boot_dst" "$latest_dst"
            done
        fi
    fi
    return 0
}

flush_snapshot() {
    stage_ram_snapshot || return 1

    fl_rc=0
    if [ "$DIR_MODE" -eq 1 ]; then
        if [ -n "${MZD_USB_FAT32_LOCK:-}" ]; then
            if ! FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}" MZD_DIAG_SESSION_FILE="$SESSION_FILE" MZD_DIAG_OFFSETS_DIR="$OFFSETS_DIR" \
                run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-dir-flush "$USB_DIR"; then
                echo "DRIVE_DIAG_WARN: locked dir flush failed or lock busy ($USB_FAT32_LOCK), skipping flush" >&2
                fl_rc=1
            fi
        else
            if ! acquire_cmuboot_rw_lock "$LOCK_DIR" 50; then
                echo "DRIVE_DIAG_WARN: lock busy ($LOCK_DIR), skipping flush" >&2
                fl_rc=1
            else
                LOCK_HELD=1
                dir_rc=0
                FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}" MZD_DIAG_SESSION_FILE="$SESSION_FILE" MZD_DIAG_OFFSETS_DIR="$OFFSETS_DIR" sh "$0" --locked-dir-flush "$USB_DIR" || dir_rc=$?
                release_cmuboot_rw_lock "$LOCK_DIR"
                LOCK_HELD=0
                [ "$dir_rc" -eq 0 ] || fl_rc="$dir_rc"
            fi
        fi
        if [ "$fl_rc" -eq 0 ]; then
            load_boot_session_id || true
        fi
        cleanup_stage_dir
        return "$fl_rc"
    fi

    if [ -z "$BOOT_DEV" ] || [ ! -b "$BOOT_DEV" ]; then
        cleanup_stage_dir
        return 1
    fi
    if ! FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}" MZD_DIAG_SESSION_FILE="$SESSION_FILE" MZD_DIAG_OFFSETS_DIR="$OFFSETS_DIR" \
        run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-flush "$BOOT_DEV"; then
        echo "DRIVE_DIAG_WARN: locked flush failed or lock busy ($USB_FAT32_LOCK), skipping flush" >&2
        fl_rc=1
    else
        load_boot_session_id || true
    fi
    cleanup_stage_dir
    return "$fl_rc"
}
