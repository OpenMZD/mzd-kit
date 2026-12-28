#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Opt-In Quiet 2.4 GHz Wi-Fi Channel Selection (`select_quiet_wifi_channel`).

# Score 2.4 GHz non-overlapping Wi-Fi channels (1=2412, 6=2437, 11=2462 MHz) from full
# `iw dev <if> scan` text using linear signal-power interference summation (zero libm
# dependency for BusyBox awk) with exact ±20 MHz channel overlap weighting (`|df| <= 20 MHz`)
# and deterministic tie-break 11 -> 1 -> 6 (off Apple 2.4 GHz AWDL
# social Ch 6; Ch 11 + interworking=1 + mmc1=CPU0).
# Usage: select_quiet_wifi_channel [scan_file]   (reads stdin when scan_file omitted)
# Output: selected=<1|6|11> ch1=<count>/<max_dbm|none> ch6=<count>/<max_dbm|none> ch11=<count>/<max_dbm|none>
select_quiet_wifi_channel() {
    sq_src="${1:-}"
    sq_awk='
        BEGIN {
            m[0]=100; m[1]=126; m[2]=158; m[3]=200; m[4]=251;
            m[5]=316; m[6]=398; m[7]=501; m[8]=631; m[9]=794;
            cands[1]=1;  cfreq[1]=2412;
            cands[2]=6;  cfreq[6]=2437;
            cands[3]=11; cfreq[11]=2462;
            for (k = 1; k <= 3; k++) {
                c = cands[k]
                score[c] = 0
                cnt[c] = 0
                has_max[c] = 0
                max_dbm[c] = -200
            }
            in_bss = 0
            freq_mhz = 0
            ds_ch = 0
            sig = -95
            has_sig = 0
        }
        function flush_bss(    eff_freq, db, dec, rem, p, i, k, c, df) {
            if (!in_bss) return
            eff_freq = (ds_ch >= 1 && ds_ch <= 13) ? (2407 + ds_ch * 5) : freq_mhz
            if (eff_freq < 2412 || eff_freq > 2472) return
            db = int(sig + 100.5)
            if (db < 0) db = 0
            if (db > 90) db = 90
            dec = int(db / 10)
            rem = db - dec * 10
            p = m[rem]
            for (i = 0; i < dec; i++) p = p * 10
            for (k = 1; k <= 3; k++) {
                c = cands[k]
                df = eff_freq - cfreq[c]
                if (df < 0) df = -df
                if (df <= 20) {
                    score[c] += p * (25.0 - df) / 25.0
                    cnt[c]++
                    if (has_sig && (!has_max[c] || sig > max_dbm[c])) {
                        max_dbm[c] = sig
                        has_max[c] = 1
                    }
                }
            }
        }
        /^BSS[[:space:]]+/ {
            flush_bss()
            in_bss = 1
            freq_mhz = 0
            ds_ch = 0
            sig = -95
            has_sig = 0
            next
        }
        in_bss && /^[[:space:]]*freq:[[:space:]]*[0-9]+/ {
            f = $0
            sub(/^[[:space:]]*freq:[[:space:]]*/, "", f)
            sub(/[^0-9.].*$/, "", f)
            fv = int(f + 0.5)
            if (fv >= 2412 && fv <= 2472) {
                freq_mhz = fv
            }
            next
        }
        in_bss && /^[[:space:]]*DS Parameter set:[[:space:]]*channel[[:space:]]+[0-9]+/ {
            d = $0
            sub(/.*channel[[:space:]]+/, "", d)
            sub(/[^0-9].*$/, "", d)
            dv = d + 0
            if (dv >= 1 && dv <= 13) ds_ch = dv
            next
        }
        in_bss && /^[[:space:]]*\*[[:space:]]*primary channel:[[:space:]]*[0-9]+/ {
            d = $0
            sub(/.*primary channel:[[:space:]]*/, "", d)
            sub(/[^0-9].*$/, "", d)
            dv = d + 0
            if (dv >= 1 && dv <= 13) ds_ch = dv
            next
        }
        in_bss && /^[[:space:]]*signal:[[:space:]]*-?[0-9]+/ {
            s = $0
            sub(/^[[:space:]]*signal:[[:space:]]*/, "", s)
            sub(/[^0-9.-].*$/, "", s)
            sig = s + 0
            has_sig = 1
            next
        }
        END {
            flush_bss()
            best = 11
            best_score = score[11]
            if (score[1] < best_score) {
                best = 1
                best_score = score[1]
            }
            if (score[6] < best_score) {
                best = 6
                best_score = score[6]
            }
            s1  = cnt[1]  "/" (has_max[1]  ? sprintf("%.0f", max_dbm[1])  : "none")
            s6  = cnt[6]  "/" (has_max[6]  ? sprintf("%.0f", max_dbm[6])  : "none")
            s11 = cnt[11] "/" (has_max[11] ? sprintf("%.0f", max_dbm[11]) : "none")
            printf "selected=%d ch1=%s ch6=%s ch11=%s\n", best, s1, s6, s11
        }
    '
    if [ -n "$sq_src" ]; then
        if [ -f "$sq_src" ] && [ -r "$sq_src" ]; then
            awk "$sq_awk" "$sq_src" 2>/dev/null || echo "selected=11 ch1=0/none ch6=0/none ch11=0/none"
        else
            echo "selected=11 ch1=0/none ch6=0/none ch11=0/none"
        fi
    else
        awk "$sq_awk" 2>/dev/null || echo "selected=11 ch1=0/none ch6=0/none ch11=0/none"
    fi
}
