#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot Phase 4 — Bundle Manifest, Recovery Journal & Two-Stage Payload Discovery
#
# Sourced by `mzd-oem-prompt.sh` on Stock Mazda Connect Gen-1 Linux 3.0.35 (BusyBox 1.19/1.20).
# Handles TOML string parsing, label sanitization, `MZD_RECOVERY/journal.toml` detection,
# `mzd-carrier verify`, Two-Stage payload discovery, and `INSTALL_MODE` selection.

parse_toml_string_from_file() {
    src_file="$1"
    key="$2"
    awk -v k="$key" '
        /^[[:space:]]*\[/ { exit }
        /^[[:space:]]*#/ { next }
        {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            if (index(line, k) != 1) next
            rest = substr(line, length(k) + 1)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "=") next
            rest = substr(rest, 2)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "\"") next
            rest = substr(rest, 2)
            q = index(rest, "\"")
            if (q <= 0) next
            val = substr(rest, 1, q - 1)
            print val
            exit
        }
    ' "$src_file" 2>/dev/null || true
}

parse_toml_section_string_from_file() {
    src_file="$1"
    sec="$2"
    key="$3"
    awk -v target_sec="$sec" -v k="$key" '
        BEGIN { in_sec = 0 }
        /^[[:space:]]*#/ { next }
        /^[[:space:]]*\[/ {
            s = $0
            sub(/^[[:space:]]*\[[[:space:]]*/, "", s)
            sub(/[[:space:]]*\][[:space:]]*(#.*)?$/, "", s)
            in_sec = (s == target_sec) ? 1 : 0
            next
        }
        in_sec {
            line = $0
            sub(/^[[:space:]]+/, "", line)
            if (index(line, k) != 1) next
            rest = substr(line, length(k) + 1)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "=") next
            rest = substr(rest, 2)
            sub(/^[[:space:]]*/, "", rest)
            if (substr(rest, 1, 1) != "\"") next
            rest = substr(rest, 2)
            q = index(rest, "\"")
            if (q <= 0) next
            val = substr(rest, 1, q - 1)
            print val
            exit
        }
    ' "$src_file" 2>/dev/null || true
}

sanitize_label_part() {
    raw="$1"
    max_len="$2"
    printf '%s' "$raw" | awk -v maxn="$max_len" '
        {
            gsub(/^[[:space:]]+|[[:space:]]+$/, "")
            out = ""
            n = length($0)
            for (i = 1; i <= n; i++) {
                c = substr($0, i, 1)
                if (c ~ /[ -~]/ && c != "\"" && c != sprintf("%c", 39) && c != "\\" && c != "`" && c != "$" && c != ";" && c != "|" && c != "&") {
                    out = out c
                    if (length(out) >= maxn) break
                }
            }
            print out
            exit
        }
    '
}

validate_rel_usb_file() {
    vruf_rel="$1"
    case "$vruf_rel" in
        ""|/*|*/|*..*|*\\*) return 1 ;;
    esac
    [ -f "${USB_DIR}/${vruf_rel}" ] && [ ! -L "${USB_DIR}/${vruf_rel}" ]
}

detect_two_stage_direct_payloads() {
    TWO_STAGE_DIRECT_READY=0
    KEXEC_MODULE_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "kexec_module")
    KEXEC_MODULE_SHA256=""
    cand_km_sha=$(parse_toml_section_string_from_file "$MANIFEST_FILE" "sha256" "kexec_module" | tr 'A-F' 'a-f')
    case "$cand_km_sha" in
        *[!0-9a-f]*|"") ;;
        *) [ "${#cand_km_sha}" -eq 64 ] && KEXEC_MODULE_SHA256="$cand_km_sha" ;;
    esac
    STAGE1_BIN_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "stage1_bin")
    STAGE2_OVERLAY_REL=$(parse_toml_string_from_file "$MANIFEST_FILE" "stage2_overlay")
    STAGE2_OVERLAY_SHA256=""
    cand_s2_sha=$(parse_toml_section_string_from_file "$MANIFEST_FILE" "sha256" "stage2_overlay" | tr 'A-F' 'a-f')
    case "$cand_s2_sha" in
        *[!0-9a-f]*|"") ;;
        *) [ "${#cand_s2_sha}" -eq 64 ] && STAGE2_OVERLAY_SHA256="$cand_s2_sha" ;;
    esac
    if [ -x "$WORK_DIR/mzd-carrier" ] && [ ! -L "$WORK_DIR/mzd-carrier" ] \
        && validate_rel_usb_file "$KEXEC_MODULE_REL" \
        && [ "${#KEXEC_MODULE_SHA256}" -eq 64 ] \
        && validate_rel_usb_file "$STAGE1_BIN_REL" \
        && validate_rel_usb_file "$STAGE2_OVERLAY_REL" \
        && [ "${#STAGE2_OVERLAY_SHA256}" -eq 64 ]; then
        TWO_STAGE_DIRECT_READY=1
    fi
}

# shellcheck disable=SC2034 # Shared bundle/mode state consumed by mzd-oem-prompt-{opera,actions}.sh
detect_recovery_and_verify_bundle() {
    # Locate optional static ARMv7 musl `option-a2-ffx00` for scratch-only uninstall recovery.
    OPTION_A2_SRC=""
    if [ -f "${USB_DIR}/option-a2-ffx00" ] && [ ! -L "${USB_DIR}/option-a2-ffx00" ]; then
        OPTION_A2_SRC="${USB_DIR}/option-a2-ffx00"
    elif [ -f "${USB_DIR}/boot/option-a2-ffx00" ] && [ ! -L "${USB_DIR}/boot/option-a2-ffx00" ]; then
        OPTION_A2_SRC="${USB_DIR}/boot/option-a2-ffx00"
    fi

    RESUME_MODE=0
    RESUME_OP=""
    RESUME_STAGE=""
    JOURNAL_FILE="${USB_DIR}/MZD_RECOVERY/journal.toml"
    if [ -f "$JOURNAL_FILE" ] && [ ! -L "$JOURNAL_FILE" ]; then
        J_SZ=$(file_size_bytes "$JOURNAL_FILE")
        case "$J_SZ" in
            ""|*[!0-9]*) J_SZ=0 ;;
        esac
        if [ "$J_SZ" -gt 0 ] && [ "$J_SZ" -le 16384 ]; then
            J_OP=$(parse_toml_string_from_file "$JOURNAL_FILE" "operation")
            J_STAGE=$(parse_toml_string_from_file "$JOURNAL_FILE" "stage")
            J_OS=$(parse_toml_string_from_file "$JOURNAL_FILE" "os_name")
            case "$J_OP:$J_STAGE" in
                install:install_backup_p1_started|install:install_backup_p1_verified|install:install_mbr_patched|install:install_p1_restored_verified|install:install_p3_populated|install:install_mzd_boot_flashed|uninstall:uninstall_backup_p1_started|uninstall:uninstall_backup_p1_verified|uninstall:uninstall_sector0_restored|uninstall:uninstall_ffx_tail_cleared|uninstall:uninstall_mbr_restored|uninstall:uninstall_p1_restored_verified|uninstall:uninstall_boot1_scrubbed)
                    RESUME_MODE=1
                    RESUME_OP="$J_OP"
                    RESUME_STAGE="$J_STAGE"
                    CLEAN_NAME=$(sanitize_label_part "$J_OS" 48)
                    [ -n "$CLEAN_NAME" ] || CLEAN_NAME="<unnamed>"
                    CLEAN_VER=""
                    OS_LABEL="$CLEAN_NAME"
                    log_msg "OEM_RECOVERY_DETECTED: op=${RESUME_OP} stage=${RESUME_STAGE} os=${OS_LABEL}"
                    ;;
            esac
        fi
    fi

    MANIFEST_FILE="${USB_DIR}/cmu-boot.toml"
    KEXEC_MODULE_REL=""
    KEXEC_MODULE_SHA256=""
    STAGE1_BIN_REL=""
    STAGE2_OVERLAY_REL=""
    STAGE2_OVERLAY_SHA256=""
    TWO_STAGE_DIRECT_READY=0
    CLEAN_NAME="${CLEAN_NAME:-}"
    CLEAN_VER="${CLEAN_VER:-}"

    if [ "$RESUME_MODE" -eq 0 ] || [ "$RESUME_OP" = "install" ]; then
        if [ ! -f "$MANIFEST_FILE" ] || [ -L "$MANIFEST_FILE" ]; then
            log_msg "OEM_PROMPT_ABORT: missing_manifest"
            exit 1
        fi
        MAN_SZ=$(file_size_bytes "$MANIFEST_FILE")
        case "$MAN_SZ" in
            ""|*[!0-9]*) log_msg "OEM_PROMPT_ABORT: unreadable_manifest"; exit 1 ;;
        esac
        if [ "$MAN_SZ" -le 0 ] || [ "$MAN_SZ" -gt 65536 ]; then
            log_msg "OEM_PROMPT_ABORT: invalid_manifest_size=$MAN_SZ"
            exit 1
        fi

        CARRIER_SRC=""
        if [ -f "${USB_DIR}/mzd-carrier" ] && [ ! -L "${USB_DIR}/mzd-carrier" ]; then
            CARRIER_SRC="${USB_DIR}/mzd-carrier"
        elif [ -f "${USB_DIR}/greenlight-boot" ] && [ ! -L "${USB_DIR}/greenlight-boot" ]; then
            CARRIER_SRC="${USB_DIR}/greenlight-boot"
        else
            log_msg "OEM_PROMPT_ABORT: missing_carrier"
            exit 1
        fi
        CAR_SZ=$(file_size_bytes "$CARRIER_SRC")
        case "$CAR_SZ" in
            ""|*[!0-9]*) log_msg "OEM_PROMPT_ABORT: unreadable_carrier"; exit 1 ;;
        esac
        if [ "$CAR_SZ" -le 0 ] || [ "$CAR_SZ" -gt 8388608 ]; then
            log_msg "OEM_PROMPT_ABORT: invalid_carrier_size=$CAR_SZ"
            exit 1
        fi

        cp -f "$CARRIER_SRC" "$WORK_DIR/mzd-carrier"
        chmod 700 "$WORK_DIR/mzd-carrier"

        if ! VERIFY_OUT=$("$WORK_DIR/mzd-carrier" verify --boot-dir "$USB_DIR" 2>&1); then
            log_msg "OEM_PROMPT_ABORT: bundle_verify_failed"
            log_msg "$VERIFY_OUT"
            exit 1
        fi
        log_msg "OEM_BUNDLE_VERIFY: PASS"

        RAW_NAME=$(parse_toml_string_from_file "$MANIFEST_FILE" "name")
        RAW_VER=$(parse_toml_string_from_file "$MANIFEST_FILE" "version")
        CLEAN_NAME=$(sanitize_label_part "$RAW_NAME" 32)
        CLEAN_VER=$(sanitize_label_part "$RAW_VER" 24)
        [ -n "$CLEAN_NAME" ] || CLEAN_NAME="<unnamed>"
        if [ -n "$CLEAN_VER" ]; then
            case "$CLEAN_NAME" in
                *"$CLEAN_VER"*) OS_LABEL="$CLEAN_NAME" ;;
                *) OS_LABEL="${CLEAN_NAME} ${CLEAN_VER}" ;;
            esac
        else
            OS_LABEL="$CLEAN_NAME"
        fi

        detect_two_stage_direct_payloads
        log_msg "OEM_BUNDLE_LABEL: ${OS_LABEL}"
    elif [ "$RESUME_MODE" -eq 1 ] && [ "$RESUME_OP" = "uninstall" ]; then
        # P1-3: When resuming an interrupted Option 2A uninstall from an OS USB stick that carries
        # `cmu-boot.toml` + `mzd-carrier`, verify and stage `$WORK_DIR/mzd-carrier` so live Stock
        # 74.00.324A routes uninstall resume through Stock 3.0.35 PID-1 Flash-Helper (avoiding live
        # `gracenote_server` EBUSY / `sm.conf:234 reset_board="yes"`). Scratch-only sticks skip cleanly.
        if [ -f "$MANIFEST_FILE" ] && [ ! -L "$MANIFEST_FILE" ]; then
            CARRIER_SRC=""
            if [ -f "${USB_DIR}/mzd-carrier" ] && [ ! -L "${USB_DIR}/mzd-carrier" ]; then
                CARRIER_SRC="${USB_DIR}/mzd-carrier"
            elif [ -f "${USB_DIR}/greenlight-boot" ] && [ ! -L "${USB_DIR}/greenlight-boot" ]; then
                CARRIER_SRC="${USB_DIR}/greenlight-boot"
            fi
            if [ -n "$CARRIER_SRC" ]; then
                CAR_SZ=$(file_size_bytes "$CARRIER_SRC")
                case "$CAR_SZ" in
                    ""|*[!0-9]*) ;;
                    *)
                        if [ "$CAR_SZ" -gt 0 ] && [ "$CAR_SZ" -le 8388608 ]; then
                            cp -f "$CARRIER_SRC" "$WORK_DIR/mzd-carrier"
                            chmod 700 "$WORK_DIR/mzd-carrier"
                            if VERIFY_OUT=$("$WORK_DIR/mzd-carrier" verify --boot-dir "$USB_DIR" 2>&1); then
                                log_msg "OEM_RESUME_CARRIER_VERIFY: PASS"
                                detect_two_stage_direct_payloads
                            else
                                log_msg "OEM_RESUME_CARRIER_VERIFY: SKIP ($VERIFY_OUT)"
                                rm -f "$WORK_DIR/mzd-carrier" 2>/dev/null || true
                            fi
                        fi
                        ;;
                esac
            fi
        fi
    fi

    INSTALL_MODE="none"
    ALLOW_INSTALL_JS="false"
    if [ "$RESUME_MODE" -eq 1 ]; then
        if [ "$RESUME_OP" = "install" ]; then
            if [ "$TWO_STAGE_DIRECT_READY" -ne 1 ] || [ -z "$FFX00_DEV" ] || [ ! -e "$FFX00_DEV" ]; then
                log_msg "OEM_RESUME_ABORT: two_stage_payloads_required"
                exit 1
            fi
        else
            if { [ -z "$OPTION_A2_SRC" ] && [ "$TWO_STAGE_DIRECT_READY" -ne 1 ]; } \
                || [ -z "$FFX00_DEV" ] || [ ! -e "$FFX00_DEV" ] \
                || [ -z "$MBR_DEV" ] || [ ! -e "$MBR_DEV" ] || [ -z "$P1_DIR" ] || [ -z "$P3_DIR" ]; then
                log_msg "OEM_RESUME_ABORT: missing_option_a2_or_devices"
                exit 1
            fi
        fi
        INSTALL_MODE="resume"
        ALLOW_INSTALL_JS="true"
    elif [ -x "$WORK_DIR/mzd-carrier" ] && [ "$TWO_STAGE_DIRECT_READY" -eq 1 ]; then
        # Reboot straight into Pure-Stock-3.0.35 Stage 2 `mzd-boot` (`stage2-direct`, 1 kexec,
        # ZERO Linux 7 hop, ZERO USB writes, ZERO car flash writes on Stock Mazda Connect!).
        INSTALL_MODE="mzd-boot-confirm"
        ALLOW_INSTALL_JS="true"
    elif [ -n "$BOOTSTRAP_CLI" ] && [ -f "$BOOTSTRAP_CLI" ] && [ ! -L "$BOOTSTRAP_CLI" ]; then
        INSTALL_MODE="live-usb"
        ALLOW_INSTALL_JS="true"
    fi
}
