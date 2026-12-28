#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Safety Gates [10/20], [11/20], [17/20], [18/20], [19/20]: Static production
# source audits (GLSL ES 1.00 / GC2000, DRM /dev/dri/card0 & /dev/mem & RFC 8032,
# unreaped Command::spawn(), C/C++ system()/popen(), and Instant::now() - ban).

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  echo "Error: $(basename "${BASH_SOURCE[0]}") must be sourced by scripts/check-safety-invariants.sh" >&2
  exit 1
fi

ensure_rs_prod_list() {
  if [[ "${RS_PROD_LIST_READY:-0}" -eq 0 ]]; then
    if [[ ${#SRC_SCAN_DIRS[@]} -gt 0 ]]; then
      RS_PROD_LIST="$(find "${SRC_SCAN_DIRS[@]}" -type f -name "*.rs" \
        ! -path "*/tests/*" ! -name "tests.rs" ! -name "*_tests.rs" | sort)"
    else
      RS_PROD_LIST=""
    fi
    RS_PROD_LIST_READY=1
  fi
}

gate_10_glsl_shader_hygiene() {
  echo "[10/20] GLSL ES 1.00 / Vivante GC2000 shader hygiene"
  local -a shader_candidates=()
  local raw_shader_list="" f sf rel is_rs report rline glsl_issues=0 glsl_shaders_scanned=0
  if [[ ${#SRC_SCAN_DIRS[@]} -gt 0 ]]; then
    raw_shader_list="$(find "${SRC_SCAN_DIRS[@]}" -type f \
      \( -name "*.rs" -o -name "*.glsl" -o -name "*.frag" -o -name "*.vert" \) \
      ! -path "*/tests/*" ! -name "tests.rs" | sort)"
  fi
  if [[ -n "${raw_shader_list}" ]]; then
    while IFS= read -r f; do
      [[ -z "${f}" ]] && continue
      if grep -qE 'gl_FragColor|gl_Position' "${f}"; then
        shader_candidates+=("${f}")
      fi
    done <<< "${raw_shader_list}"
  fi
  if [[ ${#shader_candidates[@]} -eq 0 ]]; then
    pass "0 GLSL shader files in current tree (GC2000 gate armed for mzdd/sdk shaders)"
    return 0
  fi

  for sf in "${shader_candidates[@]}"; do
    rel="${sf#"${ROOT_DIR}/"}"
    is_rs=0
    [[ "${sf}" == *.rs ]] && is_rs=1
    report="$(awk -v is_rs="${is_rs}" '
      BEGIN { in_rs_bc = 0; test_attr_pending = 0; in_test_block = 0; test_brace_depth = 0; in_raw = 0; raw_hashes = 0; in_norm_str = 0; cur_str = ""; cur_start_ln = 0; shader_count = 0 }
      function strip_glsl_comments(src,    out, i, n, ch, nxt, in_bc, in_lc) {
        out = ""; n = length(src); in_bc = 0; in_lc = 0
        for (i = 1; i <= n; i++) {
          ch = substr(src, i, 1); nxt = (i < n) ? substr(src, i + 1, 1) : ""
          if (in_bc) { if (ch == "*" && nxt == "/") { in_bc = 0; i++ } else if (ch == "\n") out = out "\n" }
          else if (in_lc) { if (ch == "\n") { in_lc = 0; out = out "\n" } }
          else if (ch == "/" && nxt == "*") { in_bc = 1; i++ }
          else if (ch == "/" && nxt == "/") { in_lc = 1; i++ }
          else out = out ch
        }
        return out
      }
      function check_glsl_body(start_ln, raw_body,    clean, lines, n, i, l, ln, rest, m, args, a, b, num_re) {
        clean = strip_glsl_comments(raw_body)
        if (clean !~ /gl_FragColor|gl_Position/) return
        shader_count++
        if ((clean ~ /samplerExternalOES/) && (clean !~ /#extension[[:space:]]+GL_OES_EGL_image_external[[:space:]]*:[[:space:]]*(require|enable)/)) {
          printf "ERR:%d:samplerExternalOES used without #extension GL_OES_EGL_image_external\n", start_ln
        }
        num_re = "-?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)"
        n = split(clean, lines, "\n")
        for (i = 1; i <= n; i++) {
          l = lines[i]; ln = start_ln + i - 1
          if (l ~ /OES_standard_derivatives/) printf "ERR:%d:forbidden OES_standard_derivatives (GC2000 unsupported)\n", ln
          if (l ~ /(^|[^A-Za-z0-9_])(fwidth|dFdx|dFdy)[[:space:]]*\(/) printf "ERR:%d:forbidden derivative builtin\n", ln
          if (l ~ /#version[[:space:]]+(300|310|320|130|140|150|330|4[0-9][0-9])/) printf "ERR:%d:non-GLSL-ES-1.00 #version\n", ln
          if (l ~ /(^|[^A-Za-z0-9_])pow[[:space:]]*\(/) printf "ERR:%d:forbidden pow() in GLSL ES 1.00\n", ln
          rest = l
          while (match(rest, "smoothstep[[:space:]]*\\([[:space:]]*" num_re "[[:space:]]*,[[:space:]]*" num_re "[[:space:]]*,")) {
            m = substr(rest, RSTART, RLENGTH); rest = substr(rest, RSTART + RLENGTH)
            sub(/^smoothstep[[:space:]]*\([[:space:]]*/, "", m); sub(/,$/, "", m)
            split(m, args, ","); gsub(/[[:space:]]/, "", args[1]); gsub(/[[:space:]]/, "", args[2])
            a = args[1] + 0.0; b = args[2] + 0.0
            if (a >= b) printf "ERR:%d:inverted smoothstep(%s, %s, ...)\n", ln, args[1], args[2]
          }
        }
      }
      {
        if (is_rs == 0) { cur_str = cur_str $0 "\n"; next }
        line = $0
        if (!in_raw && !in_norm_str && !in_rs_bc && !in_test_block && match(line, /^[[:space:]]*#\[cfg\(test\)\]/)) {
          test_attr_pending = 1; line = substr(line, RSTART + RLENGTH)
        }
        n = length(line); i = 1
        while (i <= n) {
          ch = substr(line, i, 1); nxt = (i < n) ? substr(line, i + 1, 1) : ""
          if (in_raw) {
            if (ch == "\"") {
              ok_close = 1
              for (h = 1; h <= raw_hashes; h++) { if (i + h > n || substr(line, i + h, 1) != "#") { ok_close = 0; break } }
              if (ok_close) { if (!in_test_block) check_glsl_body(cur_start_ln, cur_str); cur_str = ""; in_raw = 0; i += 1 + raw_hashes; continue }
            }
            cur_str = cur_str ch; i++; continue
          }
          if (in_norm_str) {
            if (ch == "\\" && i < n) { esc = substr(line, i + 1, 1); cur_str = cur_str (esc == "n" ? "\n" : esc); i += 2; continue }
            if (ch == "\"") { if (!in_test_block) check_glsl_body(cur_start_ln, cur_str); cur_str = ""; in_norm_str = 0; i++; continue }
            cur_str = cur_str ch; i++; continue
          }
          if (in_rs_bc) { if (ch == "*" && nxt == "/") { in_rs_bc = 0; i += 2 } else { i++ }; continue }
          if (ch == "/" && nxt == "/") break
          if (ch == "/" && nxt == "*") { in_rs_bc = 1; i += 2; continue }
          if (test_attr_pending) {
            if (ch == "{") { test_attr_pending = 0; in_test_block = 1; test_brace_depth = 1; i++; continue }
            else if (ch == ";") { test_attr_pending = 0; i++; continue }
          } else if (in_test_block) {
            if (ch == "{") test_brace_depth++
            else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
          }
          if (ch == "r") {
            prev_ch = (i > 1) ? substr(line, i - 1, 1) : ""
            if (prev_ch !~ /[A-Za-z0-9_]/) {
              j = i + 1; while (j <= n && substr(line, j, 1) == "#") j++
              if (j <= n && substr(line, j, 1) == "\"") {
                in_raw = 1; raw_hashes = j - (i + 1); cur_str = ""; cur_start_ln = NR; i = j + 1; continue
              }
            }
          }
          if (ch == "\"") { in_norm_str = 1; cur_str = ""; cur_start_ln = NR; i++; continue }
          i++
        }
        if (in_raw) cur_str = cur_str "\n"
      }
      END {
        if (is_rs == 0 && length(cur_str) > 0) check_glsl_body(1, cur_str)
        printf "COUNT:%d\n", shader_count
      }
    ' "${sf}")"
    while IFS= read -r rline; do
      [[ -z "${rline}" ]] && continue
      case "${rline}" in
        COUNT:*) glsl_shaders_scanned=$((glsl_shaders_scanned + ${rline#COUNT:})) ;;
        ERR:*) fail "GLSL violation in ${rel}: ${rline#ERR:}"; glsl_issues=$((glsl_issues + 1)) ;;
      esac
    done <<< "${report}"
  done
  if [[ ${glsl_issues} -eq 0 ]]; then
    pass "All ${glsl_shaders_scanned} production GLSL shader(s) across ${#shader_candidates[@]} file(s) obey GLSL ES 1.00 & GC2000 rules"
  fi
}

gate_11_drm_devmem_rfc8032() {
  echo "[11/20] Strict DRM node discovery (zero /dev/dri/card0), zero unauthorized /dev/mem & zero RFC 8032 prod keys"
  local card0_hits=0 devmem_hits=0 rfc8032_hits=0 src_scanned=0
  local src_list="" src rel is_rs hits hit rest ln
  if [[ ${#SRC_SCAN_DIRS[@]} -gt 0 ]]; then
    src_list="$(find "${SRC_SCAN_DIRS[@]}" -type f \
      \( -name "*.rs" -o -name "*.c" -o -name "*.cpp" -o -name "*.h" \) \
      ! -path "*/tests/*" ! -name "tests.rs" ! -name "*_tests.rs" ! -name "test_*.c" ! -name "test_*.cpp" | sort)"
  fi
  if [[ -z "${src_list}" ]]; then
    fail "Fail-closed: 0 production source files found in [11/20]"
    return 0
  fi

  while IFS= read -r src; do
    [[ -z "${src}" ]] && continue
    src_scanned=$((src_scanned + 1))
    rel="${src#"${ROOT_DIR}/"}"
    is_rs=0
    [[ "${src}" == *.rs ]] && is_rs=1
    hits="$(awk -v is_rs="${is_rs}" '
      BEGIN { in_bc = 0; test_attr_pending = 0; in_test_block = 0; test_brace_depth = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) {
            idx = index(line, "*/")
            if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_bc = 0 }
          } else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (is_rs == 1 && !in_test_block && match(out, /^[[:space:]]*#\[cfg\(test\)\]/)) {
          test_attr_pending = 1; out = substr(out, RSTART + RLENGTH)
        }
        if (is_rs == 1 && (test_attr_pending || in_test_block)) {
          n = length(out); in_q = 0
          for (i = 1; i <= n; i++) {
            ch = substr(out, i, 1)
            if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
            if (ch == "\"") { in_q = 1; continue }
            if (test_attr_pending) {
              if (ch == "{") { test_attr_pending = 0; in_test_block = 1; test_brace_depth = 1 }
              else if (ch == ";") { test_attr_pending = 0 }
            } else if (in_test_block) {
              if (ch == "{") test_brace_depth++
              else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
            }
          }
          next
        }
        if (out ~ /"\/dev\/dri\/card0"/) printf "CARD0:%d:%s\n", NR, out
        if (out ~ /"\/dev\/mem"/) printf "DEVMEM:%d:%s\n", NR, out
        low = tolower(out)
        if (low ~ /(9d61b19deffd5a60|d75a980182b10ab7|4ccd089b28ff96da|3d4017c3e843895a|c5aa8df43f9f837b|fc51cd8e6218a1a3)/) {
          printf "RFC8032:%d:%s\n", NR, out
        }
      }
    ' "${src}")"
    if [[ -n "${hits}" ]]; then
      while IFS= read -r hit; do
        case "${hit}" in
          CARD0:*)
            rest="${hit#CARD0:}"; fail "Forbidden hardcoded /dev/dri/card0 in ${rel}:${rest%%:*}"
            card0_hits=$((card0_hits + 1)) ;;
          DEVMEM:*)
            rest="${hit#DEVMEM:}"; ln="${rest%%:*}"
            case "${rel}" in
              boot/crates/mzd-carrier/src/platform/mod.rs|boot/crates/mzd-carrier/src/platform/devmem.rs|boot/crates/mzd-carrier/src/platform/wdog.rs|mzdd/crates/mzd-hal-*/*) ;;
              *)
                fail "Forbidden /dev/mem access outside Layer-0 carrier stager / Layer-1 board HAL in ${rel}:${ln}"
                devmem_hits=$((devmem_hits + 1)) ;;
            esac ;;
          RFC8032:*)
            rest="${hit#RFC8032:}"; fail "Forbidden RFC 8032 TV#1..#3 hex key in production source ${rel}:${rest%%:*}"
            rfc8032_hits=$((rfc8032_hits + 1)) ;;
        esac
      done <<< "${hits}"
    fi
  done <<< "${src_list}"
  if [[ ${card0_hits} -eq 0 ]]; then
    pass "Zero hardcoded /dev/dri/card0 call sites across ${src_scanned} production source file(s)"
  fi
  if [[ ${devmem_hits} -eq 0 ]]; then
    pass "Zero unauthorized /dev/mem accesses across ${src_scanned} production source file(s)"
  fi
  if [[ ${rfc8032_hits} -eq 0 ]]; then
    pass "Zero RFC 8032 TV#1..#3 hex keys across ${src_scanned} production source file(s)"
  fi
}

gate_17_unreaped_spawn() {
  echo "[17/20] Unreaped Command::spawn() guard across production Rust crates"
  ensure_rs_prod_list
  local spawn_issues=0 spawn_files_checked=0 rsf rel spawn_verdict
  if [[ -z "${RS_PROD_LIST}" ]]; then
    fail "Fail-closed: 0 production .rs files found in [17/20]"
    return 0
  fi

  while IFS= read -r rsf; do
    [[ -z "${rsf}" ]] && continue
    rel="${rsf#"${ROOT_DIR}/"}"
    spawn_verdict="$(awk '
      BEGIN { in_bc = 0; test_attr_pending = 0; test_paren_depth = 0; in_test_block = 0; test_brace_depth = 0; has_cmd = 0; spawn_ln = 0; discarded_ln = 0; discard_stmt = 0; has_reaper = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) { idx = index(line, "*/"); if (idx == 0) line = ""; else { line = substr(line, idx + 2); in_bc = 0 } }
          else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (!in_test_block && match(out, /^[[:space:]]*#\[cfg\(test\)\]/)) { test_attr_pending = 1; test_paren_depth = 0; out = substr(out, RSTART + RLENGTH) }
        if (test_attr_pending || in_test_block) {
          n = length(out); in_q = 0
          for (i = 1; i <= n; i++) {
            ch = substr(out, i, 1)
            if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
            if (ch == "\"") { in_q = 1; continue }
            if (test_attr_pending) {
              if (ch == "(" || ch == "[" || ch == "<") test_paren_depth++
              else if ((ch == ")" || ch == "]" || ch == ">") && test_paren_depth > 0) test_paren_depth--
              else if (ch == "{") { test_attr_pending = 0; test_paren_depth = 0; in_test_block = 1; test_brace_depth = 1 }
              else if (ch == ";" || (ch == "," && test_paren_depth == 0)) { test_attr_pending = 0; test_paren_depth = 0 }
            } else if (in_test_block) {
              if (ch == "{") test_brace_depth++
              else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
            }
          }
          next
        }
        if (out ~ /Command::new[[:space:]]*\(/) has_cmd = 1
        if (out ~ /(^|[^A-Za-z0-9_])let[[:space:]]+_[[:space:]]*=/) discard_stmt = 1
        if (out ~ /\.spawn[[:space:]]*\([[:space:]]*\)/) {
          if (spawn_ln == 0) spawn_ln = NR
          if (discard_stmt || out ~ /let[[:space:]]+_[[:space:]]*=.*\.spawn[[:space:]]*\([[:space:]]*\)/) { if (discarded_ln == 0) discarded_ln = NR }
        }
        if (discard_stmt && out ~ /;/) discard_stmt = 0
        if (out ~ /(\.wait[[:space:]]*\(|\.try_wait[[:space:]]*\(|\.wait_with_output[[:space:]]*\(|waitpid[[:space:]]*\()/) has_reaper = 1
      }
      END {
        if (has_cmd && spawn_ln > 0) {
          if (discarded_ln > 0) printf "DISCARD:%d\n", discarded_ln
          else if (!has_reaper) printf "UNREAPED:%d\n", spawn_ln
          else printf "OK:%d\n", spawn_ln
        }
      }
    ' "${rsf}")"
    case "${spawn_verdict}" in
      OK:*) spawn_files_checked=$((spawn_files_checked + 1)) ;;
      DISCARD:*) fail "Discarded Command::spawn() Child handle in ${rel}:${spawn_verdict#DISCARD:}"; spawn_issues=$((spawn_issues + 1)) ;;
      UNREAPED:*) fail "Unreaped Command::spawn() in ${rel}:${spawn_verdict#UNREAPED:}"; spawn_issues=$((spawn_issues + 1)) ;;
    esac
  done <<< "${RS_PROD_LIST}"
  if [[ ${spawn_issues} -eq 0 ]]; then
    pass "All ${spawn_files_checked} production file(s) using Command::spawn() explicitly reap children (0 unreaped/discarded)"
  fi
}

gate_18_daemon_c_system_popen() {
  echo "[18/20] Clean-room C/C++ daemon static audit (zero system()/popen())"
  local daemon_c_issues=0 daemon_c_count=0 cf rel c_bad
  if [[ ! -d "${ROOT_DIR}/bsp/daemons" ]]; then
    pass "No bsp/daemons directory present (skipped)"
    return 0
  fi

  while IFS= read -r cf; do
    [[ -z "${cf}" ]] && continue
    daemon_c_count=$((daemon_c_count + 1))
    rel="${cf#"${ROOT_DIR}/"}"
    c_bad="$(awk '
      BEGIN { in_bc = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) { idx = index(line, "*/"); if (idx == 0) line = ""; else { line = substr(line, idx + 2); in_bc = 0 } }
          else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (out ~ /(^|[^A-Za-z0-9_])(system|popen)[[:space:]]*\(/) printf "%d:%s\n", NR, out
      }
    ' "${cf}")"
    if [[ -n "${c_bad}" ]]; then
      fail "Forbidden system()/popen() call in ${rel}:${c_bad%%:*} (use fixed-argv execv!)"
      daemon_c_issues=$((daemon_c_issues + 1))
    fi
  done < <(find "${ROOT_DIR}/bsp/daemons" -type f \( -name "*.c" -o -name "*.cpp" -o -name "*.h" \) ! -name "test_*" | sort)
  if [[ ${daemon_c_issues} -eq 0 ]]; then
    pass "All ${daemon_c_count} C/C++ daemon source/header file(s) contain zero system()/popen() calls"
  fi
}

gate_19_instant_now_sub() {
  echo "[19/20] Production Rust Instant::now() - subtraction panic ban"
  ensure_rs_prod_list
  local instant_sub_issues=0 instant_files_scanned=0 rsf rel inst_hits hit
  if [[ -z "${RS_PROD_LIST}" ]]; then
    fail "Fail-closed: 0 production .rs files found in [19/20]"
    return 0
  fi

  while IFS= read -r rsf; do
    [[ -z "${rsf}" ]] && continue
    instant_files_scanned=$((instant_files_scanned + 1))
    rel="${rsf#"${ROOT_DIR}/"}"
    inst_hits="$(awk '
      BEGIN { in_bc = 0; test_attr_pending = 0; test_paren_depth = 0; in_test_block = 0; test_brace_depth = 0; prev_ended_now = 0 }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_bc) { idx = index(line, "*/"); if (idx == 0) line = ""; else { line = substr(line, idx + 2); in_bc = 0 } }
          else {
            idx_lc = index(line, "//"); idx_bc = index(line, "/*")
            if (idx_lc > 0 && (idx_bc == 0 || idx_lc < idx_bc)) { out = out substr(line, 1, idx_lc - 1); line = "" }
            else if (idx_bc > 0) { out = out substr(line, 1, idx_bc - 1); line = substr(line, idx_bc + 2); in_bc = 1 }
            else { out = out line; line = "" }
          }
        }
        if (!in_test_block && match(out, /^[[:space:]]*#\[cfg\(test\)\]/)) { test_attr_pending = 1; test_paren_depth = 0; out = substr(out, RSTART + RLENGTH) }
        if (test_attr_pending || in_test_block) {
          n = length(out); in_q = 0
          for (i = 1; i <= n; i++) {
            ch = substr(out, i, 1)
            if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
            if (ch == "\"") { in_q = 1; continue }
            if (test_attr_pending) {
              if (ch == "(" || ch == "[" || ch == "<") test_paren_depth++
              else if ((ch == ")" || ch == "]" || ch == ">") && test_paren_depth > 0) test_paren_depth--
              else if (ch == "{") { test_attr_pending = 0; test_paren_depth = 0; in_test_block = 1; test_brace_depth = 1 }
              else if (ch == ";" || (ch == "," && test_paren_depth == 0)) { test_attr_pending = 0; test_paren_depth = 0 }
            } else if (in_test_block) {
              if (ch == "{") test_brace_depth++
              else if (ch == "}") { test_brace_depth--; if (test_brace_depth <= 0) { in_test_block = 0; test_brace_depth = 0 } }
            }
          }
          prev_ended_now = 0
          next
        }
        # Strip double-quoted string literals so doc/error messages never false-positive
        clean = ""; n = length(out); in_q = 0
        for (i = 1; i <= n; i++) {
          ch = substr(out, i, 1)
          if (in_q) { if (ch == "\\" && i < n) { i++; continue }; if (ch == "\"") in_q = 0; continue }
          if (ch == "\"") { in_q = 1; clean = clean " "; continue }
          clean = clean ch
        }
        trimmed = clean; gsub(/^[[:space:]]+|[[:space:]]+$/, "", trimmed)
        if (clean ~ /Instant::now[[:space:]]*\([[:space:]]*\)[[:space:]]*-[^>]/ || clean ~ /Instant::now[[:space:]]*\([[:space:]]*\)[[:space:]]*-[[:space:]]*$/) {
          printf "%d:%s\n", NR, trimmed
        } else if (prev_ended_now && trimmed ~ /^-[^>]/) {
          printf "%d:%s\n", NR, trimmed
        }
        if (trimmed != "") {
          prev_ended_now = (trimmed ~ /Instant::now[[:space:]]*\([[:space:]]*\)$/) ? 1 : 0
        }
      }
    ' "${rsf}")"
    if [[ -n "${inst_hits}" ]]; then
      while IFS= read -r hit; do
        [[ -z "${hit}" ]] && continue
        fail "Forbidden panicking Instant::now() - subtraction in ${rel}:${hit%%:*} (use Option<Instant> or checked_sub)"
        instant_sub_issues=$((instant_sub_issues + 1))
      done <<< "${inst_hits}"
    fi
  done <<< "${RS_PROD_LIST}"
  if [[ ${instant_sub_issues} -eq 0 ]]; then
    pass "Zero panicking Instant::now() - subtractions across ${instant_files_scanned} production Rust file(s)"
  fi
}
