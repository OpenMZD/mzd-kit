#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: 1 Hz Wi-Fi spike telemetry, incremental USB append & atomic driver_state validation.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 21v-4: High-res 1 Hz `wifi-1hz.jsonl` (all rows <=120s, spike + clean-exit + 30s heartbeat >120s,
#        exact 1 s deltas, Reverse pause/reset, incremental USB append) AND `telemetry.jsonl` `tx_bitrate` + `tx_q`!
W26_1HZ="${W26_DIR}/wifi1hz"
mkdir -p "${W26_1HZ}/wlcore/phy0/wlcore"
cat > "${W26_1HZ}/mock-iw.sh" << 'W26_IW1_EOF'
#!/bin/sh
if [ "$3" = "station" ]; then
    cat "${W26_IW_STA_FILE}" 2>/dev/null || true
fi
W26_IW1_EOF
chmod +x "${W26_1HZ}/mock-iw.sh"

# Extract pure telemetry & wifi-1hz helpers from drive-diag.sh for deterministic scripted timeline proof
awk '
    /^read_uptime\(\)/ { p = 1 }
    p && /^capture_adv7180\(\)/ { p = 0 }
    /^_sample_wifi_sta_and_wlcore\(\)/ { p = 1 }
    p && /^append_telemetry_sample\(\)/ { exit }
    p { print }
' "${INIT_DIR}/lib-diag-probes.sh" "${INIT_DIR}/lib-diag-telemetry.sh" > "${W26_1HZ}/wifi1hz-fns.sh"

W26_1HZ_RC=0
sh -c '
    set -eu
    CR=$(printf "\r")
    PROC_UPTIME_FILE="'"${W26_1HZ}/uptime"'"
    IW_CMD="'"${W26_1HZ}/mock-iw.sh"'"
    WLCORE_DEBUG_ROOT="'"${W26_1HZ}/wlcore"'"
    WIFI_1HZ_LOG="'"${W26_1HZ}/wifi-1hz.jsonl"'"
    WIFI_1HZ_WINDOW_S=120
    WIFI_1HZ_HB_S=30
    WIFI_1HZ_LOG_MAX_BYTES=4194304
    WIFI_1HZ_LOG_TRIM_KEEP_BYTES=3145728
    export W26_IW_STA_FILE="'"${W26_1HZ}/sta"'"
    . "'"${W26_1HZ}/wifi1hz-fns.sh"'"

    set_sample() {
        printf "%s %s\n" "$1" "$1" > "$PROC_UPTIME_FILE"
        printf "Station 02:00:5e:00:53:71 (on wlan0)\n  inactive time: %s ms\n  rx packets: %s\n  tx packets: %s\n  tx retries: %s\n  tx failed: %s\n  rx drop misc: 0\n  signal avg: -48 dBm\n  rx bitrate: 65.0 MBit/s MCS 7\n  tx bitrate: 52.0 MBit/s MCS 5\n" \
            "$6" "$5" "$2" "$3" "$4" > "$W26_IW_STA_FILE"
        printf "%s\n" "$7" > "'"${W26_1HZ}/wlcore/phy0/wlcore/retry_count"'"
        printf "%s\n" "$8" > "'"${W26_1HZ}/wlcore/phy0/wlcore/excessive_retries"'"
        printf "ap_fw_ps_map = %s\nsg_enabled = %s\ntx_blocks_available = 36\ntx_queue_count[0] = %s\ntx_queue_count[1] = 0\ntx_queue_count[2] = %s\ntx_queue_count[3] = 0\n" \
            "$9" "${10}" "${11}" "${12}" > "'"${W26_1HZ}/wlcore/phy0/wlcore/driver_state"'"
    }

    # u=10 (<=120s): initial baseline -> emit (all deltas 0)
    set_sample 10.00 1000 10 0 500 12 20 0 0x0 0 1 2
    append_wifi_1hz_sample
    # u=11 (<=120s): normal growth -> emit (dtx=100, dret=5)
    set_sample 11.00 1100 15 0 550 15 25 0 0x0 0 0 1
    append_wifi_1hz_sample
    # u=125 (>120s, quiet, 125-11>=30): quiet heartbeat -> emit
    set_sample 125.00 1200 16 0 600 10 26 0 0x0 0 0 0
    append_wifi_1hz_sample
    # u=126 (>120s, quiet with wide zero hex `0x0000`, 126-125<30): MUST BE SUPPRESSED (but updates prev counters!)
    set_sample 126.00 1300 17 0 650 10 27 0 0x0000 0 0 0
    append_wifi_1hz_sample
    # u=127 (>120s, SPIKE: dret=20 >= 15, ps=0xc, txq[2]=5): MUST EMIT with exact 1s dret=20!
    set_sample 127.00 1400 37 0 700 40 47 1 0xc 0 0 5
    append_wifi_1hz_sample
    # u=128 (>120s, clean recovery right after spike): MUST EMIT spike->clean boundary!
    set_sample 128.00 1500 38 0 750 10 48 1 0x0 0 0 0
    append_wifi_1hz_sample
    # u=129 (>120s, quiet again): MUST BE SUPPRESSED!
    set_sample 129.00 1600 39 0 800 10 49 1 0x0 0 0 0
    append_wifi_1hz_sample
    # u=159 (>120s, quiet, 159-128=31>=30): 30s quiet heartbeat -> MUST EMIT!
    set_sample 159.00 1700 40 0 850 10 50 1 0x0 0 0 0
    append_wifi_1hz_sample
    # Reverse reset test: clear prev then resume at u=160 -> dtx=0, dret=0 (no fake spike after Reverse!)
    _reset_wifi_1hz_prev
    set_sample 160.00 2500 90 0 1200 10 100 1 0x0 0 0 0
    append_wifi_1hz_sample
' || W26_1HZ_RC=$?

# Verify incremental USB append on wifi-1hz.jsonl preserves inode across two flushes!
W26_INC="${W26_DIR}/inc"
mkdir -p "${W26_INC}/usb" "${W26_INC}/logs" "${W26_INC}/run" "${W26_INC}/stage" "${W26_INC}/offsets"
: > "${W26_INC}/usb/MZD_DRIVE_DIAG"
printf '0\n' > "${W26_INC}/rev"
printf '0\n' > "${W26_INC}/gpio43"
printf '20.00 40.00\n' > "${W26_INC}/proc-uptime"
_w26_inc_flush() {
    MZD_CMUBOOT_LOCK_DIR="${W26_INC}/lock" \
    MZD_USB_FAT32_LOCK="${W26_INC}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W26_INC}/stage" \
    MZD_DIAG_RUN_DIR="${W26_INC}/run" \
    MZD_DIAG_SESSION_FILE="${W26_INC}/run/diag-boot-id" \
    MZD_DIAG_OFFSETS_DIR="${W26_INC}/offsets" \
    MZD_DIAG_LOG_SRC_DIR="${W26_INC}/logs" \
    MZD_DIAG_ADV_LOG="${W26_INC}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W26_INC}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W26_INC}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W26_INC}/telem.jsonl" \
    MZD_DIAG_WIFI_1HZ_LOG="${W26_INC}/wifi-1hz.jsonl" \
    MZD_DIAG_WLCORE_POST90="${W26_INC}/post90.txt" \
    MZD_DIAG_REVERSE_FILE="${W26_INC}/rev" \
    MZD_DIAG_GPIO43_FILE="${W26_INC}/gpio43" \
    MZD_DIAG_SHM_CAM="${W26_INC}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W26_INC}/proc-uptime" \
    MZD_DIAG_IW_CMD="${W26_BT}/mock-iw.sh" \
    MZD_DIAG_WLCORE_ROOT="${W26_BT}/wlcore" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W26_INC}/usb" --once >/dev/null 2>&1
}
_w26_inc_flush
W26_INC_FILE="${W26_INC}/usb/mzd-drive-logs/boot-001/wifi-1hz.jsonl"
W26_INC_INO1=$(stat -c '%i' "$W26_INC_FILE" 2>/dev/null || stat -f '%i' "$W26_INC_FILE")
W26_INC_L1=$(wc -l < "$W26_INC_FILE" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
_w26_inc_flush
W26_INC_INO2=$(stat -c '%i' "$W26_INC_FILE" 2>/dev/null || stat -f '%i' "$W26_INC_FILE")
W26_INC_L2=$(wc -l < "$W26_INC_FILE" 2>/dev/null | tr -d ' \t\r\n' || echo 0)

W26_JSON_OK=0
if python3 - "${W26_1HZ}/wifi-1hz.jsonl" "${W26_BT}/usb/mzd-drive-logs/latest/telemetry.jsonl" << 'PYEOF'
import json, sys

rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
req_keys = {
    "u", "rssi", "rx_br", "tx_br", "tx", "ret", "fail", "rx", "rdrop", "inact",
    "wl_ret", "wl_exc", "ps", "sg", "txblk", "txq", "dtx", "dret", "dfail",
    "drx", "dwl_ret", "dwl_exc",
}
for r in rows:
    assert req_keys == set(r.keys()), f"key mismatch: {set(r.keys()) ^ req_keys}"

ups = [r["u"] for r in rows]
# Expected emitted uptimes: 10, 11, 125 (hb), 127 (spike), 128 (spike->clean), 159 (hb); 126, 129, 160 suppressed!
assert ups == [10.0, 11.0, 125.0, 127.0, 128.0, 159.0], f"unexpected emitted uptimes: {ups}"
assert rows[0]["dtx"] == 0 and rows[0]["dret"] == 0 and rows[0]["txq"] == [1, 0, 2, 0]
assert rows[0]["tx_br"] == "52.0 MBit/s MCS 5"
assert rows[1]["dtx"] == 100 and rows[1]["dret"] == 5
assert rows[3]["dret"] == 20 and rows[3]["dwl_exc"] == 1 and rows[3]["ps"] == "0xc" and rows[3]["txq"] == [0, 0, 5, 0]
assert rows[4]["dret"] == 1 and rows[4]["ps"] == "0x0"

telem_rows = [json.loads(l) for l in open(sys.argv[2]) if l.strip()]
t = telem_rows[-1]
assert t["tx_bitrate"] == "52.0 MBit/s MCS 5", t.get("tx_bitrate")
assert t["tx_q"] == [1, 2, 3, 4], t.get("tx_q")
PYEOF
then
    W26_JSON_OK=1
fi

if [ "$W26_1HZ_RC" -eq 0 ] && [ "$W26_JSON_OK" -eq 1 ] \
    && [ -n "$W26_INC_INO1" ] && [ "$W26_INC_INO1" = "$W26_INC_INO2" ] \
    && [ "$W26_INC_L1" -eq 1 ] && [ "$W26_INC_L2" -eq 2 ]; then
    pass "Wave 26 1Hz Wi-Fi spike telemetry & telemetry.jsonl upgrades (21v-4): <=120s full + >120s spike/recovery/30s-hb + Reverse delta reset + incremental USB append + tx_bitrate/tx_q verified"
else
    fail "Wave 26 1Hz Wi-Fi spike telemetry & telemetry.jsonl upgrades (21v-4): failed (rc=${W26_1HZ_RC} json=${W26_JSON_OK} ino=${W26_INC_INO1}/${W26_INC_INO2} lines=${W26_INC_L1}/${W26_INC_L2})"
fi

# 21v-5: Wave 27 atomic `driver_state` validation: rejects torn `ap_fw_ps_map=00x`/`0x` and
#        malformed/missing `tx_queue_count[0..3]` (`None`, `-1`, missing) -> strict JSON `null`
#        (zero false spikes >120s), while valid `0x0`/`0xc` + `tx_queue_count[0..3]` parse cleanly!
W27_DS="${W26_DIR}/w27-driver-state"
mkdir -p "${W27_DS}/wlcore/phy0/wlcore"
W27_DS_RC=0
sh -c '
    set -eu
    CR=$(printf "\r")
    PROC_UPTIME_FILE="'"${W27_DS}/uptime"'"
    IW_CMD="'"${W26_1HZ}/mock-iw.sh"'"
    WLCORE_DEBUG_ROOT="'"${W27_DS}/wlcore"'"
    WIFI_1HZ_LOG="'"${W27_DS}/wifi-1hz.jsonl"'"
    WIFI_1HZ_WINDOW_S=120
    WIFI_1HZ_HB_S=30
    WIFI_1HZ_LOG_MAX_BYTES=4194304
    WIFI_1HZ_LOG_TRIM_KEEP_BYTES=3145728
    export W26_IW_STA_FILE="'"${W27_DS}/sta"'"
    . "'"${W26_1HZ}/wifi1hz-fns.sh"'"

    printf "Station 02:00:5e:00:53:71 (on wlan0)\n  inactive time: 10 ms\n  rx packets: 100\n  tx packets: 200\n  tx retries: 0\n  tx failed: 0\n  rx drop misc: 0\n  signal avg: -45 dBm\n  rx bitrate: 65.0 MBit/s MCS 7\n  tx bitrate: 65.0 MBit/s MCS 7\n" > "$W26_IW_STA_FILE"
    printf "0\n" > "'"${W27_DS}/wlcore/phy0/wlcore/retry_count"'"
    printf "0\n" > "'"${W27_DS}/wlcore/phy0/wlcore/excessive_retries"'"

    # Sample 1 (u=10s <= 120s): torn ap_fw_ps_map=00x, tx_queue_count[0]=None, [1]=-3, [2] missing, [3]=05
    printf "10.00 10.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS1'\''
ap_fw_ps_map = 00x
sg_enabled = 0
recovery_count = 0
tx_blocks_available = 33
tx_queue_count[0] = None
tx_queue_count[1] = -3
tx_queue_count[3] = 05
DS1
    append_wifi_1hz_sample

    # Sample 2 (u=11s <= 120s): truncated ap_fw_ps_map=0x and torn sg_enabled=abc -> both null!
    printf "11.00 11.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS2'\''
ap_fw_ps_map = 0x
sg_enabled = abc
recovery_count = -1
tx_blocks_available = 0x10
tx_queue_count[0] = 0
tx_queue_count[1] = 1
tx_queue_count[2] = 2
tx_queue_count[3] = 3
DS2
    append_wifi_1hz_sample

    # Sample 3 (u=125s > 120s, first heartbeat): valid ap_fw_ps_map=0x0 -> emits clean row
    printf "125.00 125.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS3'\''
ap_fw_ps_map = 0x0
sg_enabled = 0
recovery_count = 0
tx_blocks_available = 33
tx_queue_count[0] = 0
tx_queue_count[1] = 0
tx_queue_count[2] = 0
tx_queue_count[3] = 0
DS3
    append_wifi_1hz_sample

    # Sample 4 (u=126s > 120s, torn ap_fw_ps_map=00x): MUST NOT false-trigger spike!
    printf "126.00 126.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS4'\''
ap_fw_ps_map = 00x
sg_enabled = 0
recovery_count = 0
tx_blocks_available = 33
tx_queue_count[0] = 0
tx_queue_count[1] = 0
tx_queue_count[2] = 0
tx_queue_count[3] = 0
DS4
    append_wifi_1hz_sample

    # Sample 5 (u=127s > 120s, valid ap_fw_ps_map=0xc): MUST trigger spike with ps="0xc"!
    printf "127.00 127.00\n" > "$PROC_UPTIME_FILE"
    cat > "'"${W27_DS}/wlcore/phy0/wlcore/driver_state"'" << '\''DS5'\''
ap_fw_ps_map = 0xc
sg_enabled = 0
recovery_count = 1
tx_blocks_available = 28
tx_queue_count[0] = 0
tx_queue_count[1] = 2
tx_queue_count[2] = 4
tx_queue_count[3] = 0
DS5
    append_wifi_1hz_sample
' || W27_DS_RC=$?

W27_DS_JSON_OK=0
if python3 - "${W27_DS}/wifi-1hz.jsonl" << 'PYEOF'
import json, sys

rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
ups = [r["u"] for r in rows]
# u=126 with torn 00x MUST be suppressed (no false spike)!
assert ups == [10.0, 11.0, 125.0, 127.0], f"unexpected uptimes: {ups}"
assert rows[0]["ps"] is None, rows[0]
assert rows[0]["txq"] == [None, None, None, 5], rows[0]
assert rows[1]["ps"] is None and rows[1]["sg"] is None and rows[1]["txblk"] is None, rows[1]
assert rows[1]["txq"] == [0, 1, 2, 3], rows[1]
assert rows[2]["ps"] == "0x0" and rows[2]["txq"] == [0, 0, 0, 0], rows[2]
assert rows[3]["ps"] == "0xc" and rows[3]["txblk"] == 28 and rows[3]["txq"] == [0, 2, 4, 0], rows[3]
PYEOF
then
    W27_DS_JSON_OK=1
fi

if [ "$W27_DS_RC" -eq 0 ] && [ "$W27_DS_JSON_OK" -eq 1 ]; then
    pass "Wave 27 atomic driver_state validation (21v-5): rejects torn ap_fw_ps_map=00x/0x and bad/missing tx_queue_count to strict JSON null (0 false spikes), parses valid 0x0/0xc + txq[0..3]"
else
    fail "Wave 27 atomic driver_state validation (21v-5): failed (rc=${W27_DS_RC} json=${W27_DS_JSON_OK})"
fi

