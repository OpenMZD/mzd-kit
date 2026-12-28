#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot Phase 4 — Per-Connection Localhost HTTP Handler for OEM Opera USB Prompt
#
# Sourced by `mzd-oem-prompt.sh` on Stock Mazda Connect Gen-1 Linux 3.0.35 (BusyBox 1.19/1.20).
# Serves `/prompt.js`, `/ping`, and `/choose` strictly over `127.0.0.1` with 32-hex CSRF
# token verification, noglob query parsing, and FMVSS 111 Reverse / motion / battery checks.

http_reply() {
    code="$1"
    status_txt="$2"
    ctype="$3"
    body="$4"
    printf 'HTTP/1.0 %s %s\r\nContent-Type: %s\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n%s' \
        "$code" "$status_txt" "$ctype" "$body" || true
}

run_http_handler() {
    h_work="$1"
    if [ ! -d "$h_work" ] || [ -L "$h_work" ]; then
        http_reply 500 "Internal Server Error" "application/json" '{"ok":false,"error":"bad_work"}'
        return 0
    fi
    if [ ! -f "$h_work/token" ] || [ -L "$h_work/token" ]; then
        http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"no_token"}'
        return 0
    fi
    exp_tok=$(head -n 1 "$h_work/token" 2>/dev/null | tr -d '\r\n' || true)
    case "$exp_tok" in
        *[!0-9a-f]*|"")
            http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"bad_token"}'
            return 0
            ;;
    esac
    if [ "${#exp_tok}" -ne 32 ]; then
        http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"bad_token"}'
        return 0
    fi

    # Read bounded HTTP request line + headers (<= 32 header lines).
    if ! IFS= read -r req_line; then
        return 0
    fi
    req_line=$(trim_cr "$req_line")
    hdr_n=0
    while [ "$hdr_n" -lt 32 ]; do
        IFS= read -r hline || break
        hline=$(trim_cr "$hline")
        [ -z "$hline" ] && break
        hdr_n=$((hdr_n + 1))
    done

    method=$(printf '%s\n' "$req_line" | awk '{print $1}')
    target=$(printf '%s\n' "$req_line" | awk '{print $2}')
    if [ "$method" != "GET" ] || [ -z "$target" ]; then
        http_reply 400 "Bad Request" "application/json" '{"ok":false,"error":"bad_method"}'
        return 0
    fi

    path="${target%%\?*}"
    query=""
    case "$target" in
        *\?*) query="${target#*\?}" ;;
    esac

    # Parse query parameters strictly (t, a, m) with noglob (`set -f`) to prevent expansion.
    q_tok=""
    q_act=""
    q_mov="0"
    old_ifs="$IFS"
    set -f
    IFS='&'
    for kv in $query; do
        case "$kv" in
            t=*) q_tok="${kv#t=}" ;;
            a=*) q_act="${kv#a=}" ;;
            m=*) q_mov="${kv#m=}" ;;
        esac
    done
    IFS="$old_ifs"
    set +f

    if [ "$q_tok" != "$exp_tok" ]; then
        http_reply 403 "Forbidden" "application/json" '{"ok":false,"error":"unauthorized"}'
        return 0
    fi

    case "$path" in
        /prompt.js)
            if [ ! -f "$h_work/prompt.cfg.json" ] || [ -L "$h_work/prompt.cfg.json" ] \
                || [ ! -f "$h_work/mzd-oem-prompt.js" ] || [ -L "$h_work/mzd-oem-prompt.js" ]; then
                http_reply 500 "Internal Server Error" "application/json" '{"ok":false,"error":"missing_js"}'
                return 0
            fi
            : > "$h_work/js_fetched" 2>/dev/null || true
            printf 'HTTP/1.0 200 OK\r\nContent-Type: application/javascript\r\nAccess-Control-Allow-Origin: *\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n' || true
            printf 'window.__mzdBootPromptCfg = ' || true
            tr -d '\r\n' < "$h_work/prompt.cfg.json" || true
            printf ';\n' || true
            cat "$h_work/mzd-oem-prompt.js" || true
            ;;
        /ping)
            alive="true"
            rebooting="false"
            if [ -f "$h_work/rebooting" ]; then
                rebooting="true"
            elif [ -f "$h_work/closed" ]; then
                alive="false"
            elif [ -f "$h_work/usb_dir" ] && [ ! -L "$h_work/usb_dir" ]; then
                u_dir=$(head -n 1 "$h_work/usb_dir" 2>/dev/null || true)
                if [ -z "$u_dir" ] || [ ! -d "$u_dir" ]; then
                    alive="false"
                elif [ ! -f "$h_work/choice" ]; then
                    if [ ! -f "$u_dir/cmu-boot.toml" ] && [ ! -f "$u_dir/MZD_RECOVERY/journal.toml" ]; then
                        alive="false"
                    fi
                fi
            fi
            prog_frag=""
            if [ -f "$h_work/progress.json" ] && [ ! -L "$h_work/progress.json" ]; then
                p_line=$(head -n 1 "$h_work/progress.json" 2>/dev/null | tr -d '\r\n' || true)
                case "$p_line" in
                    \{*\}) prog_frag=",\"progress\":${p_line}" ;;
                esac
            fi
            err_frag=""
            if [ -f "$h_work/error.json" ] && [ ! -L "$h_work/error.json" ]; then
                e_line=$(head -n 1 "$h_work/error.json" 2>/dev/null | tr -d '\r\n' || true)
                case "$e_line" in
                    \{*\})
                        err_frag=",\"status\":\"error\",\"error\":${e_line}"
                        : > "$h_work/error_ack" 2>/dev/null || true
                        ;;
                esac
            fi
            http_reply 200 "OK" "application/json" "{\"ok\":true,\"alive\":${alive},\"rebooting\":${rebooting}${prog_frag}${err_frag}}"
            ;;
        /choose)
            case "$q_mov" in
                0|1) ;;
                *)
                    http_reply 400 "Bad Request" "application/json" '{"ok":false,"error":"bad_motion"}'
                    return 0
                    ;;
            esac
            h_root="/"
            h_rev=""
            h_volt=""
            h_rev_fc="1"
            if [ -f "$h_work/ctx.env" ] && [ ! -L "$h_work/ctx.env" ]; then
                while IFS= read -r cl || [ -n "$cl" ]; do
                    case "$cl" in
                        ROOT=*) h_root="${cl#ROOT=}" ;;
                        REV=*) h_rev="${cl#REV=}" ;;
                        VOLT=*) h_volt="${cl#VOLT=}" ;;
                        REV_FAIL_CLOSED=*) h_rev_fc="${cl#REV_FAIL_CLOSED=}" ;;
                    esac
                done < "$h_work/ctx.env"
            fi
            case "$q_act" in
                cancel)
                    http_reply 200 "OK" "application/json" '{"ok":true,"choice":"cancel"}'
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "cancel" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
                    fi
                    ;;
                try)
                    if [ "$q_mov" != "0" ]; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Vehicle must be parked","message":"Stop the car and shift into Park before starting."}'
                        return 0
                    fi
                    if is_reverse_engaged "$h_rev" "$h_root" "$h_rev_fc"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Cannot start","message":"Shift out of Reverse and try again."}'
                        return 0
                    fi
                    http_reply 200 "OK" "application/json" '{"ok":true,"choice":"try"}'
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "try" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
                    fi
                    ;;
                install|resume)
                    if [ "$q_mov" != "0" ]; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Vehicle must be parked","message":"Stop the car and shift into Park before continuing."}'
                        return 0
                    fi
                    if is_reverse_engaged "$h_rev" "$h_root" "$h_rev_fc"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Cannot continue","message":"Shift out of Reverse and into Park before continuing."}'
                        return 0
                    fi
                    if ! check_battery_voltage "$h_volt" "$h_root"; then
                        http_reply 200 "OK" "application/json" \
                            '{"ok":false,"title":"Battery voltage too low","message":"Start the engine and try again."}'
                        return 0
                    fi
                    http_reply 200 "OK" "application/json" "{\"ok\":true,\"choice\":\"${q_act}\"}"
                    if (set -C; : > "$h_work/choice.lock") 2>/dev/null; then
                        printf '%s\n' "$q_act" > "$h_work/choice.tmp" && mv "$h_work/choice.tmp" "$h_work/choice" 2>/dev/null || true
                    fi
                    ;;
                *)
                    http_reply 400 "Bad Request" "application/json" '{"ok":false,"error":"bad_action"}'
                    ;;
            esac
            ;;
        *)
            http_reply 404 "Not Found" "application/json" '{"ok":false,"error":"not_found"}'
            ;;
    esac
    return 0
}
