#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Safety Gates [12/20], [13/20], [15/20], [16/20], [20/20]: Layer decoupling,
# FMVSS 111 / VPU-Cam ABI locks, MZD_*/CPRX_* seam contract parity, zImage/initrd
# compression & Split-TOOB validation, and ARMv7 Layer-1 zero-serde guard.

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  echo "Error: $(basename "${BASH_SOURCE[0]}") must be sourced by scripts/check-safety-invariants.sh" >&2
  exit 1
fi

gate_12_layer_decoupling() {
  echo "[12/20] Strict Layer-0 (boot/) OS-agnostic & Layer-1 / Layer-2 HAL decoupling boundary"
  local hal_boundary_bad=0 manifests_scanned=0 manifest rel bad_dep
  if [[ ${#SRC_SCAN_DIRS[@]} -gt 0 ]]; then
    while IFS= read -r manifest; do
      [[ -z "${manifest}" ]] && continue
      rel="${manifest#"${ROOT_DIR}/"}"
      case "${rel}" in
        # mzdd, board HAL crates, and host-only xtask doc automation may reference mzd-hal-*.
        mzdd/crates/mzdd/Cargo.toml|mzdd/crates/mzd-hal-*/Cargo.toml|xtask/Cargo.toml) continue ;;
      esac
      manifests_scanned=$((manifests_scanned + 1))
      bad_dep="$(awk '
        BEGIN { in_dev_deps = 0 }
        {
          line = $0; sub(/#.*/, "", line)
          if (line ~ /^[[:space:]]*\[/) in_dev_deps = (line ~ /dev-dependencies/)
          if (!in_dev_deps && match(line, /(mzd-hal-|greenlight-hal-)[A-Za-z0-9_-]+/)) {
            matched = substr(line, RSTART, RLENGTH)
            if (matched != "greenlight-hal-sim") printf "%d:%s\n", NR, matched
          }
        }
      ' "${manifest}")"
      if [[ -n "${bad_dep}" ]]; then
        fail "Decoupled crate ${rel} depends on board-specific HAL (${bad_dep})"
        hal_boundary_bad=$((hal_boundary_bad + 1))
      fi
    done < <(find "${SRC_SCAN_DIRS[@]}" -maxdepth 4 -name "Cargo.toml" | sort)
  fi
  if [[ ${manifests_scanned} -eq 0 ]]; then
    fail "Fail-closed: 0 crate manifests scanned in [12/20]"
  elif [[ ${hal_boundary_bad} -eq 0 ]]; then
    pass "All ${manifests_scanned} decoupled crate manifest(s) stay cleanly isolated from board-specific HAL crates"
  fi

  local boot_decouple_bad=0 boot_lock_out="" boot_lock_rc=0
  if [[ ! -f "${ROOT_DIR}/Cargo.lock" ]]; then
    fail "Missing workspace Cargo.lock for Layer-0 boot/ OS-agnostic dependency audit in [12/20]"
    boot_decouple_bad=$((boot_decouple_bad + 1))
  elif ! command -v python3 >/dev/null 2>&1; then
    fail "python3 is required for Layer-0 boot/ OS-agnostic dependency audit in [12/20]"
    boot_decouple_bad=$((boot_decouple_bad + 1))
  else
    boot_lock_out="$(run_safety_python cargo_lock boot "${ROOT_DIR}/Cargo.lock")" || boot_lock_rc=$?
    if [[ ${boot_lock_rc} -ne 0 || "${boot_lock_out}" != OK:* ]]; then
      fail "Layer-0 boot/ Cargo.lock closure violates OS-agnostic / zero-dep boundary: ${boot_lock_out}"
      boot_decouple_bad=$((boot_decouple_bad + 1))
    fi
  fi

  local -a safe_boot_srcs=()
  local f d dir_n abs_rs safe_boot_src
  for f in boot/crates/mzd-boot-kexec/src/{sha256,toob,zimage}.rs \
           boot/crates/mzd-boot-menu/src/{font_inter,png}.rs; do
    if [[ -f "${ROOT_DIR}/${f}" ]]; then
      safe_boot_srcs+=("${f}")
    else
      fail "Layer-0 module ${f} missing"
      boot_decouple_bad=$((boot_decouple_bad + 1))
    fi
  done
  for d in boot/crates/mzd-boot-layout/src boot/crates/mzd-boot-kexec/src/{manifest,fdt} \
           boot/crates/mzd-boot-menu/src/{state,render} boot/crates/mzd-boot-cli/src \
           boot/crates/mzd-option-a2-ffx00/src/tar_stream; do
    dir_n=0
    if [[ -d "${ROOT_DIR}/${d}" ]]; then
      while IFS= read -r abs_rs; do
        [[ -n "${abs_rs}" ]] && safe_boot_srcs+=("${abs_rs#"${ROOT_DIR}/"}") && dir_n=$((dir_n + 1))
      done < <(find "${ROOT_DIR}/${d}" -type f -name '*.rs' | sort)
    fi
    if [[ ${dir_n} -le 0 ]]; then
      fail "Layer-0 safe module dir ${d} missing or has 0 .rs files"
      boot_decouple_bad=$((boot_decouple_bad + 1))
    fi
  done
  if [[ ${#safe_boot_srcs[@]} -gt 0 ]]; then
    for safe_boot_src in "${safe_boot_srcs[@]}"; do
      if ! grep -Fq '#![forbid(unsafe_code)]' "${ROOT_DIR}/${safe_boot_src}"; then
        fail "Layer-0 module ${safe_boot_src} missing mandatory #![forbid(unsafe_code)]"
        boot_decouple_bad=$((boot_decouple_bad + 1))
      fi
    done
  fi

  if ! grep -Eq '^name[[:space:]]*=[[:space:]]*"mzd-carrier"' "${ROOT_DIR}/boot/crates/mzd-carrier/Cargo.toml" \
     || grep -Eq 'name[[:space:]]*=[[:space:]]*"greenlight[-_]boot"' "${ROOT_DIR}/boot/crates/mzd-carrier/Cargo.toml"; then
    fail "boot/crates/mzd-carrier/Cargo.toml must build neutral mzd-carrier lib/bin (not greenlight-boot)"
    boot_decouple_bad=$((boot_decouple_bad + 1))
  fi

  local boot_runtime_scanned=0 bfile hits
  while IFS= read -r bfile; do
    [[ -z "${bfile}" ]] && continue
    boot_runtime_scanned=$((boot_runtime_scanned + 1))
    rel="${bfile#"${ROOT_DIR}/"}"
    if [[ "${bfile}" == *.rs ]]; then
      hits="$(awk '
        BEGIN { in_bc = 0 }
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
          if (out ~ /(^|[^A-Za-z0-9_])(mzdd|libmzd)([^A-Za-z0-9_]|$)|\/run\/mzd\/(hal\.sock|state\.shm|input\.sock)/) {
            printf "%d:%s\n", NR, out
          }
        }
      ' "${bfile}")"
    else
      hits="$(awk '!/^[[:space:]]*#/ && (/(^|[^A-Za-z0-9_])(mzdd|libmzd)([^A-Za-z0-9_]|$)|\/run\/mzd\/(hal\.sock|state\.shm|input\.sock)/) { printf "%d:%s\n", NR, $0 }' "${bfile}")"
    fi
    if [[ -n "${hits}" ]]; then
      fail "Layer-0 boot/ runtime file ${rel} references mzdd/libmzd (/run/mzd/*): ${hits%%$'\n'*}"
      boot_decouple_bad=$((boot_decouple_bad + 1))
    fi
  done < <({
    find "${ROOT_DIR}/boot/crates" -path '*/src/*' -name '*.rs' -type f
    find "${ROOT_DIR}/boot/usb-bootstrapper" -maxdepth 1 -name '*.sh' -type f
  } | sort)

  if [[ ${boot_runtime_scanned} -eq 0 ]]; then
    fail "Fail-closed: 0 Layer-0 boot/ runtime source files scanned in [12/20]"
    boot_decouple_bad=$((boot_decouple_bad + 1))
  fi

  if [[ ${boot_decouple_bad} -eq 0 ]]; then
    pass "All 6 Layer-0 boot/ crates & ${boot_runtime_scanned} runtime file(s) have zero mzdd/libmzd/SDK coupling (mzd-boot-* zero-dep & #![forbid(unsafe_code)])"
  fi
}

gate_13_fmvss_and_abi() {
  echo "[13/20] FMVSS 111 Reverse interlock & zero-copy VPU/Cam ABI locks"
  if [[ -f "${CAM_C}" ]]; then
    if grep -Fq '_Static_assert(CAM_V4L2_CID_DEINTERLACING_MODE == V4L2_CID_DEINTERLACING_MODE' "${CAM_C}" \
       && grep -Fq 'buf_setup_failed' "${CAM_C}" \
       && ! grep -Eq 'adv7182_write_reg|i2c_smbus_write' "${CAM_C}"; then
      pass "mzd-cam enforces V4L2 UAPI _Static_assert, VDIC buf_setup_failed weave fallback & zero raw I2C writes"
    else
      fail "mzd-cam missing V4L2 UAPI _Static_assert, buf_setup_failed fallback, or contains raw I2C writes"
    fi
  fi
  if [[ -f "${VPU_CPP}" ]]; then
    if grep -Fq 'static_assert(sizeof(RegisterBuffersMsg) == 36' "${VPU_CPP}" \
       && grep -Fq 'static_assert(sizeof(PresentMsg) == 20' "${VPU_CPP}" \
       && grep -Fq 'static_assert(sizeof(ReleaseMsg) == 8' "${VPU_CPP}"; then
      pass "mzd-vpu enforces exact zero-copy DMABUF wire ABI static_asserts (36B/20B/8B)"
    else
      fail "mzd-vpu missing wire ABI static_asserts"
    fi
  fi
  if grep -Fq 'EXIT_DEFERRED_ON_REVERSE' "${ROOT_DIR}/boot/crates/mzd-boot-cli/src/main.rs" \
     && (( $(grep -Fl 'is_reverse_clear' "${ROOT_DIR}"/boot/usb-bootstrapper/mzd-bootstrap-hook{,-lib}.sh | wc -l) == 2 )) \
     && (( $(grep -Fl 'is_reverse_engaged' "${ROOT_DIR}"/boot/usb-bootstrapper/mzd-oem-prompt{,-http,-actions}.sh | wc -l) == 3 )); then
    pass "FMVSS 111 Reverse interlock present in mzd-boot CLI, hook, and OEM prompt"
  else
    fail "Missing FMVSS 111 Reverse interlock in mzd-boot CLI or bootstrap hook"
  fi
}

gate_15_seam_contract() {
  echo "[15/20] MZD_* / CPRX_* seam contract parity gate & legacy monolith purge guard"
  local init_dir="${BSP_BOARD_DIR}/init"
  if [[ ! -d "${init_dir}" ]]; then
    pass "No bsp/mazda-gen1/init directory present (skipped)"
    return 0
  fi

  local -a init_scripts=()
  local isf
  while IFS= read -r isf; do
    [[ -n "${isf}" ]] && init_scripts+=("${isf}")
  done < <(find "${init_dir}" -maxdepth 1 -type f | sort)
  if [[ ${#init_scripts[@]} -eq 0 ]]; then
    fail "Fail-closed: bsp/mazda-gen1/init exists with 0 scripts in [15/20]"
    return 0
  fi

  local env_issues=0 env_exports_checked=0
  local external_contract_env_regex='^(MZD_DRM_DEVICE|MZD_GUEST_LOG_DIR)$'
  local child_contract_env_regex='^(MZD_VPU_STREAM_SOCK|MZD_VPU_VIDEO_SOCK|MZD_DRM_DEVICE|MZD_GUEST_LOG_DIR)$'
  local rel env_report erow rest ln var
  for isf in "${init_scripts[@]}"; do
    rel="${isf#"${ROOT_DIR}/"}"
    env_report="$(awk -v child_re="${child_contract_env_regex}" '
      BEGIN { sq = sprintf("%c", 39); sq_inline_re = "^" sq "[^" sq "]*" sq "[[:space:]]+[^#[:space:]]"; bare_inline_re = "^[^\"" sq "[:space:]]+[[:space:]]+[^#[:space:]]" }
      {
        line = $0; sub(/^[[:space:]]+/, "", line)
        if (line == "" || substr(line, 1, 1) == "#") next
        if (line ~ /^export[[:space:]]+/) {
          rest = line; sub(/^export[[:space:]]+/, "", rest); sub(/[[:space:]]+#.*/, "", rest)
          n = split(rest, toks, /[[:space:]]+/)
          for (i = 1; i <= n; i++) {
            tok = toks[i]
            if (tok ~ /^(GL_|GREENLIGHT_)[A-Z0-9_]+(=.*)?$/) {
              v = tok; sub(/=.*/, "", v)
              printf "LEGACY_ENV:%d:%s\n", NR, v
            } else if (tok ~ /^MZD_[A-Z0-9_]+(=.*)?$/) {
              v = tok; sub(/=.*/, "", v); exported[v] = 1
              if (!(v in export_ln)) export_ln[v] = NR
            }
          }
          next
        }
        if (match(line, /^(GL_|GREENLIGHT_)[A-Z0-9_]+=/)) {
          v = substr(line, RSTART, RLENGTH - 1)
          printf "LEGACY_ENV:%d:%s\n", NR, v
        } else if (match(line, /^MZD_[A-Z0-9_]+=/)) {
          v = substr(line, RSTART, RLENGTH - 1); rhs = substr(line, RSTART + RLENGTH)
          inline_cmd = 0
          if (rhs ~ /^"[^"]*"[[:space:]]+[^#[:space:]]/ || rhs ~ sq_inline_re || rhs ~ bare_inline_re) inline_cmd = 1
          if (!inline_cmd && v ~ child_re && !(v in bare_ln)) bare_ln[v] = NR
        }
      }
      END {
        for (v in bare_ln) if (!(v in exported)) printf "UNEXPORTED:%d:%s\n", bare_ln[v], v
        for (v in export_ln) printf "EXPORTED:%d:%s\n", export_ln[v], v
      }
    ' "${isf}")"
    if [[ -n "${env_report}" ]]; then
      while IFS= read -r erow; do
        [[ -z "${erow}" ]] && continue
        case "${erow}" in
          LEGACY_ENV:*)
            rest="${erow#LEGACY_ENV:}"; fail "Forbidden legacy GL_*/GREENLIGHT_* env var '${rest#*:}' in ${rel}:${rest%%:*}"
            env_issues=$((env_issues + 1)) ;;
          UNEXPORTED:*)
            rest="${erow#UNEXPORTED:}"; fail "Unexported child env contract '${rest#*:}' in ${rel}:${rest%%:*}"
            env_issues=$((env_issues + 1)) ;;
          EXPORTED:*)
            rest="${erow#EXPORTED:}"; ln="${rest%%:*}"; var="${rest#*:}"
            env_exports_checked=$((env_exports_checked + 1))
            [[ "${var}" =~ ${external_contract_env_regex} ]] && continue
            if [[ ${#SRC_SCAN_DIRS[@]} -eq 0 ]] || ! grep -rqE "(^|[^A-Za-z0-9_])${var}([^A-Za-z0-9_]|$)" "${SRC_SCAN_DIRS[@]}" 2>/dev/null; then
              fail "Orphaned exported env '${var}' in ${rel}:${ln} (no consumer in boot/, bsp/, mzdd/, sdk/, or contract allowlist)"
              env_issues=$((env_issues + 1))
            fi ;;
        esac
      done <<< "${env_report}"
    fi
  done

  if grep -rqE '(/run/greenlight|run/greenlight(/|[^A-Za-z0-9_-]|$)|/etc/greenlight(/|[^A-Za-z0-9_-]|$)|etc/greenlight/)' "${ROOT_DIR}/bsp/" 2>/dev/null; then
    fail "Forbidden legacy /run/greenlight or /etc/greenlight path found under bsp/"
    env_issues=$((env_issues + 1))
  fi
  if grep -rqE 'mzd_runtime_mode|greenlight-vpu|greenlight-h264-shm|greenlight-v4l2-cam|greenlight-carplay-rx|GREENLIGHT_DRIVE_DIAG|greenlight-drive-logs|GREENLIGHT_BENCH_GPS' "${ROOT_DIR}/bsp/" 2>/dev/null; then
    fail "Forbidden legacy monolith alias/fallback found under bsp/"
    env_issues=$((env_issues + 1))
  fi
  if [[ -f "${VPU_CPP}" ]] && grep -qE 'StdinFrameReader|STDIN_FILENO|run_stream_relay|standalone_mode' "${VPU_CPP}" 2>/dev/null; then
    fail "Forbidden legacy stdin/standalone mode found in bsp/daemons/mzd-vpu/mzd_vpu.cpp"
    env_issues=$((env_issues + 1))
  fi

  local seam_out="" seam_rc=0 srow
  if ! command -v python3 >/dev/null 2>&1; then
    fail "python3 is required for cross-repo seam contract parity gate in [15/20]"
    env_issues=$((env_issues + 1))
  else
    seam_out="$(run_safety_python seam_contract "${ROOT_DIR}")" || seam_rc=$?
    if [[ ${seam_rc} -ne 0 || "${seam_out}" != SEAM_OK:* ]]; then
      if [[ -n "${seam_out}" ]]; then
        while IFS= read -r srow; do
          [[ -z "${srow}" ]] && continue
          fail "Seam contract parity failure: ${srow#SEAM_ERR:}"
          env_issues=$((env_issues + 1))
        done <<< "${seam_out}"
      else
        fail "Seam contract parity failure: helper exited ${seam_rc} with empty output"
        env_issues=$((env_issues + 1))
      fi
    fi
  fi
  if [[ ${env_issues} -eq 0 ]]; then
    pass "All ${env_exports_checked} MZD_* contract(s) & cross-repo seam parity (${seam_out#SEAM_OK:}) verified (0 unexported, 0 orphans, 0 vault/socket/CPRX_* drift)"
  fi
}

gate_16_boot_artifacts() {
  echo "[16/20] No double-compressed zImage + initramfs check"
  local dbl_comp_issues=0 bad_initramfs_comp bad_fb_initramfs_comp
  if [[ -f "${KFRAG}" ]]; then
    bad_initramfs_comp="$(grep -En '^CONFIG_INITRAMFS_COMPRESSION_(GZIP|BZIP2|LZMA|XZ|LZO|LZ4|ZSTD)=y' "${KFRAG}" || true)"
    if [[ -n "${bad_initramfs_comp}" ]]; then
      fail "Double-compressed initramfs config enabled in bsp/mazda-gen1/kernel.fragment: ${bad_initramfs_comp}"
      dbl_comp_issues=$((dbl_comp_issues + 1))
    fi
  fi
  if [[ -f "${KFRAG_FB}" ]]; then
    bad_fb_initramfs_comp="$(grep -En '^CONFIG_INITRAMFS_COMPRESSION_(GZIP|BZIP2|LZMA|XZ|LZO|LZ4|ZSTD)=y' "${KFRAG_FB}" || true)"
    if [[ -n "${bad_fb_initramfs_comp}" ]]; then
      fail "Double-compressed embedded initramfs enabled in bsp/mazda-gen1/kernel-fastboot.fragment: ${bad_fb_initramfs_comp}"
      dbl_comp_issues=$((dbl_comp_issues + 1))
    fi
  fi
  if [[ -n "${ZIMAGE_PATH}" ]]; then
    if [[ ! -f "${ZIMAGE_PATH}" || ! -s "${ZIMAGE_PATH}" ]]; then
      fail "Missing or empty --zimage binary: ${ZIMAGE_PATH}"
      dbl_comp_issues=$((dbl_comp_issues + 1))
    elif ! command -v python3 >/dev/null 2>&1; then
      fail "python3 is required for --zimage binary double-compression inspection"
      dbl_comp_issues=$((dbl_comp_issues + 1))
    else
      local zimg_out="" zimg_rc=0
      zimg_out="$(run_safety_python zimage_initrd zimage "${ZIMAGE_PATH}")" || zimg_rc=$?
      if [[ ${zimg_rc} -ne 0 || "${zimg_out}" != OK:* ]]; then
        fail "Double-compressed or invalid zImage (${ZIMAGE_PATH}): ${zimg_out}"
        dbl_comp_issues=$((dbl_comp_issues + 1))
      else
        pass "zImage binary verified single-stage compressed (${zimg_out#OK:})"
      fi
    fi
  fi
  if [[ -n "${INITRD_PATH}" ]]; then
    if [[ ! -f "${INITRD_PATH}" || ! -s "${INITRD_PATH}" ]]; then
      fail "Missing or empty --initrd binary: ${INITRD_PATH}"
      dbl_comp_issues=$((dbl_comp_issues + 1))
    elif ! command -v python3 >/dev/null 2>&1; then
      fail "python3 is required for --initrd Split-TOOB inspection"
      dbl_comp_issues=$((dbl_comp_issues + 1))
    else
      local ird_out="" ird_rc=0
      ird_out="$(run_safety_python zimage_initrd initrd "${INITRD_PATH}" "${ZIMAGE_PATH}")" || ird_rc=$?
      if [[ ${ird_rc} -ne 0 || "${ird_out}" != OK:* ]]; then
        fail "Invalid Split-TOOB --initrd (${INITRD_PATH}): ${ird_out}"
        dbl_comp_issues=$((dbl_comp_issues + 1))
      else
        pass "Split-TOOB initrd verified (${ird_out#OK:})"
      fi
    fi
  fi
  if [[ ${dbl_comp_issues} -eq 0 ]]; then
    pass "Zero double-compressed initramfs Kconfig locks across kernel fragments"
  fi
}

gate_20_layer1_zero_serde() {
  echo "[20/20] ARMv7 Layer-1 zero-serde / zero-serde_json dependency guard"
  local l1_serde_issues=0 rel_m mpath direct_serde serde_lock_out="" serde_lock_rc=0
  local -a l1_manifests=(
    "sdk/crates/mzd-protocol/Cargo.toml"
    "mzdd/crates/mzdd-core/Cargo.toml"
    "mzdd/crates/mzd-hal-mazda-gen1/Cargo.toml"
    "mzdd/crates/mzdd/Cargo.toml"
    "sdk/crates/mzdctl/Cargo.toml"
  )
  for rel_m in "${l1_manifests[@]}"; do
    mpath="${ROOT_DIR}/${rel_m}"
    if [[ ! -f "${mpath}" ]]; then
      fail "Missing expected Layer-1 manifest in [20/20]: ${rel_m}"
      l1_serde_issues=$((l1_serde_issues + 1))
      continue
    fi
    direct_serde="$(awk '
      BEGIN { in_dev = 0 }
      {
        line = $0; sub(/#.*/, "", line)
        if (line ~ /^[[:space:]]*\[/) in_dev = (line ~ /dev-dependencies/)
        if (!in_dev && line ~ /(^|[^A-Za-z0-9_-])serde(_json|_core|_derive)?([[:space:]]*=|[[:space:]]|$)/) {
          printf "%d:%s\n", NR, line
        }
      }
    ' "${mpath}")"
    if [[ -n "${direct_serde}" ]]; then
      fail "Layer-1 manifest ${rel_m} directly pulls serde/serde_json: ${direct_serde}"
      l1_serde_issues=$((l1_serde_issues + 1))
    fi
  done
  if [[ ! -f "${ROOT_DIR}/Cargo.lock" ]]; then
    fail "Missing workspace Cargo.lock for transitive Layer-1 zero-serde audit in [20/20]"
    l1_serde_issues=$((l1_serde_issues + 1))
  elif ! command -v python3 >/dev/null 2>&1; then
    fail "python3 is required for transitive Layer-1 zero-serde audit in [20/20]"
    l1_serde_issues=$((l1_serde_issues + 1))
  else
    serde_lock_out="$(run_safety_python cargo_lock layer1 "${ROOT_DIR}/Cargo.lock")" || serde_lock_rc=$?
    if [[ ${serde_lock_rc} -ne 0 || "${serde_lock_out}" != OK:* ]]; then
      fail "Layer-1 transitive Cargo.lock dependency closure pulls serde/serde_json: ${serde_lock_out}"
      l1_serde_issues=$((l1_serde_issues + 1))
    fi
  fi
  if [[ ${l1_serde_issues} -eq 0 ]]; then
    pass "All 5 Layer-1 crates (mzd-protocol, mzdd-core, mzd-hal-mazda-gen1, mzdd, mzdctl) have zero direct or transitive serde/serde_json deps"
  fi
}
