#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Safety Gates [1/20]..[7/20]: License/SPDX, SPI-NOR/MTD ban, Safe Rust layout,
# proprietary blob ban, public-repo privacy guard, shell syntax/BusyBox 1.20 hooks,
# and Rust workspace fmt/clippy/test/structure-ratchet/docs-drift checks.

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  echo "Error: $(basename "${BASH_SOURCE[0]}") must be sourced by scripts/check-safety-invariants.sh" >&2
  exit 1
fi

gate_01_license_spdx() {
  echo "[1/20] License (GPL-3.0-or-later), clean-room deps & SPDX headers"
  local req src mf spdx_missing="" bad_cargo_deps=""
  for req in LICENSE LICENSES/MIT-Kenatia.txt NOTICE README.md AGENTS.md Cargo.toml \
             docs/NORTH_STAR.md \
             boot/docs/architecture.md boot/docs/safety-invariants.md boot/docs/os-bundle-contract.md \
             boot/crates/mzd-boot-layout/src/lib.rs boot/crates/mzd-boot-cli/src/main.rs; do
    if [[ ! -f "${ROOT_DIR}/${req}" ]]; then
      fail "Missing required file: ${req}"
    fi
  done
  if grep -Fq "GNU GENERAL PUBLIC LICENSE" "${ROOT_DIR}/LICENSE" \
     && grep -Fq "Version 3, 29 June 2007" "${ROOT_DIR}/LICENSE" \
     && grep -Fq 'license = "GPL-3.0-or-later"' "${ROOT_DIR}/Cargo.toml"; then
    pass "GPL-3.0-or-later LICENSE & workspace manifest verified"
  else
    fail "LICENSE or Cargo.toml missing GPL-3.0-or-later declaration"
  fi
  if [[ ${#CODE_DIRS[@]} -gt 0 ]]; then
    while IFS= read -r src; do
      if ! head -n 3 "${src}" | grep -Fq "SPDX-License-Identifier: GPL-3.0-or-later"; then
        spdx_missing+="${src}"$'\n'
      fi
    done < <(find "${CODE_DIRS[@]}" -type f \( -name '*.rs' -o -name '*.sh' \) | sort)
  fi
  if [[ -z "${spdx_missing}" ]]; then
    pass "All Rust and shell source files carry SPDX-License-Identifier: GPL-3.0-or-later"
  else
    fail "Missing SPDX-License-Identifier header:"
    printf '%s\n' "${spdx_missing}" >&2
  fi
  while IFS= read -r mf; do
    if grep -Eqi '(catplay|libmfi|mfi_auth)' "${mf}"; then
      bad_cargo_deps+="${mf}"$'\n'
    fi
  done < <(find "${ROOT_DIR}" -maxdepth 5 -path "${ROOT_DIR}/.git" -prune -o -path "${ROOT_DIR}/target" -prune -o -type f \( -name 'Cargo.toml' -o -name 'Cargo.lock' \) -print | sort)
  if [[ -z "${bad_cargo_deps}" ]]; then
    pass "Zero unlicensed proprietary CarPlay/MFi crate dependencies across Cargo manifests"
  else
    fail "Forbidden proprietary dependency reference in Cargo manifest(s): ${bad_cargo_deps}"
  fi
}

gate_02_flash_write_ban() {
  echo "[2/20] SPI-NOR (mtd0..mtd8), OCOTP & protected eMMC partition write ban"
  local forbidden_strict_re='flash_erase|flashcp|nandwrite|mtd_debug|/dev/spidev0|/dev/mtdblock|mmcblk0boot0|mmcblk0rpmb|ocotp|nvmem'
  local forbidden_global_re='flash_erase|flashcp|nandwrite|mtd_debug|/dev/spidev0'
  local f hits code_hits="" global_hits=""
  while IFS= read -r f; do
    hits="$(awk '!/^[[:space:]]*(\/\/|#)/' "${f}" | grep -En "${forbidden_strict_re}" || true)"
    if [[ -n "${hits}" ]]; then
      code_hits+="${f}:${hits}"$'\n'
    fi
  done < <(find "${ROOT_DIR}/boot/crates/mzd-boot-layout" \
                "${ROOT_DIR}/boot/crates/mzd-boot-kexec" \
                "${ROOT_DIR}/boot/crates/mzd-boot-menu" \
                "${ROOT_DIR}/boot/crates/mzd-boot-cli" \
                -type f -name '*.rs' 2>/dev/null | sort)
  if [[ -z "${code_hits}" ]]; then
    pass "Zero SPI-NOR/MTD/OCOTP/boot0/rpmb write primitives in mzd-boot-{layout,kexec,menu,cli}"
  else
    fail "Forbidden hardware write primitive detected in mzd-boot crates:"
    printf '%s\n' "${code_hits}" >&2
  fi

  if [[ ${#CODE_DIRS[@]} -gt 0 ]]; then
    while IFS= read -r f; do
      [[ "${f}" == "${ROOT_DIR}/scripts/lib/safety_gates/repo_hygiene.sh" ]] && continue
      [[ "${f}" == */tests/* ]] && continue
      hits="$(awk '!/^[[:space:]]*(\/\/|#)/' "${f}" | grep -En "${forbidden_global_re}" || true)"
      if [[ -n "${hits}" ]]; then
        global_hits+="${f}:${hits}"$'\n'
      fi
    done < <(find "${CODE_DIRS[@]}" -type f \( -name '*.rs' -o -name '*.sh' -o -name '*.c' -o -name '*.cpp' \) | sort)
  fi
  if [[ -z "${global_hits}" ]]; then
    pass "Zero SPI-NOR/MTD flash write tools across boot/, bsp/, mzdd/, sdk/, and scripts/"
  else
    fail "Forbidden global flash write primitive detected:"
    printf '%s\n' "${global_hits}" >&2
  fi

  if ! command -v python3 >/dev/null 2>&1; then
    fail "python3 is required for PID-1 flash-helper SPI-NOR/MTD audit in [2/20]"
  else
    local pid1_out="" pid1_rc=0
    pid1_out="$(run_safety_python pid1_audit "${ROOT_DIR}/boot/crates/mzd-option-a2-ffx00/src/pid1_helper")" || pid1_rc=$?
    if [[ ${pid1_rc} -eq 0 && "${pid1_out}" == OK:* ]]; then
      pass "PID-1 flash-helper (pid1_helper/**/*.rs, ${pid1_out#OK:} files) references zero SPI-NOR spidev0.0 / ecspi1 / mtd paths (VIP spidev1.0 only)"
    else
      fail "PID-1 flash-helper SPI-NOR/MTD audit failed: ${pid1_out}"
    fi
  fi
}

gate_03_safe_rust_layout() {
  echo "[3/20] Safe Rust (#![forbid(unsafe_code)]), p2 immutability & RelFS safety margins"
  local layout_rs="${ROOT_DIR}/boot/crates/mzd-boot-layout/src/lib.rs"
  local two_stage_mbr_rs="${ROOT_DIR}/boot/crates/mzd-boot-layout/src/two_stage_mbr.rs"
  local cli_rs="${ROOT_DIR}/boot/crates/mzd-boot-cli/src/main.rs"
  if grep -Fq '#![forbid(unsafe_code)]' "${layout_rs}" && grep -Fq '#![forbid(unsafe_code)]' "${cli_rs}"; then
    pass "Both mzd-boot-layout and mzd-boot-cli enforce #![forbid(unsafe_code)]"
  else
    fail "Missing #![forbid(unsafe_code)] in mzd-boot-layout or mzd-boot-cli"
  fi
  if grep -Fq 'inst.p2 != plan.factory.p2' "${two_stage_mbr_rs}" \
     && grep -Fq 'relfs_safety_margin_mib < 16' "${layout_rs}" \
     && grep -Fq 'relfs_overhead_num < self.relfs_overhead_den' "${layout_rs}"; then
    pass "Layout invariant checks enforce p2 immutability & minimum RelFS safety margin"
  else
    fail "Missing mandatory p2 immutability or RelFS safety margin guards in mzd-boot-layout"
  fi
}

gate_04_no_proprietary_blobs() {
  echo "[4/20] Zero proprietary blobs, kernel modules, or firmware/eMMC dumps"
  local blob_hits
  blob_hits="$(find "${ROOT_DIR}" \
    \( -path "${ROOT_DIR}/.git" -o -path "${ROOT_DIR}/target" -o -path "*/target" \) -prune -o \
    -type f \( -name '*.up' -o -name '*.ko' -o -name '*.mot' -o -name '*.bin' -o -name '*.img' \
               -o -name '*.zip' -o -name '*.tar.gz' -o -name '*.tar.zst' -o -name '*.bts' \
               -o -name '*catplay*' -o -name '*libMFi*' -o -name '*MFi*' \) -print | sort)"
  if [[ -z "${blob_hits}" ]]; then
    pass "Zero proprietary blob/dump files present in repository"
  else
    fail "Forbidden binary/blob file(s) found:"
    printf '%s\n' "${blob_hits}" >&2
  fi
}

gate_05_privacy_guard() {
  echo "[5/20] Public-repo privacy guard (private IPs, RFC8375 hostnames, home paths, UDIDs & agent IDs)"
  # Purely generic POSIX ERE character classes (portable across macOS BSD & GNU grep);
  # allows only the documented on-car isolated CarPlay AP subnet 192.168.100.0/24 while blocking
  # all 10.* / 172.16-31.* / other 192.168.* IPs, .home.arpa, home paths, UDIDs & agent IDs.
  # Scans EVERY tracked + non-ignored file (including this script itself!) with zero exemptions.
  local privacy_re='(^|[^0-9.])(10[.][0-9]{1,3}[.][0-9]{1,3}[.][0-9]{1,3}|172[.](1[6-9]|2[0-9]|3[01])[.][0-9]{1,3}[.][0-9]{1,3}|192[.]168[.]([0-9]|[1-9][0-9]|1[0-9][1-9]|1[1-9]0|2[0-4][0-9]|25[0-5])[.][0-9]{1,3})([^0-9.]|$)|[a-z0-9-]+[.]home[.]arpa|/(Users|home)/[A-Za-z0-9._-]+|[0-9]{8}-[0-9A-F]{16}|(^|[^A-Za-z0-9_])t(54|6[0-35-9a-z]|7[0-9a-z])($|[^A-Za-z0-9_])'
  local priv_hits="" scanned_count=0 rel_path full_path f hits
  local -a privacy_files=()
  if command -v git >/dev/null 2>&1 && git -C "${ROOT_DIR}" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    while IFS= read -r -d '' rel_path; do
      [[ -z "${rel_path}" ]] && continue
      full_path="${ROOT_DIR}/${rel_path}"
      [[ -f "${full_path}" && ! -L "${full_path}" ]] && privacy_files+=("${full_path}")
    done < <(git -C "${ROOT_DIR}" ls-files -z --cached --others --exclude-standard)
  else
    while IFS= read -r -d '' full_path; do
      [[ -z "${full_path}" ]] && continue
      [[ -f "${full_path}" && ! -L "${full_path}" ]] && privacy_files+=("${full_path}")
    done < <(find "${ROOT_DIR}" \
      \( -path "${ROOT_DIR}/.git" -o -path "${ROOT_DIR}/target" -o -path "*/target" \
         -o -path "${ROOT_DIR}/dist" -o -path "${ROOT_DIR}/build" \) -prune -o \
      -type f -print0)
  fi
  scanned_count=${#privacy_files[@]}
  if [[ ${scanned_count} -eq 0 ]]; then
    fail "Fail-closed: 0 repository files scanned in [5/20]"
  else
    for f in "${privacy_files[@]}"; do
      hits="$(grep -En "${privacy_re}" "${f}" || true)"
      if [[ -n "${hits}" ]]; then
        priv_hits+="${f#"${ROOT_DIR}/"}: ${hits}"$'\n'
      fi
    done
    if [[ -z "${priv_hits}" ]]; then
      pass "Zero private IPs, RFC8375 hostnames, personal paths, UDIDs, or agent IDs across ${scanned_count} file(s)"
    else
      fail "Privacy / hygiene violation(s) detected:"
      printf '%s\n' "${priv_hits}" >&2
    fi
  fi
}

gate_06_shell_syntax_and_hooks() {
  echo "[6/20] Shell script syntax & BusyBox 1.20 hook compatibility checks"
  local sh_count=0 s bs_sh legacy_bs_left
  if [[ ${#CODE_DIRS[@]} -gt 0 ]]; then
    while IFS= read -r s; do
      sh_count=$((sh_count + 1))
      if head -n 1 "${s}" | grep -Fq "bash"; then
        bash -n "${s}" || fail "bash -n failed: ${s}"
      else
        sh -n "${s}" || fail "sh -n failed: ${s}"
      fi
    done < <(find "${CODE_DIRS[@]}" -type f -name '*.sh' | sort)
  fi
  for bs_sh in "${ROOT_DIR}"/boot/usb-bootstrapper/{mzd-bootstrap*,mzd-oem-prompt*,run,tweaks}.sh; do
    if [[ ! -f "${bs_sh}" ]]; then
      fail "Missing required mzd-boot bootstrapper script: ${bs_sh#"${ROOT_DIR}/"}"
    elif awk '!/^[[:space:]]*#/ && (/grep[[:space:]]+-[A-Za-z]*[FxE]/ || /head[[:space:]]+-c/)' "${bs_sh}" | grep -q .; then
      fail "BusyBox 1.20 incompatible grep -F/-x/-E or head -c in ${bs_sh#"${ROOT_DIR}/"}"
    else
      pass "$(basename "${bs_sh}") passes BusyBox 1.20 POSIX lint"
    fi
  done
  legacy_bs_left="$(find "${ROOT_DIR}/boot" -type f -name 'greenlight-bootstrap*' 2>/dev/null || true)"
  if [[ -n "${legacy_bs_left}" ]]; then
    fail "Legacy greenlight-bootstrap* file(s) still present in boot/: ${legacy_bs_left}"
  fi
  pass "All ${sh_count} shell script(s) pass syntax check"
}

gate_07_workspace_rust_and_ratchet() {
  echo "[7/20] Rust workspace fmt, clippy, unit tests, structure ratchet & docs drift check"
  local struct_out cargo_dir cargo_test_log
  if [[ -x "${ROOT_DIR}/scripts/check-structure.sh" ]]; then
    if struct_out="$(env -u PYTHONPATH -u PYTHONSTARTUP PYTHONDONTWRITEBYTECODE=1 "${ROOT_DIR}/scripts/check-structure.sh" 2>&1)"; then
      pass "Structural LOC & Clippy suppression ratchet (${struct_out})"
    else
      fail "Structural LOC & Clippy suppression ratchet failed:"
      printf '%s\n' "${struct_out}" | sed 's/^/    | /' >&2
    fi
  else
    fail "Missing executable structural ratchet checker: scripts/check-structure.sh"
  fi
  if [[ "${SKIP_CARGO}" -eq 1 ]]; then
    pass "Cargo checks skipped (--skip-cargo)"
    return 0
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    for cargo_dir in "${HOME}/.cargo/bin" /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin; do
      if [[ -x "${cargo_dir}/cargo" ]]; then
        export PATH="${cargo_dir}:${PATH}"
        break
      fi
    done
  fi
  if ! command -v cargo >/dev/null 2>&1; then
    fail "cargo not found on PATH (install Rust or pass --skip-cargo)"
    return 0
  fi
  if (cd "${ROOT_DIR}" && cargo fmt --all -- --check >/dev/null 2>&1); then
    pass "cargo fmt --all -- --check"
  else
    fail "cargo fmt --all -- --check failed (run cargo fmt --all)"
  fi
  if (cd "${ROOT_DIR}" && cargo clippy --workspace --all-targets -- -D warnings >/dev/null 2>&1); then
    pass "cargo clippy --workspace --all-targets -- -D warnings"
  else
    fail "cargo clippy failed"
  fi
  cargo_test_log="$(mktemp "${TMPDIR:-/tmp}/mzd-safety-cargo-test.XXXXXX")"
  if (cd "${ROOT_DIR}" && cargo test --workspace >"${cargo_test_log}" 2>&1); then
    pass "cargo test --workspace"
  else
    fail "cargo test --workspace failed (tail of output below):"
    tail -n 80 "${cargo_test_log}" | sed 's/^/    | /' >&2 || true
  fi
  rm -f "${cargo_test_log}"
  if (cd "${ROOT_DIR}" && cargo xtask docs --check >/dev/null 2>&1); then
    pass "cargo xtask docs --check"
  else
    fail "cargo xtask docs --check failed (run cargo xtask docs)"
  fi
}
