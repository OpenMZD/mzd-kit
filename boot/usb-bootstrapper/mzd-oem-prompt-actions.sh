#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot Phase 4 — OEM Prompt Action Dispatch, MZF1 Recovery & Direct Stage 2 Handoff
#
# Sourced by `mzd-oem-prompt.sh` on Stock Mazda Connect Gen-1 Linux 3.0.35 (BusyBox 1.19/1.20).
# Implements reboot/error reporting, MZF1 factory Sector 0 extraction, TOOB verification,
# Direct Stage 2 (`kexec-stock --via-kexec-module`) handoff, and `cancel`/`try`/`resume`/`install`.

do_cmu_reboot() {
    : > "$WORK_DIR/rebooting" 2>/dev/null || true
    if [ "$NO_REBOOT" -eq 1 ]; then
        log_msg "OEM_REBOOT_SKIPPED: no_reboot_flag"
        return 0
    fi
    flush_usb_log
    if [ "$USE_ROOT" -eq 0 ]; then
        sync 2>/dev/null || true
        reboot 2>/dev/null || resetboard 2>/dev/null || true
        # Keep localhost tcpsvd alive serving `rebooting:true` while Stock init shuts down
        # Opera/JCI (~5-10s) so the blocking progress overlay never flashes a false error.
        sleep 15 2>/dev/null || true
    elif [ -n "$REBOOT_CMD" ] && [ -x "$REBOOT_CMD" ] && [ ! -L "$REBOOT_CMD" ]; then
        "$REBOOT_CMD" >/dev/null 2>&1 || true
    fi
}

# Extract and SHA-256-verify the 512 B factory Sector 0 from an MZF1 anchor in `boot1`
# (Slot A @ 1024 or Slot B @ 3072: magic[0..4]="MZF1", sector0_sha[44..76], factory_sector0[76..588]).
extract_mzf1_factory_sector0() {
    em_boot1="$1"
    em_out="$2"
    [ -n "$em_boot1" ] && [ -e "$em_boot1" ] || return 1
    for em_off in 1024 3072; do
        em_magic=$(dd if="$em_boot1" bs=1 skip="$em_off" count=4 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
        if [ "$em_magic" = "4d5a4631" ]; then
            em_exp_sha=$(dd if="$em_boot1" bs=1 skip="$((em_off + 44))" count=32 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            dd if="$em_boot1" of="$em_out" bs=1 skip="$((em_off + 76))" count=512 2>/dev/null || continue
            em_s0_magic=$(dd if="$em_out" bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
            em_got_sha=$(compute_sha256 "$em_out" 2>/dev/null || true)
            if [ "$em_s0_magic" = "544f4f42" ] && [ "${#em_exp_sha}" -eq 64 ] && [ "$em_got_sha" = "$em_exp_sha" ]; then
                return 0
            fi
        fi
    done
    rm -f "$em_out" 2>/dev/null || true
    return 1
}

# Clear/settle any stale unsettled or exhausted `cmu-boot.state` on explicit interactive user
# clicks (`Try` / `Install` / `Resume`) so an already-poisoned USB stick recovers automatically.
reset_stale_bootloop_state_if_present() {
    r_dir="$1"
    r_st="${r_dir}/cmu-boot.state"
    [ -f "$r_st" ] && [ ! -L "$r_st" ] || return 0
    if grep -q '^status=settled$' "$r_st" 2>/dev/null \
        && ! grep -q '^remaining_attempts=0$' "$r_st" 2>/dev/null \
        && ! grep -q '^skip_next_boot=true$' "$r_st" 2>/dev/null; then
        return 0
    fi
    if [ -x "$WORK_DIR/mzd-carrier" ] && [ ! -L "$WORK_DIR/mzd-carrier" ] \
        && "$WORK_DIR/mzd-carrier" settle --boot-dir "$r_dir" >/dev/null 2>&1; then
        log_msg "OEM_BOOTLOOP_STATE_RESET: settled_via_carrier"
        return 0
    fi
    rm -f "$r_st" 2>/dev/null || true
    log_msg "OEM_BOOTLOOP_STATE_RESET: removed_stale_state"
    return 0
}

describe_carrier_error_message() {
    case "$1" in
        10) printf '%s' "USB manifest is missing or invalid." ;;
        11) printf '%s' "USB files failed integrity verification." ;;
        12) printf '%s' "Boot attempts limit reached on USB stick." ;;
        13) printf '%s' "Shift out of Reverse and try again." ;;
        14) printf '%s' "Boot was canceled." ;;
        15) printf '%s' "USB drive could not be prepared." ;;
        *) printf '%s' "No changes were applied. Check the USB log and try again." ;;
    esac
}

# Publish a structured `status=error` payload for Opera `/ping` and keep `tcpsvd` alive briefly
# (until Opera acknowledges via `/ping` or ERROR_HOLD_S elapses) so the error overlay displays
# the exact message and code instead of flashing away on immediate socket teardown.
report_prompt_error() {
    e_code="$1"
    e_title="$2"
    e_msg="$3"
    [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ] && [ ! -L "$WORK_DIR" ] || return 0
    e_code_j=$(json_escape "$e_code")
    e_title_j=$(json_escape "$e_title")
    e_msg_j=$(json_escape "$e_msg")
    printf '{"code":"%s","title":"%s","message":"%s"}\n' \
        "$e_code_j" "$e_title_j" "$e_msg_j" > "$WORK_DIR/error.json.tmp" 2>/dev/null \
        && mv -f "$WORK_DIR/error.json.tmp" "$WORK_DIR/error.json" 2>/dev/null || true
    if [ -n "$TCPSVD_PID" ] && [ "$ERROR_HOLD_S" -gt 0 ]; then
        eh_w=0
        while [ "$eh_w" -lt "$ERROR_HOLD_S" ]; do
            [ -f "$WORK_DIR/error_ack" ] && break
            pid_alive "$TCPSVD_PID" || break
            sleep 1
            eh_w=$((eh_w + 1))
        done
    fi
}

# Pure-POSIX check whether sector 0 of `<path>` is a factory Stock `3.0.35` `TOOB`
# (magic "TOOB", 1..=22 entries, every entry strictly within Stock sectors `1..=7,788`).
sector0_is_factory_stock_toob() {
    s0_file="$1"
    s0_hex=$(dd if="$s0_file" bs=512 count=1 2>/dev/null | od -v -An -tx1 | tr -d ' \t\r\n' | tr 'A-F' 'a-f')
    [ "${#s0_hex}" -eq 1024 ] || return 1
    printf '%s\n' "$s0_hex" | awk '
        function hex2(s,   i, v) {
            v = 0
            for (i = 1; i <= length(s); i++) {
                v = v * 16 + (index("0123456789abcdef", substr(s, i, 1)) - 1)
            }
            return v
        }
        function u32le(str, byte_off,   p) {
            p = byte_off * 2 + 1
            return hex2(substr(str, p + 6, 2) substr(str, p + 4, 2) substr(str, p + 2, 2) substr(str, p, 2))
        }
        {
            if (substr($0, 1, 8) != "544f4f42") exit 1
            cnt = u32le($0, 4)
            if (cnt < 1 || cnt > 22) exit 1
            has_k = 0
            for (i = 0; i < cnt; i++) {
                off = 64 + i * 20
                kind = u32le($0, off)
                esz  = u32le($0, off + 4)
                st   = u32le($0, off + 12)
                nsec = u32le($0, off + 16)
                if (esz != 20 || st < 1 || nsec == 0 || (st + nsec) > 7789) exit 1
                if (kind == 0) has_k = 1
            }
            exit(has_k ? 0 : 1)
        }
    '
}

# Direct Bone-Stock 74.00.324A -> Pure-Stock-3.0.35 Stage 2 entry (`#37 + #38`):
# Snapshots THIS car's Stock 3.0.35 sectors 0..=7,783 strictly in RAM (`$WORK_DIR`, ZERO USB
# writes, ZERO car flash writes, ZERO Linux 7 hop!), copies verified `oc_kexec_jump.ko` +
# `stage2-overlay` into RAM, and executes ONE direct `mzd-carrier kexec-stock --via-kexec-module`
# jump straight into Stock 3.0.35 PID-1 `/mzd-boot`!
stage_direct_stage2_handoff_and_kexec() {
    s2_mode="$1"
    if [ ! -x "$WORK_DIR/mzd-carrier" ] || [ -L "$WORK_DIR/mzd-carrier" ]; then
        log_msg "OEM_STAGE2_DIRECT_ABORT: missing_carrier"
        return 1
    fi
    if [ "$TWO_STAGE_DIRECT_READY" -ne 1 ]; then
        log_msg "OEM_STAGE2_DIRECT_ABORT: two_stage_payloads_not_ready"
        return 1
    fi
    if [ -z "$FFX00_DEV" ] || [ ! -e "$FFX00_DEV" ]; then
        log_msg "OEM_STAGE2_DIRECT_ABORT: missing_ffx00_dev"
        return 1
    fi

    s2_stock_ram="${WORK_DIR}/stage2-stock-ffx00.ram.bin"
    s2_ko_ram="${WORK_DIR}/stage2-oc_kexec_jump.ko"
    s2_ov_ram="${WORK_DIR}/stage2-overlay.bin"
    rm -f "$s2_stock_ram" "$s2_ko_ram" "$s2_ov_ram" 2>/dev/null || true

    if ! dd if="$FFX00_DEV" of="$s2_stock_ram" bs=512 count=7784 2>/dev/null; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: read_ffx00_stock_failed"
        return 1
    fi
    s2_sz=$(file_size_bytes "$s2_stock_ram")
    case "$s2_sz" in
        ""|*[!0-9]*) s2_sz=0 ;;
    esac
    if [ "$USE_ROOT" -eq 0 ] && [ "$s2_sz" -ne 3985408 ]; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: truncated_ffx00_snapshot=${s2_sz}"
        return 1
    elif [ "$s2_sz" -lt 512 ]; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: truncated_ffx00_snapshot=${s2_sz}"
        return 1
    fi

    if ! sector0_is_factory_stock_toob "$s2_stock_ram"; then
        s2_s0=""
        s2_rec="${USB_DIR}/MZD_RECOVERY"
        if [ -f "${s2_rec}/ffx00-sector0.bin" ] && [ ! -L "${s2_rec}/ffx00-sector0.bin" ] \
            && [ "$(file_size_bytes "${s2_rec}/ffx00-sector0.bin")" = "512" ] \
            && sector0_is_factory_stock_toob "${s2_rec}/ffx00-sector0.bin"; then
            s2_s0="${s2_rec}/ffx00-sector0.bin"
        fi
        if [ -z "$s2_s0" ] && extract_mzf1_factory_sector0 "$BOOT1_DEV" "$WORK_DIR/stage2-mzf1-s0.bin" \
            && sector0_is_factory_stock_toob "$WORK_DIR/stage2-mzf1-s0.bin"; then
            s2_s0="$WORK_DIR/stage2-mzf1-s0.bin"
            log_msg "OEM_FACTORY_BACKUP: recovered_from_mzf1"
        fi
        if [ -z "$s2_s0" ] && [ -f "${USB_DIR}/factory-sector0.bin" ] && [ ! -L "${USB_DIR}/factory-sector0.bin" ] \
            && [ "$(file_size_bytes "${USB_DIR}/factory-sector0.bin")" = "512" ] \
            && sector0_is_factory_stock_toob "${USB_DIR}/factory-sector0.bin"; then
            s2_s0="${USB_DIR}/factory-sector0.bin"
        fi
        if [ -z "$s2_s0" ]; then
            rm -f "$s2_stock_ram" 2>/dev/null || true
            log_msg "OEM_STAGE2_DIRECT_ABORT: missing_factory_sector0_for_non_stock_ffx00"
            return 1
        fi
        if ! dd if="$s2_s0" of="$s2_stock_ram" bs=512 count=1 conv=notrunc 2>/dev/null; then
            rm -f "$s2_stock_ram" 2>/dev/null || true
            log_msg "OEM_STAGE2_DIRECT_ABORT: splice_factory_sector0_failed"
            return 1
        fi
    else
        log_msg "OEM_STOCK_SNAPSHOT: captured_ram_ro_0_7783"
    fi

    if ! sector0_is_factory_stock_toob "$s2_stock_ram"; then
        rm -f "$s2_stock_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: invalid_stock_snapshot_toob"
        return 1
    fi

    if ! cp -f "${USB_DIR}/${KEXEC_MODULE_REL}" "$s2_ko_ram" 2>/dev/null \
        || ! cp -f "${USB_DIR}/${STAGE2_OVERLAY_REL}" "$s2_ov_ram" 2>/dev/null; then
        rm -f "$s2_stock_ram" "$s2_ko_ram" "$s2_ov_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: ram_stage_payloads_failed"
        return 1
    fi
    s2_ko_got_sha=$(compute_sha256 "$s2_ko_ram" 2>/dev/null | tr 'A-F' 'a-f' || true)
    if [ "$s2_ko_got_sha" != "$KEXEC_MODULE_SHA256" ]; then
        rm -f "$s2_stock_ram" "$s2_ko_ram" "$s2_ov_ram" 2>/dev/null || true
        log_msg "OEM_STAGE2_DIRECT_ABORT: kexec_module_sha256_mismatch"
        return 1
    fi

    set -- "$WORK_DIR/mzd-carrier" kexec-stock \
        --ffx00-image "$s2_stock_ram" \
        --via-kexec-module "$s2_ko_ram" \
        --stage2-overlay "$s2_ov_ram" \
        --expected-stage2-overlay-sha256 "$STAGE2_OVERLAY_SHA256" \
        --quiesce-mount "$USB_DIR"
    if [ "$s2_mode" = "path-a-uninstall" ]; then
        set -- "$@" --stage2-action path-a-uninstall
        if [ -n "$CLEAN_NAME" ] && [ "$CLEAN_NAME" != "<unnamed>" ]; then
            set -- "$@" --os-name "$CLEAN_NAME"
        fi
    else
        set -- "$@" --initial-screen "$s2_mode"
    fi

    log_msg "OEM_STAGE2_DIRECT_EXEC: mode=${s2_mode} carrier=mzd-carrier"
    flush_usb_log
    [ "$USE_ROOT" -eq 0 ] && sync 2>/dev/null || true
    "$@"
}

execute_oem_choice() {
    case "$CHOICE" in
        cancel|rejected)
            log_msg "OEM_PROMPT_DONE: action=${CHOICE} status=ok writes=0"
            exit 0
            ;;
        try)
            if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR" "$REV_FAIL_CLOSED"; then
                log_msg "OEM_TRY_REFUSED: reverse_engaged"
                report_prompt_error "13" "Cannot start" "Shift out of Reverse and try again."
                exit 13
            fi
            log_msg "OEM_TRY_EXEC: mzd-carrier boot --no-bootloop-track --extra-cmdline mzd_boot.live_usb=1 --boot-dir ${USB_DIR}"
            flush_usb_log
            # Stock 74.00.324A automounts FAT32 USB sticks read-only; remount RW if needed so any stale
            # poisoned `cmu-boot.state` can be cleared automatically before kexec (restored RO on exit).
            # NOTE: Do NOT create `$WORK_DIR/rebooting` here — `mzd-carrier boot` performs an atomic
            # in-kernel kexec on success, whereas latching `rebooting:true` before remount/verify/kexec
            # would permanently lock the Opera overlay if `Try` fails or defers (e.g. rc=13/15).
            if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && mount_has_opt "$USB_DIR" "ro"; then
                if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
                    # shellcheck disable=SC2034 # Shared mount flag restored by mzd-oem-prompt.sh::cleanup_prompt
                    USB_TRY_REMOUNTED=1
                else
                    log_msg "OEM_PROMPT_DONE: action=try status=error reason=usb_remount_rw_failed writes=0"
                    report_prompt_error "15" "Cannot start" "USB drive could not be prepared."
                    exit 15
                fi
            fi
            reset_stale_bootloop_state_if_present "$USB_DIR"
            if "$WORK_DIR/mzd-carrier" boot --boot-dir "$USB_DIR" --quiesce-mount "$USB_DIR" --no-bootloop-track --extra-cmdline "mzd_boot.live_usb=1"; then
                log_msg "OEM_PROMPT_DONE: action=try status=ok writes=0"
                exit 0
            else
                trc=$?
                log_msg "OEM_PROMPT_DONE: action=try status=error rc=${trc} writes=0"
                report_prompt_error "$trc" "Could not start ${OS_LABEL}" "$(describe_carrier_error_message "$trc")"
                exit "$trc"
            fi
            ;;
        resume)
            if [ "$RESUME_MODE" -ne 1 ]; then
                log_msg "OEM_RESUME_ABORT: no_active_journal"
                exit 1
            fi
            if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR" "$REV_FAIL_CLOSED"; then
                log_msg "OEM_RESUME_REFUSED: reverse_engaged"
                exit 13
            fi
            if ! check_battery_voltage "$VOLT_OVERRIDE" "$ROOT_DIR"; then
                log_msg "OEM_RESUME_REFUSED: low_battery_voltage"
                exit 1
            fi
            if [ "$RESUME_OP" = "install" ]; then
                if [ "$TWO_STAGE_DIRECT_READY" -ne 1 ]; then
                    log_msg "OEM_RESUME_ABORT: two_stage_payloads_required"
                    exit 1
                fi
                if stage_direct_stage2_handoff_and_kexec "confirm-install"; then
                    log_msg "OEM_PROMPT_DONE: action=resume op=install mode=stage2-direct status=ok"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=resume op=install mode=stage2-direct status=error rc=${hrc}"
                    report_prompt_error "$hrc" "Action did not finish" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            fi

            if { [ "$USE_ROOT" -eq 0 ] || [ "${MZD_OEM_PID1_HANDOFF:-0}" = "1" ]; } \
                && [ "$TWO_STAGE_DIRECT_READY" -eq 1 ]; then
                if stage_direct_stage2_handoff_and_kexec "path-a-uninstall"; then
                    log_msg "OEM_PROMPT_DONE: action=resume op=uninstall mode=stage2-direct status=ok"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=resume op=uninstall mode=stage2-direct status=error rc=${hrc}"
                    report_prompt_error "$hrc" "Action did not finish" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            fi

            if [ -z "$OPTION_A2_SRC" ]; then
                log_msg "OEM_RESUME_ABORT: missing_option_a2_or_two_stage_payloads"
                exit 1
            fi
            a2_sz=$(file_size_bytes "$OPTION_A2_SRC")
            case "$a2_sz" in
                ""|*[!0-9]*) log_msg "OEM_RESUME_ABORT: unreadable_option_a2"; exit 1 ;;
            esac
            if [ "$a2_sz" -le 0 ] || [ "$a2_sz" -gt 16777216 ]; then
                log_msg "OEM_RESUME_ABORT: invalid_option_a2_size=$a2_sz"
                exit 1
            fi
            cp -f "$OPTION_A2_SRC" "$WORK_DIR/option-a2-ffx00"
            chmod 700 "$WORK_DIR/option-a2-ffx00"

            # Remount RO USB RW so option-a2-ffx00 can advance MZD_RECOVERY/journal.toml & clean up on completion.
            if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && mount_has_opt "$USB_DIR" "ro"; then
                if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
                    # shellcheck disable=SC2034 # Shared mount flag restored by mzd-oem-prompt.sh::cleanup_prompt
                    USB_TRY_REMOUNTED=1
                else
                    log_msg "OEM_RESUME_ABORT: usb_remount_rw_failed"
                    exit 15
                fi
            fi

            set -- "$WORK_DIR/option-a2-ffx00" path-a-uninstall \
                --target "$FFX00_DEV" \
                --mbr-dev "$MBR_DEV" \
                --p1-dev "$P1_DEV" \
                --p1-dir "$P1_DIR" \
                --p3-dir "$P3_DIR" \
                --scratch-dir "$USB_DIR" \
                --os-name "$OS_LABEL" \
                --min-scratch-bytes "$MIN_SCRATCH_BYTES" \
                --progress-file "$WORK_DIR/progress.json"
            if [ -n "$BOOT1_DEV" ] && [ -e "$BOOT1_DEV" ]; then
                set -- "$@" --boot1 "$BOOT1_DEV"
            fi

            if [ "$USE_ROOT" -eq 1 ]; then
                set -- "$@" --allow-regular-file
            else
                FFX_CONFIRM_BYTES=22908928
                if [ -r /sys/block/ffx00/size ]; then
                    _ffx_secs=$(cat /sys/block/ffx00/size 2>/dev/null | tr -d ' \t\r\n')
                    case "$_ffx_secs" in
                        ''|*[!0-9]*) ;;
                        *)
                            if [ "$_ffx_secs" -ge 16384 ] && [ "$_ffx_secs" -le 262144 ]; then
                                FFX_CONFIRM_BYTES=$((_ffx_secs * 512))
                            fi
                            ;;
                    esac
                fi
                set -- "$@" --i-have-human-signoff-and-backup --confirm-device-size "$FFX_CONFIRM_BYTES"
            fi

            if RES_OUT=$("$@" 2>&1); then
                log_msg "$RES_OUT"
                log_msg "OEM_PROMPT_DONE: action=resume op=${RESUME_OP} status=ok"
                if [ -n "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
                    printf '%s\n' "resume_${RESUME_OP}" > "$STAMP_FILE" 2>/dev/null || true
                fi
                do_cmu_reboot
                exit 0
            else
                rrc=$?
                log_msg "$RES_OUT"
                log_msg "OEM_PROMPT_DONE: action=resume op=${RESUME_OP} status=error rc=${rrc}"
                report_prompt_error "$rrc" "Action did not finish" "No changes were applied. Check the USB log and try again."
                exit "$rrc"
            fi
            ;;
        install)
            if is_reverse_engaged "$REV_OVERRIDE" "$ROOT_DIR" "$REV_FAIL_CLOSED"; then
                log_msg "OEM_INSTALL_REFUSED: reverse_engaged"
                report_prompt_error "13" "Cannot continue" "Shift out of Reverse and into Park before continuing."
                exit 13
            fi
            if ! check_battery_voltage "$VOLT_OVERRIDE" "$ROOT_DIR"; then
                log_msg "OEM_INSTALL_REFUSED: low_battery_voltage"
                report_prompt_error "1" "Battery voltage too low" "Start the engine and try again."
                exit 1
            fi
            if [ "$INSTALL_MODE" = "mzd-boot-confirm" ]; then
                # Direct Bone-Stock -> Pure-Stock-3.0.35 Stage 2 entry (`#37 + #38`, 1 kexec,
                # ZERO Linux 7 hop, ZERO USB writes, ZERO car flash writes!).
                if stage_direct_stage2_handoff_and_kexec "confirm-install"; then
                    log_msg "OEM_PROMPT_DONE: action=install mode=stage2-direct status=ok writes=0"
                    exit 0
                else
                    hrc=$?
                    log_msg "OEM_PROMPT_DONE: action=install mode=stage2-direct status=error rc=${hrc} writes=0"
                    report_prompt_error "$hrc" "Could not start installer" "$(describe_carrier_error_message "$hrc")"
                    exit "$hrc"
                fi
            elif [ -n "$BOOTSTRAP_CLI" ] && [ -f "$BOOTSTRAP_CLI" ] && [ ! -L "$BOOTSTRAP_CLI" ]; then
                # Mode-A reversible Live-USB install (zero raw flash writes) + restart into OS.
                set -- "$BOOTSTRAP_CLI" install --upgrade-legacy
                [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
                [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
                if OUT=$(sh "$@" 2>&1); then
                    log_msg "$OUT"
                    set -- "$BOOTSTRAP_CLI" verify
                    [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
                    [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
                    if VOUT=$(sh "$@" 2>&1); then
                        log_msg "$VOUT"
                        log_msg "OEM_PROMPT_DONE: action=install mode=live-usb status=ok"
                        if [ -n "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
                            printf '%s\n' "install" > "$STAMP_FILE" 2>/dev/null || true
                        fi
                        do_cmu_reboot
                        exit 0
                    else
                        vrc=$?
                        log_msg "$VOUT"
                        log_msg "OEM_PROMPT_DONE: action=install mode=live-usb status=verify_failed rc=${vrc}"
                        report_prompt_error "$vrc" "Action did not finish" "Verification failed. Check the USB log and try again."
                        exit "$vrc"
                    fi
                else
                    irc=$?
                    log_msg "$OUT"
                    log_msg "OEM_PROMPT_DONE: action=install mode=live-usb status=error rc=${irc}"
                    report_prompt_error "$irc" "Action did not finish" "No changes were applied. Check the USB log and try again."
                    exit "$irc"
                fi
            else
                log_msg "OEM_INSTALL_ABORT: no_installer_available"
                exit 1
            fi
            ;;
        *)
            log_msg "OEM_PROMPT_ABORT: unexpected_choice=${CHOICE}"
            exit 1
            ;;
    esac
}
