#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot Phase 4 — Opera Dialog3Ctrl Session Delivery & Localhost tcpsvd Lifecycle
#
# Sourced by `mzd-oem-prompt.sh` on Stock Mazda Connect Gen-1 Linux 3.0.35 (BusyBox 1.19/1.20).
# Generates per-session 32-hex CSRF token, writes `prompt.cfg.json`, starts localhost-only
# `tcpsvd`, retries `com.jci.opera_IHU_PRIMARY.Navigate` through cold boot, and waits for choice.

gen_token32() {
    if [ -r /proc/sys/kernel/random/uuid ]; then
        awk '{ gsub(/-/, ""); gsub(/\r/, ""); print tolower(substr($0, 1, 32)); exit }' /proc/sys/kernel/random/uuid 2>/dev/null
        return 0
    fi
    if command -v openssl >/dev/null 2>&1; then
        openssl rand -hex 16 2>/dev/null | tr -d '\r\n'
        return 0
    fi
    if [ -r /dev/urandom ]; then
        od -An -tx1 -N 16 /dev/urandom 2>/dev/null | tr -d ' \t\r\n' | awk '{print tolower(substr($0, 1, 32))}'
        return 0
    fi
    return 1
}

is_usb_present() {
    [ -d "$USB_DIR" ] || return 1
    if [ "$RESUME_MODE" -eq 0 ]; then
        [ -f "$MANIFEST_FILE" ] || return 1
    else
        [ -f "$JOURNAL_FILE" ] || return 1
    fi
    return 0
}

prepare_prompt_session_and_wait() {
    TOKEN=$(gen_token32) || { log_msg "OEM_PROMPT_ABORT: token_gen_failed"; exit 1; }
    if [ "${#TOKEN}" -ne 32 ]; then
        log_msg "OEM_PROMPT_ABORT: invalid_token_len"
        exit 1
    fi
    printf '%s\n' "$TOKEN" > "$WORK_DIR/token"
    printf '%s\n' "$USB_DIR" > "$WORK_DIR/usb_dir"
    cat > "$WORK_DIR/ctx.env" << EOF
ROOT=${ROOT_DIR}
REV=${REV_OVERRIDE}
VOLT=${VOLT_OVERRIDE}
REV_FAIL_CLOSED=${REV_FAIL_CLOSED}
EOF

    if [ ! -f "$PROMPT_JS" ] || [ -L "$PROMPT_JS" ]; then
        log_msg "OEM_PROMPT_ABORT: missing_prompt_js"
        exit 1
    fi
    if [ "$PROMPT_JS" != "$WORK_DIR/mzd-oem-prompt.js" ]; then
        cp -f "$PROMPT_JS" "$WORK_DIR/mzd-oem-prompt.js"
    fi

    OS_LABEL_JSON=$(json_escape "$OS_LABEL")
    if [ "$RESUME_MODE" -eq 1 ]; then
        RESUME_STAGE_JSON=$(json_escape "$RESUME_STAGE")
        printf '{"token":"%s","port":%s,"osName":"%s","allowInstall":true,"mode":"resume","resumeOp":"%s","resumeStage":"%s","installMode":"resume"}\n' \
            "$TOKEN" "$PORT" "$OS_LABEL_JSON" "$RESUME_OP" "$RESUME_STAGE_JSON" > "$WORK_DIR/prompt.cfg.json"
    else
        printf '{"token":"%s","port":%s,"osName":"%s","allowInstall":%s,"mode":"usb","installMode":"%s"}\n' \
            "$TOKEN" "$PORT" "$OS_LABEL_JSON" "$ALLOW_INSTALL_JS" "$INSTALL_MODE" > "$WORK_DIR/prompt.cfg.json"
    fi

    CHOICE=""
    if [ "$USE_ROOT" -eq 1 ] && [ -n "$MOCK_CHOICE" ]; then
        # Offline deterministic harness: exercise the EXACT real HTTP handler with a valid token!
        req_resp=$(printf 'GET /choose?t=%s&a=%s&m=%s HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n' \
            "$TOKEN" "$MOCK_CHOICE" "$MOCK_MOVING" | sh "$SELF_SCRIPT" --http-handler-only "$WORK_DIR")
        log_msg "OEM_HTTP_RESPONSE: $(printf '%s' "$req_resp" | tail -n 1)"
        if [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; then
            CHOICE=$(head -n 1 "$WORK_DIR/choice" 2>/dev/null | tr -d '\r\n' || true)
        else
            CHOICE="rejected"
        fi
        log_msg "OEM_PROMPT_CHOICE: ${CHOICE}"
        return 0
    fi

    # Wait bounded time for Opera DBus socket (real CMU may still be finishing GUI startup).
    waited=0
    while [ ! -e "$DBUS_SOCKET" ] && [ "$waited" -lt "$OPERA_WAIT_S" ]; do
        if ! is_usb_present; then
            log_msg "OEM_PROMPT_CLOSED: usb_unplugged_before_dbus"
            exit 0
        fi
        sleep 1
        waited=$((waited + 1))
    done
    if [ ! -e "$DBUS_SOCKET" ]; then
        log_msg "OEM_PROMPT_ABORT: opera_dbus_socket_unavailable"
        exit 0
    fi
    if [ -z "$DBUS_SEND_BIN" ] || [ ! -x "$DBUS_SEND_BIN" ] || [ -L "$DBUS_SEND_BIN" ]; then
        log_msg "OEM_PROMPT_ABORT: dbus_send_unavailable"
        exit 0
    fi

    # Start bounded localhost-only BusyBox tcpsvd callback server (never binds 0.0.0.0).
    # Redirect stdout/stderr to a private regular file inside $WORK_DIR (never >/dev/null 2>&1 &)
    # so Stock BusyBox 1.19 never crashes on stdout and any bind/handler errors stay inspectable.
    TCPSVD_LOG="$WORK_DIR/tcpsvd.log"
    if [ "$TCPSVD_IS_BB" -eq 1 ] && [ -x "$TCPSVD_BIN" ]; then
        "$TCPSVD_BIN" tcpsvd -E -c 4 127.0.0.1 "$PORT" \
            /bin/sh "$SELF_SCRIPT" --http-handler-only "$WORK_DIR" </dev/null >>"$TCPSVD_LOG" 2>&1 &
        TCPSVD_PID=$!
    elif [ -n "$TCPSVD_BIN" ] && [ -x "$TCPSVD_BIN" ]; then
        "$TCPSVD_BIN" -E -c 4 127.0.0.1 "$PORT" \
            /bin/sh "$SELF_SCRIPT" --http-handler-only "$WORK_DIR" </dev/null >>"$TCPSVD_LOG" 2>&1 &
        TCPSVD_PID=$!
    else
        log_msg "OEM_PROMPT_ABORT: tcpsvd_unavailable"
        exit 0
    fi

    # Wait briefly for tcpsvd startup/bind and fail closed before dbus-send if it died/zombied.
    port_hex=$(printf '%04X' "$PORT")
    bind_tries=0
    while [ "$bind_tries" -lt 20 ]; do
        if ! pid_alive "$TCPSVD_PID"; then
            wait "$TCPSVD_PID" 2>/dev/null || true
            log_msg "OEM_PROMPT_ABORT: tcpsvd_failed_to_bind"
            TCPSVD_PID=""
            exit 0
        fi
        if [ "$USE_ROOT" -eq 0 ] && [ -r /proc/net/tcp ]; then
            if awk -v want="0100007F:${port_hex}" '$2 == want && $4 == "0A" { found = 1; exit } END { exit(found ? 0 : 1) }' /proc/net/tcp 2>/dev/null; then
                break
            fi
        elif [ "$bind_tries" -ge 1 ]; then
            break
        fi
        if command -v usleep >/dev/null 2>&1; then
            usleep 100000 2>/dev/null || sleep 1
        else
            sleep 0.1 2>/dev/null || sleep 1
        fi
        bind_tries=$((bind_tries + 1))
    done
    if ! pid_alive "$TCPSVD_PID"; then
        wait "$TCPSVD_PID" 2>/dev/null || true
        log_msg "OEM_PROMPT_ABORT: tcpsvd_failed_to_bind"
        TCPSVD_PID=""
        exit 0
    fi

    # Cold-boot race guard: at t~12-15 s, /tmp/dbus_hmi_socket may already exist BEFORE Opera
    # finishes registering com.jci.OPERA_IHU_PRIMARY on DBus (t~20-35 s) or loading index.html.
    # Retry Navigate up to OPERA_WAIT_S seconds (and verify /prompt.js fetch on live CMU),
    # aborting immediately if USB is unplugged or tcpsvd dies.
    JS_NAV="javascript:void(setTimeout(function(){var old=document.getElementById('mzd-boot-oem-prompt');if(old&&old.parentNode)old.parentNode.removeChild(old);var s=document.createElement('script');s.id='mzd-boot-oem-prompt';s.src='http://127.0.0.1:${PORT}/prompt.js?t=${TOKEN}';(document.head||document.body).appendChild(s);},0))"
    nav_ok=0
    nav_dbus_ok=0
    nav_elapsed=0
    nav_attempt=0
    while :; do
        if ! is_usb_present; then
            log_msg "OEM_PROMPT_CLOSED: usb_unplugged_before_navigate"
            exit 0
        fi
        if ! pid_alive "$TCPSVD_PID"; then
            wait "$TCPSVD_PID" 2>/dev/null || true
            log_msg "OEM_PROMPT_ABORT: tcpsvd_exited_before_navigate"
            TCPSVD_PID=""
            exit 0
        fi
        nav_attempt=$((nav_attempt + 1))
        if "$DBUS_SEND_BIN" --address="unix:path=${DBUS_SOCKET}" --type=method_call \
            --print-reply --reply-timeout=3000 --dest=com.jci.OPERA_IHU_PRIMARY \
            /com/jci/OPERA_IHU_PRIMARY com.jci.opera_IHU_PRIMARY.Navigate \
            "string:${JS_NAV}" >/dev/null 2>&1; then
            nav_dbus_ok=1
            if [ "$OPERA_FETCH_WAIT_S" -le 0 ]; then
                nav_ok=1
                break
            fi
            fetch_w=0
            while [ "$fetch_w" -lt "$OPERA_FETCH_WAIT_S" ]; do
                if { [ -f "$WORK_DIR/js_fetched" ] && [ ! -L "$WORK_DIR/js_fetched" ]; } \
                    || { [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; }; then
                    nav_ok=1
                    break
                fi
                if ! is_usb_present; then
                    log_msg "OEM_PROMPT_CLOSED: usb_unplugged_before_navigate"
                    exit 0
                fi
                if ! pid_alive "$TCPSVD_PID"; then
                    wait "$TCPSVD_PID" 2>/dev/null || true
                    log_msg "OEM_PROMPT_ABORT: tcpsvd_exited_before_navigate"
                    TCPSVD_PID=""
                    exit 0
                fi
                sleep 1
                fetch_w=$((fetch_w + 1))
                nav_elapsed=$((nav_elapsed + 1))
            done
            if [ "$nav_ok" -eq 1 ] \
                || { [ -f "$WORK_DIR/js_fetched" ] && [ ! -L "$WORK_DIR/js_fetched" ]; } \
                || { [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; }; then
                nav_ok=1
                break
            fi
            if [ "$nav_elapsed" -ge "$OPERA_WAIT_S" ]; then
                break
            fi
            log_msg "OEM_PROMPT_RETRY: navigate_accepted_no_js_fetch attempt=${nav_attempt} elapsed=${nav_elapsed}s"
        else
            if [ "$nav_elapsed" -ge "$OPERA_WAIT_S" ]; then
                break
            fi
            if [ "$nav_attempt" -eq 1 ] || [ "$((nav_attempt % 5))" -eq 0 ]; then
                log_msg "OEM_PROMPT_RETRY: opera_dbus_not_ready attempt=${nav_attempt} elapsed=${nav_elapsed}s"
            fi
            sleep 1
            nav_elapsed=$((nav_elapsed + 1))
        fi
    done
    if [ "$nav_ok" -ne 1 ]; then
        if [ "$nav_dbus_ok" -eq 1 ]; then
            log_msg "OEM_PROMPT_ABORT: opera_js_fetch_timeout attempts=${nav_attempt}"
        else
            log_msg "OEM_PROMPT_ABORT: opera_navigate_failed attempts=${nav_attempt}"
        fi
        exit 0
    fi
    log_msg "OEM_PROMPT_SHOWN: label=${OS_LABEL} port=${PORT} attempts=${nav_attempt}"

    elapsed=0
    while [ "$elapsed" -lt "$WAIT_TIMEOUT_S" ]; do
        if [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; then
            CHOICE=$(head -n 1 "$WORK_DIR/choice" 2>/dev/null | tr -d '\r\n' || true)
            break
        fi
        if ! is_usb_present; then
            log_msg "OEM_PROMPT_CLOSED: usb_unplugged"
            CHOICE="cancel"
            break
        fi
        if ! pid_alive "$TCPSVD_PID"; then
            wait "$TCPSVD_PID" 2>/dev/null || true
            if [ -f "$WORK_DIR/choice" ] && [ ! -L "$WORK_DIR/choice" ]; then
                CHOICE=$(head -n 1 "$WORK_DIR/choice" 2>/dev/null | tr -d '\r\n' || true)
            else
                log_msg "OEM_PROMPT_ABORT: tcpsvd_exited"
                CHOICE="cancel"
            fi
            TCPSVD_PID=""
            break
        fi
        sleep 1
        elapsed=$((elapsed + 1))
    done
    [ -n "$CHOICE" ] || CHOICE="cancel"
    log_msg "OEM_PROMPT_CHOICE: ${CHOICE}"
}
