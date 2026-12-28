#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Safety Gates [8/20]..[9/20]: Zero-Brick DTS hardware locks, Phase 2B hard-RO
# kernel patches (0009/0010), and mandatory kernel Kconfig lock-offs.

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  echo "Error: $(basename "${BASH_SOURCE[0]}") must be sourced by scripts/check-safety-invariants.sh" >&2
  exit 1
fi

gate_08_dts_and_kernel_patches() {
  echo "[8/20] Zero-Brick DTS hardware locks & Phase 2B hard-RO kernel patches (profile: ${PROFILE_LABEL})"
  local dts_file="${BSP_BOARD_DIR}/imx6q-mazda-cmu.dts"
  local fastboot_dts_file="${BSP_BOARD_DIR}/imx6q-mazda-cmu-fastboot.dts"
  if [[ ! -d "${BSP_BOARD_DIR}" ]]; then
    pass "No bsp/mazda-gen1 directory present (skipped)"
    return 0
  fi
  if [[ ! -f "${dts_file}" ]]; then
    fail "Missing DTS file: ${dts_file}"
    return 0
  fi

  local -a default_dts_files=()
  local dtsf dts_report="" row node rest reason verdict_count=0
  while IFS= read -r dtsf; do
    [[ -z "${dtsf}" ]] && continue
    [[ "${dtsf}" == "${fastboot_dts_file}" ]] && continue
    default_dts_files+=("${dtsf}")
  done < <(find "${BSP_BOARD_DIR}" -maxdepth 2 -type f \( -name "*.dts" -o -name "*.dtsi" \) | sort)

  if [[ ${#default_dts_files[@]} -eq 0 ]]; then
    fail "No default SD-only DTS files found under ${BSP_BOARD_DIR}"
  else
    if ! dts_report="$(awk '
      BEGIN {
        in_block_comment = 0; cur_node = ""; brace_depth = 0; in_str = 0; stmt = ""
        forbidden_addr_re = "(ecspi@0*2008000|gpmi(-nand)?@0*112000|usdhc@0*2198000|ocotp@0*21bc000)"
      }
      function handle_stmt(s, node, depth,    st) {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", s)
        if (s == "") return
        if (s ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_override_in_%s\n", FILENAME
        if (node == "" || depth != 1) return
        if (s ~ /^\/delete-property\/[[:space:]]+status$/) {
          deleted_status[node] = 1; delete last_status[node]
        } else if (match(s, /^status[[:space:]]*=[[:space:]]*"[^"]*"$/)) {
          st = s; sub(/^status[[:space:]]*=[[:space:]]*"/, "", st); sub(/"$/, "", st)
          last_status[node] = st
          if (st != "disabled") ever_non_disabled[node] = st
        }
      }
      {
        line = $0; out = ""
        while (length(line) > 0) {
          if (in_block_comment) {
            idx = index(line, "*/")
            if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_block_comment = 0 }
          } else {
            idx = index(line, "/*")
            if (idx == 0) { out = out line; line = "" }
            else { out = out substr(line, 1, idx - 1); line = substr(line, idx + 2); in_block_comment = 1 }
          }
        }
        sub(/\/\/.*/, "", out)
        if (out ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_or_path_override\n"
        n = length(out)
        for (i = 1; i <= n; i++) {
          ch = substr(out, i, 1)
          if (in_str) {
            stmt = stmt ch
            if (ch == "\\" && i < n) { i++; stmt = stmt substr(out, i, 1) }
            else if (ch == "\"") in_str = 0
            continue
          }
          if (ch == "\"") { in_str = 1; stmt = stmt ch }
          else if (ch == "{") {
            if (brace_depth == 0) {
              tmp = stmt; gsub(/^[[:space:]]+|[[:space:]]+$/, "", tmp)
              if (tmp ~ /^&[A-Za-z0-9_]+$/) cur_node = substr(tmp, 2)
              else cur_node = ""
            }
            stmt = ""; brace_depth++
          } else if (ch == "}") {
            handle_stmt(stmt, cur_node, brace_depth); stmt = ""
            if (brace_depth > 0) brace_depth--
            if (brace_depth == 0) cur_node = ""
          } else if (ch == ";") {
            handle_stmt(stmt, cur_node, brace_depth); stmt = ""
          } else { stmt = stmt ch }
        }
        stmt = stmt " "
      }
      END {
        n_nodes = split("ecspi1 gpmi usdhc3 ocotp gpu_vg", nodes, " ")
        for (i = 1; i <= n_nodes; i++) {
          nd = nodes[i]
          if (nd in deleted_status) printf "BAD:%s:status_deleted_via_delete_property\n", nd
          else if (nd in ever_non_disabled) printf "BAD:%s:enabled_as_%s\n", nd, ever_non_disabled[nd]
          else if (last_status[nd] != "disabled") printf "BAD:%s:missing_top_level_disabled_status\n", nd
          else printf "OK:%s\n", nd
        }
      }
    ' "${default_dts_files[@]}")"; then
      fail "DTS parser failed unexpectedly"
    else
      while IFS= read -r row; do
        [[ -z "${row}" ]] && continue
        case "${row}" in
          OK:*)
            node="${row#OK:}"
            pass "Default SD-only DTS &${node} explicitly status = \"disabled\" (top-level, never re-enabled/deleted)"
            verdict_count=$((verdict_count + 1))
            ;;
          BAD:unit_addr:*)
            fail "Zero-Brick DTS violation: forbidden unit-address/path override targeting internal flash/eMMC/eFuse (${dts_file})"
            ;;
          BAD:*)
            rest="${row#BAD:}"; node="${rest%%:*}"; reason="${rest#*:}"
            fail "Zero-Brick DTS violation on &${node}: ${reason} (${dts_file})"
            verdict_count=$((verdict_count + 1))
            ;;
        esac
      done <<< "${dts_report}"
      [[ ${verdict_count} -lt 5 ]] && fail "DTS Zero-Brick check produced fewer than 5 node verdicts (${verdict_count})"
    fi
  fi

  if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 && ! -f "${fastboot_dts_file}" ]]; then
    fail "Missing opt-in Phase 2B Fast-Boot DTS: ${fastboot_dts_file}"
  elif [[ -f "${fastboot_dts_file}" ]]; then
    local fb_dts_report="" fb_perm_ok=0 fb_usdhc3_ok=0
    if ! fb_dts_report="$(awk '
      BEGIN {
        in_block_comment = 0; cur_node = ""; cur_subnode = ""; brace_depth = 0; in_str = 0; stmt = ""
        has_include_base = 0; usdhc3_boot1_guard = 0; usdhc3_boot1_deleted = 0
        usdhc3_no_18v = 0; usdhc3_no_18v_deleted = 0; alias_mmc0_usdhc3 = 0; alias_mmc2_deleted = 0
        forbidden_addr_re = "(ecspi@0*2008000|gpmi(-nand)?@0*112000|usdhc@0*2198000|ocotp@0*21bc000)"
      }
      function handle_stmt(s, node, subnode, depth,    st) {
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", s)
        if (s == "") return
        if (s ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_override_in_%s\n", FILENAME
        if (node == "/" && subnode == "aliases" && depth == 2) {
          if (s ~ /^mmc0[[:space:]]*=[[:space:]]*&usdhc3$/) alias_mmc0_usdhc3 = 1
          else if (s ~ /^\/delete-property\/[[:space:]]+mmc0$/ || s ~ /^mmc0[[:space:]]*=/) alias_mmc0_usdhc3 = 0
          else if (s ~ /^\/delete-property\/[[:space:]]+mmc2$/) alias_mmc2_deleted = 1
          else if (s ~ /^mmc2[[:space:]]*=/) alias_mmc2_deleted = 0
          return
        }
        if (node == "" || depth != 1) return
        if (s ~ /^\/delete-property\/[[:space:]]+status$/) { deleted_status[node] = 1; delete last_status[node] }
        else if (node == "usdhc3" && s ~ /^\/delete-property\/[[:space:]]+mazda,boot1-only-rw$/) { usdhc3_boot1_deleted = 1; usdhc3_boot1_guard = 0 }
        else if (node == "usdhc3" && s == "mazda,boot1-only-rw") { usdhc3_boot1_guard = 1 }
        else if (node == "usdhc3" && s ~ /^\/delete-property\/[[:space:]]+no-1-8-v$/) { usdhc3_no_18v_deleted = 1; usdhc3_no_18v = 0 }
        else if (node == "usdhc3" && s == "no-1-8-v") { usdhc3_no_18v = 1 }
        else if (match(s, /^status[[:space:]]*=[[:space:]]*"[^"]*"$/)) {
          st = s; sub(/^status[[:space:]]*=[[:space:]]*"/, "", st); sub(/"$/, "", st)
          last_status[node] = st
          if (st != "disabled") ever_non_disabled[node] = st
        }
      }
      {
        line = $0
        if (line ~ /^[[:space:]]*#include[[:space:]]+"imx6q-mazda-cmu\.dts"[[:space:]]*$/) { has_include_base = 1; next }
        if (line ~ /^[[:space:]]*#/) next
        out = ""
        while (length(line) > 0) {
          if (in_block_comment) {
            idx = index(line, "*/")
            if (idx == 0) { line = "" } else { line = substr(line, idx + 2); in_block_comment = 0 }
          } else {
            idx = index(line, "/*")
            if (idx == 0) { out = out line; line = "" } else { out = out substr(line, 1, idx - 1); line = substr(line, idx + 2); in_block_comment = 1 }
          }
        }
        sub(/\/\/.*/, "", out)
        if (out ~ forbidden_addr_re) printf "BAD:unit_addr:forbidden_unit_address_or_path_override\n"
        n = length(out)
        for (i = 1; i <= n; i++) {
          ch = substr(out, i, 1)
          if (in_str) {
            stmt = stmt ch
            if (ch == "\\" && i < n) { i++; stmt = stmt substr(out, i, 1) } else if (ch == "\"") in_str = 0
            continue
          }
          if (ch == "\"") { in_str = 1; stmt = stmt ch }
          else if (ch == "{") {
            tmp = stmt; gsub(/^[[:space:]]+|[[:space:]]+$/, "", tmp)
            if (brace_depth == 0) {
              if (tmp ~ /^&[A-Za-z0-9_]+$/) cur_node = substr(tmp, 2)
              else if (tmp == "/") cur_node = "/"
              else cur_node = ""
              cur_subnode = ""
            } else if (brace_depth == 1 && cur_node == "/") cur_subnode = tmp
            stmt = ""; brace_depth++
          } else if (ch == "}") {
            handle_stmt(stmt, cur_node, cur_subnode, brace_depth); stmt = ""
            if (brace_depth > 0) brace_depth--
            if (brace_depth == 1) cur_subnode = ""
            if (brace_depth == 0) { cur_node = ""; cur_subnode = "" }
          } else if (ch == ";") { handle_stmt(stmt, cur_node, cur_subnode, brace_depth); stmt = "" }
          else { stmt = stmt ch }
        }
        stmt = stmt " "
      }
      END {
        if (!has_include_base) printf "BAD:include:missing_base_imx6q_mazda_cmu_dts_include\n"
        n_nodes = split("ecspi1 gpmi ocotp gpu_vg", nodes, " ")
        for (i = 1; i <= n_nodes; i++) {
          nd = nodes[i]
          if (nd in deleted_status) printf "BAD:%s:status_deleted_via_delete_property\n", nd
          else if (nd in ever_non_disabled) printf "BAD:%s:enabled_as_%s\n", nd, ever_non_disabled[nd]
          else if (last_status[nd] != "disabled") printf "BAD:%s:missing_top_level_disabled_status\n", nd
          else printf "OK_PERM:%s\n", nd
        }
        if ("usdhc3" in deleted_status) printf "BAD:usdhc3:status_deleted_via_delete_property\n"
        else if (last_status["usdhc3"] == "okay") {
          if (usdhc3_boot1_deleted || !usdhc3_boot1_guard) printf "BAD:usdhc3:enabled_without_mazda_boot1_only_rw_guard\n"
          else if (usdhc3_no_18v_deleted || !usdhc3_no_18v) printf "BAD:usdhc3:enabled_without_no_1_8_v_3v3_rail_guard\n"
          else if (!alias_mmc0_usdhc3 || !alias_mmc2_deleted) printf "BAD:usdhc3:missing_aliases_mmc0_usdhc3_or_delete_mmc2\n"
          else printf "OK_USDHC3:guarded\n"
        } else printf "BAD:usdhc3:expected_status_okay_in_fastboot_dts\n"
      }
    ' "${fastboot_dts_file}")"; then
      fail "Fast-Boot DTS parser failed unexpectedly"
    else
      while IFS= read -r row; do
        [[ -z "${row}" ]] && continue
        case "${row}" in
          OK_PERM:*) fb_perm_ok=$((fb_perm_ok + 1)) ;;
          OK_USDHC3:guarded) fb_usdhc3_ok=1 ;;
          BAD:unit_addr:*) fail "Zero-Brick Fast-Boot DTS violation: forbidden unit-address/path override (${fastboot_dts_file})" ;;
          BAD:*) rest="${row#BAD:}"; fail "Zero-Brick Fast-Boot DTS violation on ${rest%%:*}: ${rest#*:} (${fastboot_dts_file})" ;;
        esac
      done <<< "${fb_dts_report}"
      if [[ ${fb_perm_ok} -eq 4 && ${fb_usdhc3_ok} -eq 1 ]]; then
        pass "Opt-in Fast-Boot DTS keeps ecspi1/gpmi/ocotp/gpu_vg disabled and gates &usdhc3 with mazda,boot1-only-rw + no-1-8-v + aliases mmc0=&usdhc3"
      else
        fail "Opt-in Fast-Boot DTS incomplete verdict (perm=${fb_perm_ok}/4, usdhc3_guarded=${fb_usdhc3_ok})"
      fi
    fi

    local p_reloc="${BSP_BOARD_DIR}/patches/0009-arm-compressed-reloc-ibc-initrd-0x1c000000.patch"
    local p_hardro="${BSP_BOARD_DIR}/patches/0010-mmc-block-mazda-boot1-only-rw.patch"
    if [[ ! -f "${p_hardro}" ]]; then
      fail "Missing mandatory Phase 2B kernel hard-RO eMMC guard patch: ${p_hardro}"
    else
      local hardro_ok=1 pat_spec pat desc
      for pat_spec in \
        '^\+.*of_machine_is_compatible\("mazda,cmu-gen1"\)|mazda,cmu-gen1 machine gate' \
        '^\+.*of_property_read_bool\(.*"mazda,boot1-only-rw"\)|mazda,boot1-only-rw DT property gate' \
        '^\+.*EXT_CSD_PART_CONFIG_ACC_BOOT0 \+ 1|boot1 partition selector' \
        '^\+#define MAZDA_BOOT1_MIN_SECTORS|dynamic >= 512 KiB boot1 floor' \
        '^\+#define MAZDA_P4_PARTNO[[:space:]]+4|compile-time p4-only partition constant' \
        '^\+#define MAZDA_P4_MIN_SECTORS|Two-stage >= 256 MiB mmcblk0p4 floor' \
        '^\+.*mmc_blk_mazda_init_p3_guard|two-stage p4 probe validator and non-p4 BD_READ_ONLY lock' \
        '^\+.*mmc_blk_mazda_req_write_allowed|immutable boot-time p4 LBA hardware fence' \
        '^\+.*xa_for_each_start\(&disk->part_tbl, idx, part, 1\)|non-p4 partition loop skips part0 so get_disk_ro stays 0' \
        '^\+.*bdev_set_flag\(part, BD_READ_ONLY\)|non-p4 partition BD_READ_ONLY lock (including Stage 2 p3 forever)' \
        '^\+.*bdev_partno\(part\) != MAZDA_P4_PARTNO|strict compile-time partno==4 write gate' \
        '^\+.*MBR/p1/p2/p3/p5\+ kernel-enforced RO|two-stage p3 permanent hard-RO guarantee' \
        '^\+.*md->read_only = 1;|un-bypassable md->read_only = 1 lock' \
        '^\+.*\.set_read_only[[:space:]]*=[[:space:]]*mmc_blk_set_read_only|BLKROSET rejection hook' \
        '^\+.*skipping RPMB partition|RPMB allocation skip' \
        '^\+.*refusing write/erase op|mmc_blk_mq_issue_rq write/discard/erase rejection' \
        '^\+.*rq_data_dir\(req\) == WRITE|mmc_blk_rw_rq_prep write rejection' \
        '^\+.*mmc_blk_part_switch\(card, md->part_type\)|mmc_blk_shutdown PARTITION_ACCESS=0 restore' \
        '^\+#include <linux/kexec\.h>|mmc.c kexec_in_progress header' \
        '^\+.*kexec_in_progress|mmc_shutdown warm kexec_in_progress gate' \
        '^\+.*_mmc_flush_cache\(host\)|mmc_shutdown kexec cache flush' \
        '^\+.*mmc_deselect_cards\(host\)|mmc_shutdown kexec card deselect' \
        '^\+.*mmc_go_idle\(host\)|mmc_shutdown kexec CMD0 GO_IDLE_STATE'; do
        pat="${pat_spec%%|*}"; desc="${pat_spec#*|}"
        if ! grep -Eq "${pat}" "${p_hardro}"; then
          fail "Fast-Boot hard-RO patch 0010 missing required added-line guard (${desc}): ${p_hardro}"
          hardro_ok=0
        fi
      done
      if grep -Eq '^\+.*bdev_set_flag\(disk->part0, BD_READ_ONLY\)' "${p_hardro}"; then
        fail "Fast-Boot hard-RO patch 0010 must NOT set BD_READ_ONLY on disk->part0 (poisons get_disk_ro() and locks mmcblk0p4 RO!)"
        hardro_ok=0
      fi
      if grep -Eq '^\+.*MAZDA_P3_MIN_SECTORS' "${p_hardro}"; then
        fail "Fast-Boot hard-RO patch 0010 must NOT reintroduce legacy 3-partition p3 RW unlock (p3 is permanently RO!)"
        hardro_ok=0
      fi
      if [[ "$(grep -cE '^\+.*return -EPERM;' "${p_hardro}" || true)" -lt 3 ]]; then
        fail "Fast-Boot hard-RO patch 0010 must return -EPERM in power_ro_lock_store, MMC_IOC_CMD, and MMC_IOC_MULTI_CMD"
        hardro_ok=0
      fi
      if [[ "$(grep -cE '^\+.*-EROFS;' "${p_hardro}" || true)" -lt 3 ]]; then
        fail "Fast-Boot hard-RO patch 0010 must return -EROFS in force_ro_store, mmc_blk_set_read_only, and mmc_blk_rw_rq_prep"
        hardro_ok=0
      fi
      if [[ ${hardro_ok} -eq 1 ]]; then
        pass "Kernel hard-RO + kexec idle patch 0010 verified (all 15 guards + EPERM/EROFS)"
      fi
    fi

    if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 ]]; then
      if [[ ! -f "${p_reloc}" ]]; then
        fail "Missing mandatory Phase 2B head.S initrd relocation patch: ${p_reloc}"
      elif grep -Eq '^\+#ifdef CONFIG_ARM_ATAG_DTB_COMPAT' "${p_reloc}" \
        && grep -Eq '^\+.*0x10800000' "${p_reloc}" \
        && grep -Eq '^\+.*0x1C000000' "${p_reloc}" \
        && grep -Eq '^\+.*0x54420005' "${p_reloc}"; then
        pass "Split-TOOB head.S initrd relocation patch 0009 verified (0x10800000 -> 0x1C000000)"
      else
        fail "Split-TOOB head.S patch 0009 missing required ATAG_INITRD2 0x10800000 -> 0x1C000000 markers"
      fi
    fi
  fi
}

gate_09_kconfig_locks() {
  echo "[9/20] Zero-Brick kernel.fragment locks (all 13 mandatory symbols)"
  local -a mandatory_kconfig_locks=(
    CONFIG_IMX_THERMAL CONFIG_MTD CONFIG_MTD_BLOCK CONFIG_MTD_SPI_NOR CONFIG_MTD_RAW_NAND
    CONFIG_MTD_NAND_GPMI_NAND CONFIG_SPI_FSL_QUADSPI CONFIG_DRM_MSM CONFIG_RTC_NVMEM
    CONFIG_NVMEM CONFIG_NVMEM_IMX_OCOTP CONFIG_NVMEM_IMX_IIM CONFIG_NVMEM_SNVS_LPGPR
  )
  local sym kfrag_ok=0 bad_kconfig fb_kfrag_ok=0 bad_fb_kconfig fb_contract_ok=1 req_line

  if [[ ! -d "${BSP_BOARD_DIR}" ]]; then
    pass "No bsp/mazda-gen1 directory present (skipped)"
  elif [[ ! -f "${KFRAG}" ]]; then
    fail "Missing kernel fragment: ${KFRAG}"
  else
    for sym in "${mandatory_kconfig_locks[@]}"; do
      if grep -Eq "^# ${sym} is not set$" "${KFRAG}"; then
        kfrag_ok=$((kfrag_ok + 1))
      else
        fail "kernel.fragment missing required zero-brick lock: '# ${sym} is not set'"
      fi
    done
    [[ ${kfrag_ok} -eq ${#mandatory_kconfig_locks[@]} ]] && pass "All ${#mandatory_kconfig_locks[@]} mandatory zero-brick Kconfig symbols explicitly '# ... is not set'"

    bad_kconfig="$(grep -En '^(CONFIG_MTD(_[A-Z0-9_]+)?|CONFIG_NVMEM(_[A-Z0-9_]+)?|CONFIG_SPI_FSL_QUADSPI|CONFIG_DRM_MSM|CONFIG_RTC_NVMEM|CONFIG_IMX_THERMAL)=' "${KFRAG}" || true)"
    if [[ -n "${bad_kconfig}" ]]; then
      fail "Forbidden internal-flash/fuse/transitive-NVMEM Kconfig enabled in kernel.fragment: ${bad_kconfig}"
    else
      pass "Zero forbidden MTD/NVMEM/QuadSPI/DRM_MSM/RTC_NVMEM/IMX_THERMAL drivers enabled"
    fi
    if grep -Eq '^CONFIG_ARM_ATAG_DTB_COMPAT=' "${KFRAG}"; then
      fail "Default SD-only kernel.fragment MUST NOT enable CONFIG_ARM_ATAG_DTB_COMPAT"
    fi
  fi

  if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 && ! -f "${KFRAG_FB}" ]]; then
    fail "Missing opt-in Phase 2B Fast-Boot Kconfig fragment: ${KFRAG_FB}"
  elif [[ -f "${KFRAG_FB}" ]]; then
    for sym in "${mandatory_kconfig_locks[@]}"; do
      if grep -Eq "^# ${sym} is not set$" "${KFRAG_FB}"; then
        fb_kfrag_ok=$((fb_kfrag_ok + 1))
      else
        fail "kernel-fastboot.fragment missing required zero-brick lock: '# ${sym} is not set'"
      fi
    done
    bad_fb_kconfig="$(grep -En '^(CONFIG_MTD(_[A-Z0-9_]+)?|CONFIG_NVMEM(_[A-Z0-9_]+)?|CONFIG_SPI_FSL_QUADSPI|CONFIG_DRM_MSM|CONFIG_RTC_NVMEM|CONFIG_IMX_THERMAL)=' "${KFRAG_FB}" || true)"
    if [[ -n "${bad_fb_kconfig}" ]]; then
      fail "Forbidden internal-flash/fuse/transitive-NVMEM Kconfig enabled in kernel-fastboot.fragment: ${bad_fb_kconfig}"
    elif [[ ${fb_kfrag_ok} -eq ${#mandatory_kconfig_locks[@]} ]]; then
      pass "Opt-in kernel-fastboot.fragment preserves all ${#mandatory_kconfig_locks[@]} zero-brick Kconfig locks"
    fi
    if [[ ${FASTBOOT_EMMC_BOOT1} -eq 1 ]]; then
      for req_line in \
        '^CONFIG_ARM_ATAG_DTB_COMPAT=y$' \
        '^CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_EXTEND=y$' \
        '^# CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER is not set$' \
        '^CONFIG_RD_ZSTD=y$' \
        '^CONFIG_INITRAMFS_SOURCE=""$'; do
        if ! grep -Eq "${req_line}" "${KFRAG_FB}"; then
          fail "kernel-fastboot.fragment missing required Split-TOOB setting matching '${req_line}'"
          fb_contract_ok=0
        fi
      done
      if grep -Eq '^CONFIG_ARM_ATAG_DTB_COMPAT_CMDLINE_FROM_BOOTLOADER=y' "${KFRAG_FB}"; then
        fail "kernel-fastboot.fragment MUST NOT enable CMDLINE_FROM_BOOTLOADER"
        fb_contract_ok=0
      fi
      if [[ ${fb_contract_ok} -eq 1 ]]; then
        pass "Opt-in kernel-fastboot.fragment Split-TOOB contract verified"
      fi
    fi
  fi
}
