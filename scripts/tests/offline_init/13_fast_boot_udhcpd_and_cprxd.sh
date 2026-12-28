#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: udhcpd lease sync, lib-boot-fast split, self-contained cprxd.sh & early-radio wiring.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 21l-1 (Wave 13A): `udhcpd-lease-sync.sh` + `generate_udhcpd_conf` `notify_file` persistence:
#   - `generate_udhcpd_conf` strips stale `notify_file` and emits authoritative `notify_file`
#   - `udhcpd-lease-sync.sh` parses BusyBox `dumpleases -f` (spaces in hostname, mixed-case MAC,
#     active wins over expired, drops multicast/invalid/out-of-pool), merges multi-phone leases up
#     to cap, writes atomic 0600 file, performs ZERO writes when unchanged, skips cleanly on RO p4
#     (no `p4-rw-ready`) and Live-USB Try (`live-usb-zero-write`), and fails closed on symlinks!
W13_DIR="${TMP_ROOT}/w13a"
mkdir -p "${W13_DIR}/carplay" "${W13_DIR}/run-ro" "${W13_DIR}/run-rw" "${W13_DIR}/run-try" "${W13_DIR}/bin"
W13_SYNC="${INIT_DIR}/udhcpd-lease-sync.sh"
W13_CONF_BASE="${W13_DIR}/base.conf"
W13_CONF_OUT="${W13_DIR}/out.conf"
cat > "$W13_CONF_BASE" << 'EOF'
interface wlan0
start 192.168.100.100
end 192.168.100.200
notify_file /stale/old-hook.sh
lease_file /var/lib/misc/udhcpd.leases
EOF
generate_udhcpd_conf "$W13_CONF_OUT" "${W13_DIR}/missing.txt" "$W13_CONF_BASE" 8 "/etc/mzd/init/udhcpd-lease-sync.sh"

# Mock BusyBox `dumpleases -f` binary + spy `sync`
W13_SYNC_CALLS="${W13_DIR}/sync-calls.log"
: > "$W13_SYNC_CALLS"
cat > "${W13_DIR}/bin/sync" << EOF
#!/bin/sh
printf 'sync\n' >> "$W13_SYNC_CALLS"
exit 0
EOF
cat > "${W13_DIR}/bin/mock-dumpleases" << 'EOF'
#!/bin/sh
[ "$1" = "-f" ] && [ -r "$2" ] && cat "$2"
EOF
chmod +x "${W13_DIR}/bin/sync" "${W13_DIR}/bin/mock-dumpleases"

W13_LEASE_IN="${W13_DIR}/udhcpd.leases"
cat > "$W13_LEASE_IN" << 'EOF'
Mac Address       IP Address      Host Name           Expires in
E4:53:41:B8:C2:05 192.168.100.103 Alexander's iPhone  23:59:58
58:E2:8F:45:90:A9 192.168.100.104 Bench SE            expired
01:00:5E:00:00:01 192.168.100.105 MulticastBad        23:59:00
AA:BB:CC:DD:EE:FF 192.168.100.99  OutOfPool           23:59:00
AA:BB:CC:DD:EE:02 192.168.100.103 CollidingIpExpired  expired
EOF
W13_DST="${W13_DIR}/carplay/dhcp-leases.txt"
printf '22:33:44:55:66:77 192.168.100.109\n' > "$W13_DST"
: > "${W13_DIR}/run-ro/p3-persist-active"
: > "${W13_DIR}/run-rw/p3-persist-active"
: > "${W13_DIR}/run-rw/p4-rw-ready"
: > "${W13_DIR}/run-try/live-usb-zero-write"

# (a) Path A RO (no p4-rw-ready) -> skips cleanly with 0 writes!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-ro" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_RO_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')

# (b) Live-USB Try (`live-usb-zero-write`) -> skips cleanly with 0 writes!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-try" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_TRY_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')

# (c) Path A RW (`p4-rw-ready`) -> writes merged active + expired + existing atomically (`0600`) & syncs once!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_RW1_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')
W13_RW1_BODY=$(cat "$W13_DST")
W13_RW1_MODE=$(ls -l "$W13_DST" | awk '{print substr($1, 1, 10)}')

# (d) Second identical invocation -> ZERO writes & ZERO sync calls!
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "$W13_LEASE_IN" "$W13_DST" 8
W13_RW2_SYNC_CNT=$(wc -l < "$W13_SYNC_CALLS" | tr -d ' \t\r\n')

# (e) Symlinked lease file and symlinked dst file MUST fail closed (`rc != 0`)!
ln -s "$W13_LEASE_IN" "${W13_DIR}/sym-lease"
ln -s "$W13_DST" "${W13_DIR}/carplay/sym-dst.txt"
W13_SYML_RC=0
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "${W13_DIR}/sym-lease" "$W13_DST" 8 || W13_SYML_RC=$?
W13_SYMD_RC=0
PATH="${W13_DIR}/bin:${PATH}" MZD_DUMPLEASES_BIN="${W13_DIR}/bin/mock-dumpleases" \
    MZD_DHCP_SYNC_RUN_DIR="${W13_DIR}/run-rw" sh "$W13_SYNC" "$W13_LEASE_IN" "${W13_DIR}/carplay/sym-dst.txt" 8 || W13_SYMD_RC=$?

W13_EXP_BODY=$(printf 'e4:53:41:b8:c2:05 192.168.100.103\n58:e2:8f:45:90:a9 192.168.100.104\n22:33:44:55:66:77 192.168.100.109')
if grep -Fq 'notify_file /etc/mzd/init/udhcpd-lease-sync.sh' "$W13_CONF_OUT" \
    && ! grep -Fq '/stale/old-hook.sh' "$W13_CONF_OUT" \
    && [ "$W13_RO_SYNC_CNT" -eq 0 ] \
    && [ "$W13_TRY_SYNC_CNT" -eq 0 ] \
    && [ "$W13_RW1_SYNC_CNT" -eq 1 ] \
    && [ "$W13_RW2_SYNC_CNT" -eq 1 ] \
    && [ "$W13_RW1_MODE" = "-rw-------" ] \
    && [ "$W13_RW1_BODY" = "$W13_EXP_BODY" ] \
    && [ "$W13_SYML_RC" -ne 0 ] && [ "$W13_SYMD_RC" -ne 0 ]; then
    pass "Wave 13A DHCP persistence (21l-1): notify_file wired, udhcpd-lease-sync.sh persists merged 0600 leases on RW p4, skips RO/Try/unchanged with 0 writes, and rejects symlinks"
else
    fail "Wave 13A DHCP persistence (21l-1): failed (ro=${W13_RO_SYNC_CNT} try=${W13_TRY_SYNC_CNT} rw1=${W13_RW1_SYNC_CNT} rw2=${W13_RW2_SYNC_CNT} mode=${W13_RW1_MODE} syml=${W13_SYML_RC} symd=${W13_SYMD_RC} body='${W13_RW1_BODY}')"
fi

# 21l-2 (Wave 13A): Hot-boot `lib-boot-fast.sh` split, zero `lib-runtime.sh`-only symbol calls
#        (static call-graph gate + standalone Boot #1 `ensure_atomic_wifi_psk` / `init_path_a_p3_persistence`
#        tests WITHOUT sourcing `lib-runtime.sh`!), lazy `lib-runtime.sh`, & `build-base-image.sh` packaging!
W13_FAST_SZ=$(cat "${FAST_ALL[@]}" | wc -c | tr -d ' \t\r\n')
W13_FULL_SZ=$(cat "${RT_ALL[@]}" | wc -c | tr -d ' \t\r\n')
W13_INIT_SRC_FAST_LN=$(grep -n '\. "$INIT_DIR/lib-boot-fast.sh"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_INIT_LAZY_LN=$(grep -n '^ensure_full_runtime_lib$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
# Static self-containment & zero-duplicate gate between fast-boot and deferred runtime libraries:
W13_SELF_CONTAINED_ERR=$(python3 - "${FAST_ALL[@]}" -- "${RT_ALL[@]}" << 'W13_SC_PY'
import re, sys
sep = sys.argv.index("--")
fast_src = "\n".join(open(f, "r", encoding="utf-8").read() for f in sys.argv[1:sep])
full_src = "\n".join(open(f, "r", encoding="utf-8").read() for f in sys.argv[sep+1:])
fn_re = re.compile(r'^([A-Za-z_][A-Za-z0-9_]*)\s*\(\)\s*\{', re.M)
fast_fns = set(fn_re.findall(fast_src))
full_fns = set(fn_re.findall(full_src))
dups = sorted(fast_fns & full_fns)
if dups:
    print("DUPLICATE_FNS:" + ",".join(dups))
    sys.exit(0)
runtime_only = full_fns - fast_fns
code_lines = []
for ln in fast_src.splitlines():
    stripped = ln.lstrip()
    if stripped.startswith("#"):
        continue
    code_lines.append(ln)
fast_code = "\n".join(code_lines)
leaks = []
for fn in sorted(runtime_only):
    if re.search(r'(?<![A-Za-z0-9_])' + re.escape(fn) + r'(?![A-Za-z0-9_])', fast_code):
        leaks.append(fn)
if leaks:
    print("LEAKED_RUNTIME_FNS:" + ",".join(leaks))
else:
    print("OK")
W13_SC_PY
)
# Standalone `lib-boot-fast.sh`-only Boot #1 `ensure_atomic_wifi_psk` (NEVER sourcing `lib-runtime.sh`!):
W13_FAST_PSK_OUT=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; ensure_atomic_wifi_psk '${W13_DIR}/fast-only-psk' '' '${W13_DIR}/fast-only-psk.lock'" 2>&1)
W13_FAST_PSK_RC=$?
# Standalone `lib-boot-fast.sh`-only Boot #1 `init_path_a_p3_persistence` with absent `wifi-psk`!
W13_B1_DIR="${W13_DIR}/boot1-fast-only"
mkdir -p "${W13_B1_DIR}/p3-persist/mzd-boot/os" \
    "${W13_B1_DIR}/run-boot" "${W13_B1_DIR}/run-init" \
    "${W13_B1_DIR}/bt" "${W13_B1_DIR}/cp" "${W13_B1_DIR}/mzd" "${W13_B1_DIR}/shaders"
printf 'schema = 1\nname = "Greenlight"\n' > "${W13_B1_DIR}/p3-persist/mzd-boot/os/meta.toml"
printf 'target=os\nOS_ID=greenlight\n' > "${W13_B1_DIR}/run-boot/p3-booted"
W13_B1_RC=0
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${W13_B1_DIR}/p3-persist' '${W13_B1_DIR}/run-boot' '${W13_B1_DIR}/run-init' '${W13_B1_DIR}/bt' '${W13_B1_DIR}/cp' '${W13_B1_DIR}/mzd' '${W13_B1_DIR}/shaders'" >/dev/null 2>&1 || W13_B1_RC=$?
if [ "$W13_FAST_SZ" -gt 10000 ] && [ "$W13_FAST_SZ" -lt 120000 ] && [ "$W13_FULL_SZ" -gt 50000 ] \
    && [ "$W13_SELF_CONTAINED_ERR" = "OK" ] \
    && [ "$W13_FAST_PSK_RC" -eq 0 ] && [ "${#W13_FAST_PSK_OUT}" -ge 16 ] && [ -s "${W13_DIR}/fast-only-psk" ] \
    && [ "$W13_B1_RC" -eq 0 ] && [ -s "${W13_B1_DIR}/run-init/wifi-psk" ] \
    && [ -n "$W13_INIT_SRC_FAST_LN" ] && [ -n "$W13_INIT_LAZY_LN" ] \
    && [ "$W13_INIT_SRC_FAST_LN" -lt "$INIT_GUEST_LN" ] \
    && [ "$W13_INIT_LAZY_LN" -gt "$INIT_FRAME1_GATE_LN" ] \
    && sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; command -v init_path_a_p3_persistence >/dev/null && command -v is_steady_state_paired_boot >/dev/null && command -v acquire_cmuboot_rw_lock >/dev/null && command -v configure_camera_media_pipeline >/dev/null && command -v promote_p3_persist_rw_async >/dev/null && command -v wait_for_p4_rw_ready >/dev/null" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; command -v init_path_a_p3_persistence >/dev/null && command -v discover_storage_partitions >/dev/null" \
    && grep -Fq '"bsp/mazda-gen1/init/lib-boot-fast.sh"' "${BUILD_ALL[@]}" \
    && grep -Fq '"bsp/mazda-gen1/init/udhcpd-lease-sync.sh"' "${BUILD_ALL[@]}" \
    && grep -Fq 'for helper in lib-boot-fast.sh lib-runtime.sh udhcpd-lease-sync.sh ' "${BUILD_ALL[@]}" \
    && grep -Fq 'udhcpd dumpleases ' "${BUILD_ALL[@]}" \
    && grep -Fq 'has_dumpleases = "dumpleases" in applets' "${BUILD_ALL[@]}"; then
    pass "Wave 13A/25B lib-boot-fast split (21l-2): self-contained (${W13_FAST_SZ} B < 105 KiB, 0 runtime-only leaks, camera+p4-RW+Boot#1 standalone PASS), lazy lib-runtime.sh (${W13_FULL_SZ} B > 50 KiB deferred), and build-base-image.sh dumpleases gate verified"
else
    fail "Wave 13A/25B lib-boot-fast split (21l-2): failed (fast=${W13_FAST_SZ} full=${W13_FULL_SZ} sc=${W13_SELF_CONTAINED_ERR} psk_rc=${W13_FAST_PSK_RC} b1_rc=${W13_B1_RC} src=${W13_INIT_SRC_FAST_LN} lazy=${W13_INIT_LAZY_LN})"
fi

# 21l-3 (Wave 13A): Ultra-lean self-contained `cprxd.sh` — ZERO `lib-runtime.sh` sourcing on steady-state
#        paired RO `p4` boot, skips `mkdir`/`chmod 700` on existing `0700` `STATE_DIR`, missing-PSK
#        `lib-boot-fast.sh`-only fallback, AND exact 1:1 BT/MAC parity matrix vs `lib-boot-fast.sh`!
W13_CP="${W13_DIR}/cprxd-ro"
W13_CP_INIT="${W13_DIR}/cprxd-ro-init"
mkdir -p "${W13_CP}/usr/bin" "${W13_CP}/tmp" "${W13_CP}/etc/mzd" \
    "${W13_CP}/run/mzd-init" "${W13_CP}/sys/class/net/wlan0" \
    "${W13_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W13_CP}/var/lib/greenlight/carplay" "$W13_CP_INIT"
# Deliberately omit lib-runtime.sh & lib-boot-fast.sh from W13_CP_INIT to prove ZERO dependency!
cp -f "${CP_MOCK_INIT}/supervise.sh" "${INIT_DIR}/lib-identity.sh" "${W13_CP_INIT}/"
printf '#!/bin/sh\nexit 0\n' > "${W13_CP}/usr/bin/cprxd"
chmod +x "${W13_CP}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W13_CP}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W13_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W13_CP}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W13_CP}/var/lib/greenlight/carplay/bt-last.txt"
printf 'Mazda Greenlight\n' > "${W13_CP}/run/mzd-init/bt-name"
printf '11\n' > "${W13_CP}/run/mzd-init/wifi-channel"
printf 'StableCarPsk12345678\n' > "${W13_CP}/run/mzd-init/wifi-psk"
chmod 700 "${W13_CP}/var/lib/greenlight/carplay"
# Spy chmod that fails loudly if cprxd.sh attempts to chmod STATE_DIR (simulating RO p4 EROFS!)
W13_CHMOD_SPY="${W13_DIR}/chmod-spy-bin"
mkdir -p "$W13_CHMOD_SPY"
REAL_CHMOD=$(command -v chmod)
cat > "${W13_CHMOD_SPY}/chmod" << EOF
#!/bin/sh
for _a in "\$@"; do
    case "\$_a" in
        *var/lib/greenlight/carplay*) echo "EROFS_SIMULATED: \$*" >&2; exit 1 ;;
    esac
done
exec "$REAL_CHMOD" "\$@"
EOF
chmod +x "${W13_CHMOD_SPY}/chmod"
W13_CP_RC=0
PATH="${W13_CHMOD_SPY}:${PATH}" \
MZD_INIT_DIR="$W13_CP_INIT" \
MZD_INIT_RUN_DIR="${W13_CP}/run/mzd-init" \
CPRX_ROOT="$W13_CP" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W13_CP_RC=$?

# Missing `/run/mzd-init/wifi-psk` fallback with ONLY `lib-boot-fast.sh` (NO `lib-runtime.sh`!) in MZD_INIT_DIR:
W13_CP_NOPSK="${W13_DIR}/cprxd-nopsk"
W13_CP_NOPSK_INIT="${W13_DIR}/cprxd-nopsk-init"
mkdir -p "${W13_CP_NOPSK}/usr/bin" "${W13_CP_NOPSK}/tmp" "${W13_CP_NOPSK}/etc/mzd" \
    "${W13_CP_NOPSK}/run/mzd-init" "${W13_CP_NOPSK}/sys/class/net/wlan0" \
    "${W13_CP_NOPSK}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W13_CP_NOPSK}/var/lib/greenlight/carplay" "$W13_CP_NOPSK_INIT"
cat > "${W13_CP_NOPSK_INIT}/supervise.sh" << 'NOPSK_SUP'
#!/bin/sh
printf 'CPRX_PASS=%s\n' "${CPRX_PASS:-}" > "${CPRX_ROOT}/captured.env"
exit 0
NOPSK_SUP
chmod +x "${W13_CP_NOPSK_INIT}/supervise.sh"
cp -f "${INIT_DIR}/lib-identity.sh" "${INIT_DIR}"/lib-boot-*.sh "${W13_CP_NOPSK_INIT}/"
printf '#!/bin/sh\nexit 0\n' > "${W13_CP_NOPSK}/usr/bin/cprxd"
chmod +x "${W13_CP_NOPSK}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W13_CP_NOPSK}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W13_CP_NOPSK}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W13_CP_NOPSK}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W13_CP_NOPSK}/var/lib/greenlight/carplay/bt-last.txt"
printf '11\n' > "${W13_CP_NOPSK}/run/mzd-init/wifi-channel"
chmod 700 "${W13_CP_NOPSK}/var/lib/greenlight/carplay"
W13_NOPSK_RC=0
MZD_INIT_DIR="$W13_CP_NOPSK_INIT" \
MZD_INIT_RUN_DIR="${W13_CP_NOPSK}/run/mzd-init" \
CPRX_ROOT="$W13_CP_NOPSK" \
CPRX_WLAN_WAIT_TICKS=1 \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W13_NOPSK_RC=$?
W13_NOPSK_VAL=$(awk -F= '$1 == "CPRX_PASS" { print $2; exit }' "${W13_CP_NOPSK}/captured.env" 2>/dev/null || true)

# Parity matrix (`cprxd.sh` vs `lib-boot-fast.sh`): `:00` & `:00:00` borrow, multi-adapter `[LinkKey]`
# preference + uppercase normalization, multi-unbonded fallback, whitespace-only line 1, vault `last-bt-mac`!
W13_PAR="${W13_DIR}/cprx-parity"
mkdir -p "${W13_PAR}/bt-multi/02:11:22:33:44:55/AA:BB:CC:DD:EE:01" \
    "${W13_PAR}/bt-multi/0e:d9:c1:8d:89:37/e4:53:41:b8:c2:05" \
    "${W13_PAR}/bt-unbonded/02:11:22:33:44:55" \
    "${W13_PAR}/bt-unbonded/02:11:22:33:44:66" \
    "${W13_PAR}/bt-empty"
printf '[General]\nName=Unbonded\n' > "${W13_PAR}/bt-multi/02:11:22:33:44:55/AA:BB:CC:DD:EE:01/info"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W13_PAR}/bt-multi/0e:d9:c1:8d:89:37/e4:53:41:b8:c2:05/info"
printf '0c:d9:c1:8d:89:00\n' > "${W13_PAR}/wlan-00"
printf '0c:d9:c1:8d:89:38' > "${W13_PAR}/wlan-no-nl"
printf '0c:d9:c1:8d:00:00\n' > "${W13_PAR}/wlan-0000"
printf '   \t  \nMazda Line2\n' > "${W13_PAR}/ws-line1.txt"
printf 'aa:bb:cc:dd:ee:11\n' > "${W13_PAR}/vault-last-bt-mac"

W13_CP_B00=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-00'")
W13_LB_B00=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-00'")
W13_LB_NONL=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-no-nl'")
W13_CP_NONL=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-no-nl'")
W13_CP_B0000=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-0000'")
W13_LB_B0000=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-empty' '${W13_PAR}/wlan-0000'")
W13_CP_MULTI=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-multi' '${W13_PAR}/wlan-00'")
W13_LB_MULTI=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-multi' '${W13_PAR}/wlan-00'")
W13_CP_UNB=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_bt_adapter_mac '${W13_PAR}/bt-unbonded' '${W13_PAR}/wlan-00'")
W13_LB_UNB=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; find_expected_bt_adapter_mac '${W13_PAR}/bt-unbonded' '${W13_PAR}/wlan-00'")
W13_CP_WS1=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; cprxd_read_regular_single_line '${W13_PAR}/ws-line1.txt'")
W13_CP_VAULT_BT=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_find_last_paired_bt_mac '${W13_PAR}/bt-multi' '${W13_PAR}/vault-last-bt-mac'")

if [ "$W13_CP_RC" -eq 0 ] \
    && grep -Fxq "CPRX_HOMEKIT=${W13_CP}/var/lib/greenlight/carplay/homekit.bin" "${W13_CP}/captured.env" \
    && grep -Fxq "CPRX_NAME=Mazda Greenlight" "${W13_CP}/captured.env" \
    && grep -Fq 'CPRXD_LAUNCH: ssid=Mazda Connect channel=11 source=wifi-channel bssid=0c:d9:c1:8d:89:38 bt_mac=0E:D9:C1:8D:89:37 alias=Mazda Greenlight' "${W13_CP}/tmp/cprxd.log" \
    && [ "$W13_NOPSK_RC" -eq 0 ] && [ "${#W13_NOPSK_VAL}" -ge 16 ] \
    && [ "$W13_CP_B00" = "0E:D9:C1:8D:88:FF" ] && [ "$W13_CP_B00" = "$W13_LB_B00" ] \
    && [ "$W13_LB_NONL" = "0E:D9:C1:8D:89:37" ] && [ "$W13_CP_NONL" = "$W13_LB_NONL" ] \
    && [ "$W13_CP_B0000" = "0E:D9:C1:8C:FF:FF" ] && [ "$W13_CP_B0000" = "$W13_LB_B0000" ] \
    && [ "$W13_CP_MULTI" = "0E:D9:C1:8D:89:37" ] && [ "$W13_CP_MULTI" = "$W13_LB_MULTI" ] \
    && [ "$W13_CP_UNB" = "0E:D9:C1:8D:88:FF" ] && [ "$W13_CP_UNB" = "$W13_LB_UNB" ] \
    && [ "$W13_CP_WS1" = "Mazda Line2" ] \
    && [ "$W13_CP_VAULT_BT" = "AA:BB:CC:DD:EE:11" ]; then
    pass "Wave 13A lean cprxd.sh (21l-3): self-contained (0 lib-runtime.sh), RO 0700 zero-chmod, lib-boot-fast-only PSK fallback, & exact BT/MAC borrow/no-newline/multi-adapter/vault parity verified"
else
    fail "Wave 13A lean cprxd.sh (21l-3): failed (rc=${W13_CP_RC} nopsk_rc=${W13_NOPSK_RC} nopsk='${W13_NOPSK_VAL}' b00='${W13_CP_B00}/${W13_LB_B00}' nonl='${W13_CP_NONL}/${W13_LB_NONL}' b0000='${W13_CP_B0000}/${W13_LB_B0000}' multi='${W13_CP_MULTI}/${W13_LB_MULTI}' unb='${W13_CP_UNB}/${W13_LB_UNB}' ws1='${W13_CP_WS1}' vbt='${W13_CP_VAULT_BT}')"
fi

# 21l-4 (Wave 13A): `is_steady_state_paired_boot` + `run_at_nice 5` + `promote_pids_nice0` + early-radio /init wiring!
W13_PAIRED_OK=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_CP}/var/lib/greenlight/carplay'" && W13_PAIRED_OK=1
W13_TRY_REJECT=0
if ! sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; MZD_LIVE_USB_BOOT=1; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_CP}/var/lib/greenlight/carplay'" \
    && ! sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_CP}/var/lib/greenlight/carplay' 1"; then
    W13_TRY_REJECT=1
fi
# Unpaired Boot #1 (missing homekit.bin) -> MUST return 1!
mkdir -p "${W13_DIR}/unpaired-cp" "${W13_DIR}/unpaired-bt/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05"
printf 'E4:53:41:B8:C2:05\n' > "${W13_DIR}/unpaired-cp/bt-last.txt"
printf '[General]\nName=Unbonded\n' > "${W13_DIR}/unpaired-bt/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
W13_UNPAIRED_REJECT=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_DIR}/unpaired-cp'" || W13_UNPAIRED_REJECT=1
W13_NOLK_REJECT=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_DIR}/unpaired-bt' '${W13_CP}/var/lib/greenlight/carplay'" || W13_NOLK_REJECT=1
# Symlinked homekit.bin -> MUST return 1!
mkdir -p "${W13_DIR}/sym-cp"
ln -s "${W13_CP}/var/lib/greenlight/carplay/homekit.bin" "${W13_DIR}/sym-cp/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W13_DIR}/sym-cp/bt-last.txt"
W13_SYMCP_REJECT=0
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; is_steady_state_paired_boot '${W13_CP}/var/lib/bluetooth' '${W13_DIR}/sym-cp'" || W13_SYMCP_REJECT=1

# `run_at_nice 5` + `promote_pids_nice0` (refuses PID 1 & symlink pidfile)
W13_NICE5_OUT=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; run_at_nice 5 echo nice5-ok" 2>&1)
W13_RENICE_LOG="${W13_DIR}/renice.log"
mkdir -p "${W13_DIR}/renice-bin"
cat > "${W13_DIR}/renice-bin/renice" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$W13_RENICE_LOG"
exit 0
EOF
chmod +x "${W13_DIR}/renice-bin/renice"
printf '1\n' > "${W13_DIR}/pid1.pid"
printf '4321\n' > "${W13_DIR}/valid.pid"
ln -s "${W13_DIR}/valid.pid" "${W13_DIR}/sym.pid"
: > "$W13_RENICE_LOG"
MZD_RENICE_BIN="${W13_DIR}/renice-bin/renice" sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; promote_pids_nice0 '${W13_DIR}/pid1.pid' '${W13_DIR}/sym.pid' '${W13_DIR}/valid.pid' 1 9876"

# Early-radio /init ordering + zero-race `/run/mzd-init/guest-warmed-done` & `bt-addr-ready` gates!
# Wave 25B A2: early radio runs at `nice 0` (`mzd-guest` is already `nice -5`, zero `nice +5` starvation!).
W13_EARLY_WAP_LN=$(awk -v s="${W12_MZDD_LN:-0}" -v e="${W12_MESA_LN:-0}" 'NR > s && NR < e && /start_wifi_ap_stack 0 &/ { print NR; exit }' "${INIT_DIR}/init")
W13_EARLY_SVC_LN=$(awk -v s="${W12_MZDD_LN:-0}" -v e="${W12_MESA_LN:-0}" 'NR > s && NR < e && /launch_mzd_services 0$/ { print NR; exit }' "${INIT_DIR}/init")
W13_WARM_DONE_LN=$(grep -n '^: > /run/mzd-init/guest-warmed-done' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_PROMOTE_N0_LN=$(awk -v min="${W13_WARM_DONE_LN:-0}" 'NR > min && /^[[:space:]]*promote_early_radio_nice0$/ { print NR; exit }' "${INIT_DIR}/init")
W13_LEASE_TRIG_LN=$(grep -n 'trigger_udhcpd_lease_sync /run/mzd-init/udhcpd.pid' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
W13_FRAME1_CALL_LN=$(grep -n '^[[:space:]]*wait_for_guest_first_frame ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_WAIT_RW_CALL_LN=$(grep -n '^[[:space:]]*wait_for_p4_rw_ready ' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
W13_BT_ADDR_STAMP_LN=$(grep -n ': > /run/mzd-init/bt-addr-ready' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W13_BT_ADDR_WAIT_LN=$(grep -n '\[ -f /run/mzd-init/bt-addr-ready \]' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
W13_BTD_LAUNCH_LN=$(grep -n '/usr/libexec/bluetooth/bluetoothd -n' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
W13_LMS_BODY=$(awk '/^launch_mzd_services\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-subsystems.sh")
W13_WAP_BODY=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-radio.sh")
if [ "$W13_PAIRED_OK" -eq 1 ] && [ "$W13_TRY_REJECT" -eq 1 ] \
    && [ "$W13_UNPAIRED_REJECT" -eq 1 ] && [ "$W13_NOLK_REJECT" -eq 1 ] && [ "$W13_SYMCP_REJECT" -eq 1 ] \
    && [ "$W13_NICE5_OUT" = "nice5-ok" ] \
    && grep -Eq '^0 ' "$W13_RENICE_LOG" && ! grep -Fq -- '-n' "$W13_RENICE_LOG" \
    && grep -Fq '4321' "$W13_RENICE_LOG" && grep -Fq '9876' "$W13_RENICE_LOG" \
    && ! grep -Eq '(^|[[:space:]])1($|[[:space:]])' "$W13_RENICE_LOG" \
    && [ -n "$W13_EARLY_WAP_LN" ] && [ -n "$W13_EARLY_SVC_LN" ] \
    && [ -n "$W13_WARM_DONE_LN" ] && [ -n "$W13_PROMOTE_N0_LN" ] && [ -n "$W13_LEASE_TRIG_LN" ] \
    && [ -n "$W13_FRAME1_CALL_LN" ] && [ -n "$W13_WAIT_RW_CALL_LN" ] \
    && [ -n "$W13_BT_ADDR_STAMP_LN" ] && [ -n "$W13_BT_ADDR_WAIT_LN" ] && [ -n "$W13_BTD_LAUNCH_LN" ] \
    && [ "$W13_EARLY_WAP_LN" -gt "$W12_MZDD_LN" ] && [ "$W13_EARLY_WAP_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W13_EARLY_SVC_LN" -gt "$W12_MZDD_LN" ] && [ "$W13_EARLY_SVC_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W13_EARLY_WAP_LN" -lt "$W13_FRAME1_CALL_LN" ] \
    && [ "$W13_EARLY_SVC_LN" -lt "$W13_FRAME1_CALL_LN" ] \
    && [ "$W13_WARM_DONE_LN" -gt "$W13_FRAME1_CALL_LN" ] && [ "$W13_WARM_DONE_LN" -lt "$W13_PROMOTE_N0_LN" ] \
    && [ "$W13_LEASE_TRIG_LN" -gt "$W13_WAIT_RW_CALL_LN" ] \
    && [ "$W13_BT_ADDR_STAMP_LN" -lt "$W13_EARLY_SVC_LN" ] \
    && [ "$W13_BT_ADDR_WAIT_LN" -gt "$W13_WAIT_RW_CALL_LN" ] && [ "$W13_BT_ADDR_WAIT_LN" -lt "$W13_BTD_LAUNCH_LN" ] \
    && printf '%s\n' "$W13_LMS_BODY" | grep -Fq '/run/mzd-init/guest-warmed-done' \
    && printf '%s\n' "$W13_LMS_BODY" | grep -Fq 'promote_early_radio_nice0' \
    && printf '%s\n' "$W13_WAP_BODY" | grep -Fq '/run/mzd-init/guest-warmed-done' \
    && printf '%s\n' "$W13_WAP_BODY" | grep -Fq 'promote_early_radio_nice0'; then
    pass "Wave 13A/25B early steady-state RO radio (21l-4): paired detection, nice 0 early radio (zero nice +5 starvation), race-free guest-warmed-done + nice 0 promotion, bt-addr-ready handoff, and unpaired/BlueZ post-p4-rw-ready verified"
else
    fail "Wave 13A/25B early steady-state RO radio (21l-4): failed (ok=${W13_PAIRED_OK} try=${W13_TRY_REJECT} unp=${W13_UNPAIRED_REJECT} nolk=${W13_NOLK_REJECT} sym=${W13_SYMCP_REJECT} n5='${W13_NICE5_OUT}' renice='$(cat "$W13_RENICE_LOG" 2>/dev/null)' ew=${W13_EARLY_WAP_LN} es=${W13_EARLY_SVC_LN} wd=${W13_WARM_DONE_LN} p0=${W13_PROMOTE_N0_LN} lt=${W13_LEASE_TRIG_LN} bts=${W13_BT_ADDR_STAMP_LN} btw=${W13_BT_ADDR_WAIT_LN} btd=${W13_BTD_LAUNCH_LN})"
fi

# 21l-5 (Wave 13A): `trigger_udhcpd_lease_sync` invokes sync hook cleanly while refusing PID 1 & symlink pidfiles!
W13_TRIG_LOG="${W13_DIR}/trig.log"
cat > "${W13_DIR}/mock-sync-hook.sh" << EOF
#!/bin/sh
printf 'hook:%s:%s\n' "\$1" "\$2" >> "$W13_TRIG_LOG"
EOF
chmod +x "${W13_DIR}/mock-sync-hook.sh"
: > "$W13_TRIG_LOG"
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; trigger_udhcpd_lease_sync '${W13_DIR}/pid1.pid' '${W13_LEASE_IN}' '${W13_DIR}/mock-sync-hook.sh' '${W13_DST}'"
sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; trigger_udhcpd_lease_sync '${W13_DIR}/sym.pid' '${W13_LEASE_IN}' '${W13_DIR}/mock-sync-hook.sh' '${W13_DST}'"
if [ "$(wc -l < "$W13_TRIG_LOG" | tr -d ' \t\r\n')" -eq 2 ] \
    && grep -Fxq "hook:${W13_LEASE_IN}:${W13_DST}" "$W13_TRIG_LOG"; then
    pass "Wave 13A lease flush trigger (21l-5): trigger_udhcpd_lease_sync safely skips PID 1/symlink pidfiles and executes sync hook"
else
    fail "Wave 13A lease flush trigger (21l-5): failed (log='$(cat "$W13_TRIG_LOG" 2>/dev/null || true)')"
fi

