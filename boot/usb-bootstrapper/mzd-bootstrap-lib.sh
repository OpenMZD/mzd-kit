#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Shared Helpers for Standalone Bootstrap Installer/Uninstaller
#
# Sourced by `mzd-bootstrap.sh` on Stock Mazda Connect Gen-1 (Linux 3.0.35 BusyBox 1.19/1.20)
# as well as host macOS/Linux offline tests. Pure POSIX `/bin/sh` (zero bashisms, zero GNU
# grep `-F/-x/-E`, zero `head -c`).

# Portable exact-line match (works identically on Stock Mazda Linux 3.0.35 BusyBox,
# macOS BSD, and GNU coreutils without relying on `grep -Fxq`!).
file_has_exact_line() {
    needle="$1"
    target="$2"
    [ -f "$target" ] && [ ! -L "$target" ] || return 1
    awk -v n="$needle" '$0 == n { found = 1; exit } END { exit(found ? 0 : 1) }' "$target" 2>/dev/null
}

# BusyBox-safe literal byte-string search for non-.sh binaries (no BRE metacharacters in needle).
binary_contains_literal() {
    needle="$1"
    target="$2"
    if LC_ALL=C grep -a -q "$needle" "$target" 2>/dev/null; then
        return 0
    fi
    if LC_ALL=C grep -q "$needle" "$target" 2>/dev/null; then
        return 0
    fi
    if command -v strings >/dev/null 2>&1; then
        strings "$target" 2>/dev/null | awk -v n="$needle" 'index($0, n) > 0 { found = 1; exit } END { exit(found ? 0 : 1) }'
        return $?
    fi
    return 1
}

# Detect Open Connect presence and whether it already dispatches `mzd-carrier` (or legacy `greenlight-boot`).
# Sets global vars: OC_PRESENT (0|1), OC_DISPATCHES_CARRIER (0|1), OC_EVIDENCE (string)
# shellcheck disable=SC2034 # Shared output globals consumed by mzd-bootstrap.sh
detect_open_connect() {
    OC_PRESENT=0
    OC_DISPATCHES_CARRIER=0
    OC_EVIDENCE=""

    # 1. Check standard Mazda Gen-1 Open Connect installation directories & scripts (read-only)
    for p in \
        "${ROOT_PREFIX}/usr/bin/open-connect-boot-select" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/openconnect" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/open-connect" \
        "${ROOT_PREFIX}/tmp/open-connect" \
        "${ROOT_PREFIX}/jci/scripts/openconnect" \
        "${ROOT_PREFIX}/jci/scripts/startup-hook.sh" \
        "${ROOT_PREFIX}/jci/scripts/startup-join.sh" \
        "${ROOT_PREFIX}/jci/scripts/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/bin/boot-select" \
        "${ROOT_PREFIX}/usr/bin/boot-select"
    do
        if [ -e "$p" ] && [ ! -L "$p" ]; then
            OC_PRESENT=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }${p#${ROOT_PREFIX}}"
        fi
    done

    # 2. Scan existing stock init hooks for Open Connect markers (excluding our own files/blocks)
    for f in \
        "${ROOT_PREFIX}/usr/bin/autostart" \
        "${ROOT_PREFIX}/jci/scripts/stage_wifi.sh" \
        "${ROOT_PREFIX}/jci/scripts/stage_1.sh"
    do
        [ -f "$f" ] && [ ! -L "$f" ] || continue
        if awk '{ l = tolower($0); if (l ~ /open[-_]?connect|boot[-_]select|startup-hook\.sh/) { found = 1; exit } } END { exit(found ? 0 : 1) }' "$f" 2>/dev/null; then
            OC_PRESENT=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }${f#${ROOT_PREFIX}}"
        fi
    done

    # 3. Check if an Open Connect script or binary already dispatches `mzd-carrier` or `greenlight-boot`:
    #    - For `.sh` scripts: ignore `#` comment lines so comments never false-defer.
    #    - For non-`.sh` binaries/scripts: BusyBox-safe literal probe.
    for f in \
        "${ROOT_PREFIX}/usr/bin/open-connect-boot-select" \
        "${ROOT_PREFIX}/usr/bin/boot-select" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/bin/boot-select" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect/startup-hook.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/open-connect/startup-join.sh" \
        "${ROOT_PREFIX}/jci/scripts/boot-select.sh" \
        "${ROOT_PREFIX}/jci/scripts/startup-hook.sh" \
        "${ROOT_PREFIX}/jci/scripts/startup-join.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/openconnect/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/openconnect/startup-hook.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/open-connect/boot-select.sh" \
        "${ROOT_PREFIX}/tmp/mnt/data_persist/dev/open-connect/startup-hook.sh"
    do
        [ -f "$f" ] && [ ! -L "$f" ] || continue
        dispatches=0
        case "$f" in
            *.sh)
                if awk '!/^[[:space:]]*#/ && (index($0, "mzd-carrier") > 0 || index($0, "greenlight-boot") > 0) { found = 1; exit } END { exit(found ? 0 : 1) }' "$f" 2>/dev/null; then
                    dispatches=1
                fi
                ;;
            *)
                if dd if="$f" bs=2 count=1 2>/dev/null | awk '$0 == "#!" { found = 1; exit } END { exit(found ? 0 : 1) }'; then
                    if awk '!/^[[:space:]]*#/ && (index($0, "mzd-carrier") > 0 || index($0, "greenlight-boot") > 0) { found = 1; exit } END { exit(found ? 0 : 1) }' "$f" 2>/dev/null; then
                        dispatches=1
                    fi
                elif binary_contains_literal 'mzd-carrier' "$f" || binary_contains_literal 'greenlight-boot' "$f"; then
                    dispatches=1
                fi
                ;;
        esac
        if [ "$dispatches" -eq 1 ]; then
            OC_PRESENT=1
            OC_DISPATCHES_CARRIER=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }${f#${ROOT_PREFIX}}(carrier)"
        fi
    done

    # Also check if stage_1.sh already invokes mzd-carrier or greenlight-boot OUTSIDE our own marker blocks
    if [ -f "$STAGE1" ] && [ ! -L "$STAGE1" ]; then
        if awk \
            -v b1="$MARKER_BEGIN" -v e1="$MARKER_END" \
            -v b2="$LEGACY_BS_BEGIN" -v e2="$LEGACY_BS_END" \
            -v b3="$LEGACY_BEGIN" -v e3="$LEGACY_END" '
            $0 == b1 || $0 == b2 || $0 == b3 { skip = 1; next }
            $0 == e1 || $0 == e2 || $0 == e3 { skip = 0; next }
            !skip && !/^[[:space:]]*#/ && (index($0, "mzd-carrier") > 0 || index($0, "greenlight-boot") > 0) { found = 1; exit }
            END { exit(found ? 0 : 1) }
        ' "$STAGE1" 2>/dev/null; then
            OC_PRESENT=1
            OC_DISPATCHES_CARRIER=1
            OC_EVIDENCE="${OC_EVIDENCE}${OC_EVIDENCE:+, }/jci/scripts/stage_1.sh(external-carrier)"
        fi
    fi
}

strip_block_to_file() {
    src="$1"
    dst="$2"
    begin_m="$3"
    end_m="$4"
    awk -v b="$begin_m" -v e="$end_m" '
        $0 == b { skip = 1; next }
        $0 == e { skip = 0; next }
        !skip { print }
    ' "$src" > "$dst"
}

has_bootstrap_marker() {
    file_has_exact_line "$MARKER_BEGIN" "$STAGE1"
}

has_legacy_bs_marker() {
    file_has_exact_line "$LEGACY_BS_BEGIN" "$STAGE1"
}

has_legacy_carrier_marker() {
    file_has_exact_line "$LEGACY_BEGIN" "$STAGE1"
}

has_legacy_marker() {
    has_legacy_bs_marker || has_legacy_carrier_marker
}

bootstrap_block_is_async() {
    [ -f "$STAGE1" ] && [ ! -L "$STAGE1" ] || return 1
    awk -v b="$MARKER_BEGIN" -v e="$MARKER_END" '
        $0 == b { inside = 1; next }
        $0 == e { inside = 0; next }
        inside && !/^[[:space:]]*#/ && index($0, "mzd-bootstrap-hook.sh") > 0 && $0 ~ /&[[:space:]]*(\)|;|$)/ {
            found = 1; exit
        }
        END { exit(found ? 0 : 1) }
    ' "$STAGE1" 2>/dev/null
}

insert_bootstrap_block() {
    src_file="$1"
    dst_file="$2"
    awk -v mb="$MARKER_BEGIN" -v me="$MARKER_END" '
        function emit_hook() {
            print mb
            print "if [ -x /jci/scripts/mzd-bootstrap-hook.sh ]; then"
            print "    if command -v setsid >/dev/null 2>&1; then"
            print "        setsid /jci/scripts/mzd-bootstrap-hook.sh </dev/null >/tmp/mzd-bootstrap-hook.log 2>&1 &"
            print "    else"
            print "        ( /jci/scripts/mzd-bootstrap-hook.sh </dev/null >/tmp/mzd-bootstrap-hook.log 2>&1 & )"
            print "    fi"
            print "fi"
            print me
        }
        NR == 1 && /^#!/ {
            print
            emit_hook()
            inserted = 1
            next
        }
        NR == 1 {
            emit_hook()
            print
            inserted = 1
            next
        }
        { print }
        END {
            if (!inserted) {
                print "#!/bin/sh"
                emit_hook()
            }
        }
    ' "$src_file" > "$dst_file"
}

# Atomically install both the hook entrypoint and its runtime library under /jci/scripts/.
# Stages & syntax-checks BOTH temporary files before replacing either destination.
install_hook_scripts() {
    TMP_HOOK_LIB="${HOOK_LIB_DST}.tmp.$$"
    cp -f "$HOOK_LIB_SRC" "$TMP_HOOK_LIB"
    chmod 755 "$TMP_HOOK_LIB"
    sh -n "$TMP_HOOK_LIB"

    TMP_HOOK="${HOOK_DST}.tmp.$$"
    cp -f "$HOOK_SRC" "$TMP_HOOK"
    chmod 755 "$TMP_HOOK"
    sh -n "$TMP_HOOK"

    mv -f "$TMP_HOOK_LIB" "$HOOK_LIB_DST"
    TMP_HOOK_LIB=""
    mv -f "$TMP_HOOK" "$HOOK_DST"
    TMP_HOOK=""
}
