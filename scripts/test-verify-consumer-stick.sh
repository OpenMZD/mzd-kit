#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Deterministic offline test suite for scripts/verify-consumer-stick.sh.
#
# Runs on both macOS and Linux with zero external fixtures or network access.
# Synthesizes valid ARMv7 ELFs, FDT v17 DTBs, TARs, multi-member CPIO/gzip/zstd
# initramfs images, and Kenatia bootstrapper trees via scripts/lib/verify_stick/fixtures/,
# then verifies that valid consumer sticks PASS and every injected footgun FAILS CLOSED.

set -euo pipefail

SCRIPT_SRC="${BASH_SOURCE[0]}"
while [ -L "${SCRIPT_SRC}" ]; do
  SCRIPT_DIR="$(cd -P "$(dirname "${SCRIPT_SRC}")" && pwd)"
  SCRIPT_LINK="$(readlink "${SCRIPT_SRC}")"
  case "${SCRIPT_LINK}" in
    /*) SCRIPT_SRC="${SCRIPT_LINK}" ;;
    *) SCRIPT_SRC="${SCRIPT_DIR}/${SCRIPT_LINK}" ;;
  esac
done
SCRIPT_DIR="$(cd -P "$(dirname "${SCRIPT_SRC}")" && pwd)"
VERIFIER="${SCRIPT_DIR}/verify-consumer-stick.sh"
VERIFY_LIB_DIR="${SCRIPT_DIR}/lib"

if [ ! -x "${VERIFIER}" ]; then
  echo "FAIL: ${VERIFIER} missing or not executable" >&2
  exit 1
fi

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mzd-stick-verifier-test.XXXXXX")"
trap 'rm -rf "${TMP_ROOT}"' EXIT

PASS_CNT=0
FAIL_CNT=0

pass() {
  PASS_CNT=$((PASS_CNT + 1))
  echo "  [PASS] $1"
}

fail() {
  FAIL_CNT=$((FAIL_CNT + 1))
  echo "  [FAIL] $1" >&2
}

expect_pass() {
  local label="$1"
  shift
  local out
  if out="$("${VERIFIER}" "$@" 2>&1)"; then
    pass "${label}"
  else
    fail "${label} (expected exit 0, got non-zero)"
    printf '%s\n' "${out}" >&2
  fi
}

expect_fail() {
  local label="$1"
  local pattern="$2"
  shift 2
  local out rc=0
  out="$("${VERIFIER}" "$@" 2>&1)" || rc=$?
  if [ "${rc}" -eq 0 ]; then
    fail "${label} (expected FAIL CLOSED, got exit 0)"
    printf '%s\n' "${out}" >&2
    return
  fi
  if printf '%s\n' "${out}" | grep -Fq -- "${pattern}"; then
    pass "${label}"
  else
    fail "${label} (failed closed rc=${rc}, but missing expected diagnostic: ${pattern})"
    printf '%s\n' "${out}" >&2
  fi
}

run_fixtures() {
  python3 -I -B -c \
    "import sys; sys.path.insert(0, sys.argv.pop(1)); from verify_stick.fixtures.__main__ import main; main()" \
    "${VERIFY_LIB_DIR}" "$@"
}

snapshot_tree() {
  run_fixtures snapshot "$1"
}

REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
echo "=== Generating deterministic synthetic consumer USB test fixtures ==="

run_fixtures generate "${TMP_ROOT}" "${REPO_DIR}"

echo "=== Running consumer stick verifier test cases ==="

# Read-only guarantee check on valid stick
BEFORE_SNAP="$(snapshot_tree "${TMP_ROOT}/valid-consumer")"
expect_pass "1. Valid complete consumer Path A stick passes" "${TMP_ROOT}/valid-consumer"
AFTER_SNAP="$(snapshot_tree "${TMP_ROOT}/valid-consumer")"
if [ "${BEFORE_SNAP}" = "${AFTER_SNAP}" ]; then
  pass "1b. Verifier is strictly read-only (0 bytes modified in <USB_DIR>)"
else
  fail "1b. Verifier modified <USB_DIR>!"
fi

expect_pass "2. Valid non-CarPlay 3rd-party OS stick passes (no cprxd, no bootstrapper)" "${TMP_ROOT}/valid-non-carplay"

expect_fail "3a. Leaked mzd.bench=1 in raw DTB /chosen/bootargs FAILS CLOSED" \
  "raw DTB" "${TMP_ROOT}/bad-dtb-bench"
expect_pass "3b. Leaked mzd.bench=1 in raw DTB PASSES with explicit --allow-bench" \
  --allow-bench "${TMP_ROOT}/bad-dtb-bench"

expect_fail "4a. Leaked mzd.bench=1 in cmu-boot.toml cmdline FAILS CLOSED" \
  "cmu-boot.toml cmdline contains forbidden bench/telnet" "${TMP_ROOT}/bad-toml-bench"
expect_pass "4b. Leaked mzd.bench=1 in cmu-boot.toml cmdline PASSES with explicit --allow-bench" \
  --allow-bench "${TMP_ROOT}/bad-toml-bench"

expect_fail "5. Leaked greenlight.telnet=1 in raw DTB FAILS CLOSED" \
  "greenlight.telnet=1" "${TMP_ROOT}/bad-dtb-telnet"

expect_fail "6. Lobotomized cprxd in rootfs.tar missing EIR UUID FAILS CLOSED" \
  "ec884348-cd41-40a2-9727-575d50bf1fd3" "${TMP_ROOT}/bad-cprxd-no-uuid"
expect_fail "7. Lobotomized cprxd in rootfs.tar missing bluez_profiles_ready FAILS CLOSED" \
  "bluez_profiles_ready" "${TMP_ROOT}/bad-cprxd-no-stage"
expect_fail "8. Lobotomized cprxd missing DT_NEEDED libdbus-1.so.3 (even spoofed in .rodata) FAILS CLOSED" \
  "missing DT_NEEDED \`libdbus-1.so.3\`" "${TMP_ROOT}/bad-cprxd-no-dbus"
expect_fail "9. Lobotomized cprxd in guest-initramfs FAILS CLOSED even when rootfs.tar is clean" \
  "boot/guest-initramfs.cpio.gz:/usr/bin/cprxd" "${TMP_ROOT}/bad-cprxd-initramfs"

expect_fail "10. Unstripped option-a2-ffx00 (.symtab) FAILS CLOSED" \
  "unstripped (.symtab present)" "${TMP_ROOT}/bad-a2-symtab"
expect_fail "11. Unstripped option-a2-ffx00 (.debug_info) FAILS CLOSED" \
  ".debug_info" "${TMP_ROOT}/bad-a2-debug"
expect_fail "12. Dynamic mzd-carrier (PT_INTERP) FAILS CLOSED" \
  "PT_INTERP count=1" "${TMP_ROOT}/bad-carrier-interp"
expect_fail "13. Dynamic mzd-carrier (DT_NEEDED) FAILS CLOSED" \
  "DT_NEEDED=['libc.so.6']" "${TMP_ROOT}/bad-carrier-needed"
expect_fail "14. option-a2-ffx00 with __atomic_load_8 FAILS CLOSED" \
  "__atomic_load_8" "${TMP_ROOT}/bad-a2-atomic8"

expect_fail "15. Corrupted SHA256SUMS digest FAILS CLOSED" \
  "SHA256SUMS mismatch for \`rootfs.tar\`" "${TMP_ROOT}/bad-sha256sums"
expect_fail "16. rootfs.tar missing from SHA256SUMS FAILS CLOSED" \
  "rootfs.tar is present on stick but missing from root SHA256SUMS" "${TMP_ROOT}/bad-missing-rootfs-sum"
expect_fail "17. Symlinked payload (boot/zImage) FAILS CLOSED" \
  "symlink forbidden: boot/zImage" "${TMP_ROOT}/bad-symlink"

expect_fail "18. Missing exact 178-char Kenatia .up trigger FAILS CLOSED" \
  "missing exact 178-char Kenatia .up trigger" "${TMP_ROOT}/bad-missing-up"
expect_fail "19. Stray extra *.up file at USB root FAILS CLOSED" \
  "unexpected stray *.up" "${TMP_ROOT}/bad-stray-up"
expect_fail "20. Tampered mzd-bootstrap/mzd-oem-prompt.sh FAILS CLOSED" \
  "mzd-bootstrap/mzd-oem-prompt.sh SHA-256 mismatch" "${TMP_ROOT}/bad-bootstrap-sha"
expect_fail "21. Accidental UNINSTALL_MZD_BOOTSTRAP marker FAILS CLOSED" \
  "UNINSTALL_MZD_BOOTSTRAP" "${TMP_ROOT}/bad-uninstall-marker"

expect_fail "22. Retired legacy mzd_boot_initramfs manifest key FAILS CLOSED" \
  "unknown top-level key \`mzd_boot_initramfs\`" "${TMP_ROOT}/bad-retired-mzd-boot-ir-key"
expect_fail "23. Retired stray boot/mzd-boot-initramfs.cpio.zst bloat file FAILS CLOSED" \
  "retired legacy mzd-boot initramfs file found on stick" "${TMP_ROOT}/bad-stray-mzd-boot-ir-file"

if command -v zstd >/dev/null 2>&1; then
  expect_pass "24a. Valid multi-member zstd+overlay guest-initramfs.cpio.zst PASSES" \
    "${TMP_ROOT}/valid-zstd-concat"
  expect_fail "24b. Lobotomized cprxd in overlay appended after zstd frame FAILS CLOSED" \
    "boot/guest-initramfs.cpio.zst:/usr/bin/cprxd" "${TMP_ROOT}/bad-zstd-concat-cprxd"
  expect_fail "24c. Lobotomized cprxd inside zstd-compressed base frame FAILS CLOSED" \
    "missing DT_NEEDED \`libdbus-1.so.3\`" "${TMP_ROOT}/bad-zstd-inner-cprxd"
  expect_pass "24c2. Backwards-compatible --require-zstd alias PASSES on valid zstd stick" \
    --require-zstd "${TMP_ROOT}/valid-zstd-concat"
else
  echo "  [INFO] zstd CLI not installed in container; skipping zstd-decompression tests (24a-24c2)"
fi

# 24d-24f (P1-1): Verify missing-zstd behavior on EVERY platform (by hiding brew zstd when absent
# from /usr/bin:/bin, or directly in containers without zstd!)
if [ ! -x /usr/bin/zstd ] && [ ! -x /bin/zstd ] && [ ! -x /usr/bin/unzstd ] && [ ! -x /bin/unzstd ]; then
  ZSTD_FAIL_TARGET="${TMP_ROOT}/synth-zstd-only"
  if [ -d "${TMP_ROOT}/bad-zstd-inner-cprxd" ]; then
    ZSTD_FAIL_TARGET="${TMP_ROOT}/bad-zstd-inner-cprxd"
  fi
  OUT_DEFZ=""
  RC_DEFZ=0
  OUT_DEFZ="$(PATH=/usr/bin:/bin "${VERIFIER}" "${ZSTD_FAIL_TARGET}" 2>&1)" || RC_DEFZ=$?
  if [ "${RC_DEFZ}" -ne 0 ] \
     && printf '%s\n' "${OUT_DEFZ}" | grep -Fq -- "zstd decompressor not installed" \
     && ! printf '%s\n' "${OUT_DEFZ}" | grep -Fq -- "[PASS] No cprxd binary present"; then
    pass "24d. P1-1: Default invocation FAILS CLOSED on .cpio.zst when zstd is missing (never false-passes)"
  else
    fail "24d. P1-1: Default invocation failed to fail closed cleanly without zstd (rc=${RC_DEFZ})"
    printf '%s\n' "${OUT_DEFZ}" >&2
  fi

  OUT_ALLOW_BAD=""
  RC_ALLOW_BAD=0
  OUT_ALLOW_BAD="$(PATH=/usr/bin:/bin "${VERIFIER}" --allow-missing-zstd "${TMP_ROOT}/synth-zstd-bad-overlay" 2>&1)" || RC_ALLOW_BAD=$?
  if [ "${RC_ALLOW_BAD}" -ne 0 ] \
     && printf '%s\n' "${OUT_ALLOW_BAD}" | grep -Fq -- "boot/guest-initramfs.cpio.zst:/usr/bin/cprxd"; then
    pass "24e. P1-1: --allow-missing-zstd STILL walks RFC 8878 frame boundary and catches lobotomized appended overlay cprxd"
  else
    fail "24e. P1-1: --allow-missing-zstd failed to catch lobotomized appended overlay cprxd (rc=${RC_ALLOW_BAD})"
    printf '%s\n' "${OUT_ALLOW_BAD}" >&2
  fi

  OUT_ALLOW_OK=""
  RC_ALLOW_OK=0
  OUT_ALLOW_OK="$(PATH=/usr/bin:/bin "${VERIFIER}" --allow-missing-zstd "${TMP_ROOT}/synth-zstd-only" 2>&1)" || RC_ALLOW_OK=$?
  if [ "${RC_ALLOW_OK}" -eq 0 ] \
     && printf '%s\n' "${OUT_ALLOW_OK}" | grep -Fq -- "[WARN] No cprxd binary verified" \
     && ! printf '%s\n' "${OUT_ALLOW_OK}" | grep -Fq -- "[PASS] No cprxd binary present"; then
    pass "24f. P1-1: --allow-missing-zstd emits [WARN] (never [PASS] No cprxd binary present) when zstd frames were skipped"
  else
    fail "24f. P1-1: --allow-missing-zstd did not warn cleanly (rc=${RC_ALLOW_OK})"
    printf '%s\n' "${OUT_ALLOW_OK}" >&2
  fi
fi

# 28 (P2-1): Truncated gzip member fails closed even when inner CPIO reached TRAILER!!!
expect_fail "28. P2-1: Truncated gzip initramfs member (missing EOF/trailer) FAILS CLOSED" \
  "truncated gzip member" "${TMP_ROOT}/bad-trunc-gzip"

# 29 (P2-2): Symlinked rootfs.tar still reported visibly when root SHA256SUMS is missing
expect_fail "29. P2-2: Symlinked rootfs.tar reported visibly even when SHA256SUMS is missing" \
  "rootfs.tar: symlink forbidden: rootfs.tar" "${TMP_ROOT}/bad-symlink-rootfs-nosums"

# 30: cprxd.sh service hook vaulted CarPlay dir + CPRX_NAME + fail-loudly checks
expect_pass "30a. Real repo cprxd.sh hook inside rootfs.tar & guest-initramfs PASSES" \
  "${TMP_ROOT}/valid-with-cprxd-hook"
expect_fail "30b. Stale cprxd.sh with unpersisted /var/lib/mzd/cprxd in rootfs.tar FAILS CLOSED" \
  "unpersisted /var/lib/mzd/cprxd" "${TMP_ROOT}/bad-cprxd-hook-unpersisted-tar"
expect_fail "30c. Stale cprxd.sh with unpersisted /var/lib/mzd/cprxd in guest-initramfs FAILS CLOSED" \
  "boot/guest-initramfs.cpio.gz:/etc/mzd/services.d/cprxd.sh" "${TMP_ROOT}/bad-cprxd-hook-unpersisted-ir"
expect_fail "30d. cprxd.sh missing CPRX_NAME export FAILS CLOSED" \
  "missing \`export CPRX_NAME=...\`" "${TMP_ROOT}/bad-cprxd-hook-no-name"
expect_fail "30e. cprxd.sh silently exiting 0 on missing binary FAILS CLOSED" \
  "silently exits 0" "${TMP_ROOT}/bad-cprxd-hook-silent-exit0"

# 31: mzd-pack PR-2 `id` + `[sha256].rootfs_tar` acceptance & fail-closed checks
expect_pass "31a. cmu-boot.toml with valid id + matching [sha256].rootfs_tar PASSES" \
  "${TMP_ROOT}/valid-with-id-and-rootfs-sha"
expect_fail "31b. cmu-boot.toml with invalid id slug FAILS CLOSED" \
  "invalid id" "${TMP_ROOT}/bad-manifest-id"
expect_fail "31c. cmu-boot.toml [sha256].rootfs_tar disagreeing with SHA256SUMS FAILS CLOSED" \
  "disagrees with rootfs.tar" "${TMP_ROOT}/bad-manifest-rootfs-sha"
expect_fail "31d. cmu-boot.toml duplicate rootfs_tar + rootfs_tar_sha256 FAILS CLOSED" \
  "duplicate [sha256] rootfs_tar" "${TMP_ROOT}/bad-manifest-dup-rootfs-sha"

# 27. Live integration with real boot/usb-bootstrapper/build-usb-bootstrapper.sh
BS_BUILDER="${REPO_DIR}/boot/usb-bootstrapper/build-usb-bootstrapper.sh"
if [ -x "${BS_BUILDER}" ]; then
  REAL_BS_STICK="${TMP_ROOT}/real-bootstrapper-stick"
  cp -R "${TMP_ROOT}/valid-non-carplay" "${REAL_BS_STICK}"
  cp -f "${TMP_ROOT}/valid-consumer/mzd-carrier" "${REAL_BS_STICK}/mzd-carrier"
  "${BS_BUILDER}" --out-dir "${REAL_BS_STICK}" >/dev/null
  expect_pass "27. Real build-usb-bootstrapper.sh output integrated on consumer stick PASSES" "${REAL_BS_STICK}"
fi

# 25. Explicit --mzd-pack / --mzd-boot cross-check flags
MOCK_OK="${TMP_ROOT}/mock-ok.sh"
MOCK_FAIL="${TMP_ROOT}/mock-fail.sh"
cat > "${MOCK_OK}" << 'EOF'
#!/usr/bin/env bash
exit 0
EOF
cat > "${MOCK_FAIL}" << 'EOF'
#!/usr/bin/env bash
echo "simulated verifier error" >&2
exit 1
EOF
chmod +x "${MOCK_OK}" "${MOCK_FAIL}"

expect_pass "25a. Explicit --mzd-pack & --mzd-boot passing hooks PASS" \
  --mzd-pack "${MOCK_OK}" --mzd-boot "${MOCK_OK}" "${TMP_ROOT}/valid-consumer"
expect_fail "25b. Explicit --mzd-pack failing hook FAILS CLOSED" \
  "mzd-pack verify --dir failed" \
  --mzd-pack "${MOCK_FAIL}" "${TMP_ROOT}/valid-consumer"
expect_fail "25c. Explicit --mzd-boot failing hook FAILS CLOSED" \
  "mzd-boot verify-bundle --boot-dir --json failed" \
  --mzd-boot "${MOCK_FAIL}" "${TMP_ROOT}/valid-consumer"
expect_fail "25d. Non-executable --mzd-pack path FAILS CLOSED" \
  "--mzd-pack binary not executable" \
  --mzd-pack "${TMP_ROOT}/does-not-exist" "${TMP_ROOT}/valid-consumer"

# 32: Two-Stage (#37 + #38) Stage 1 MZD1 + Stage 2 overlay + slot_initramfs verification
expect_pass "32a. Valid Two-Stage consumer stick (MZD1 + gzip stage2-overlay + slot_initramfs) PASSES" \
  "${TMP_ROOT}/valid-two-stage"
expect_fail "32b. Tampered MZD1 payload CRC-32 in stage1_bin FAILS CLOSED" \
  "MZD1 payload_crc32 mismatch" "${TMP_ROOT}/bad-two-stage-mzd1-crc"
expect_fail "32c. Unpaired stage1_bin without stage2_overlay FAILS CLOSED" \
  "must declare \`stage1_bin\` and \`stage2_overlay\` together" "${TMP_ROOT}/bad-two-stage-unpaired"
expect_fail "32d. Dynamically-linked /mzd-boot inside stage2_overlay FAILS CLOSED" \
  "failed stripped static ARMv7 musl ELF check" "${TMP_ROOT}/bad-two-stage-glibc-mzd-boot"
expect_fail "32e. stage2_overlay missing /mzd-boot PID-1 binary FAILS CLOSED" \
  "missing required \`/mzd-boot\` PID-1 binary" "${TMP_ROOT}/bad-two-stage-missing-mzd-boot"
expect_fail "32f. stage1_bin missing from root SHA256SUMS FAILS CLOSED" \
  "SHA256SUMS missing manifest \`stage1_bin\` entry" "${TMP_ROOT}/bad-two-stage-missing-sums"
expect_fail "32g. P1-3: xz-compressed slot_initramfs FAILS CLOSED" \
  "xz is unsupported by Stage 1" "${TMP_ROOT}/bad-two-stage-xz-slot-ir"
expect_fail "32h. slot_initramfs missing wl128x-nvs.bin FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/wl128x-nvs.bin (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-wl-nvs"
expect_fail "32i. slot_initramfs missing TIInit_10.6.15.bts FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/TIInit_10.6.15.bts (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-bts"
expect_fail "32j. slot_initramfs missing v4l-coda960-imx6q.bin FAILS CLOSED" \
  "/lib/firmware/v4l-coda960-imx6q.bin (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-vpu"
expect_fail "32k. slot_initramfs missing regulatory.db FAILS CLOSED" \
  "/lib/firmware/regulatory.db (missing)" "${TMP_ROOT}/bad-two-stage-slot-no-regdb"
expect_fail "32l. slot_initramfs dangling wl128x-nvs.bin symlink FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/wl128x-nvs.bin (dangling symlink" "${TMP_ROOT}/bad-two-stage-slot-dangling-nvs"
expect_fail "32m. Legacy abi_ver=1 Stage 1 MZD1 FAILS CLOSED (MZB1 v2 abi_ver>=2 required)" \
  "MZD1 abi_ver=1 < 2" "${TMP_ROOT}/bad-two-stage-mzd1-abi1"
expect_pass "32n. LZ4-legacy slot_initramfs with static ARMv7 ELF /init (no busybox/wl128x-fw) PASSES" \
  "${TMP_ROOT}/valid-two-stage-lz4-static-init"
expect_fail "32o. LZ4-legacy slot_initramfs with dynamically-linked /init FAILS CLOSED" \
  "failed stripped static ARMv7 musl ELF check" "${TMP_ROOT}/bad-two-stage-lz4-glibc-init"
expect_fail "32p. LZ4-legacy slot_initramfs missing TIInit_10.6.15.bts FAILS CLOSED" \
  "/lib/firmware/ti-connectivity/TIInit_10.6.15.bts (missing)" "${TMP_ROOT}/bad-two-stage-lz4-no-bts"
expect_fail "32q. LZ4-legacy slot_initramfs with empty 0-byte /init FAILS CLOSED" \
  "missing or empty /init inside slot_initramfs" "${TMP_ROOT}/bad-two-stage-lz4-empty-init"
expect_fail "32r. LZ4-legacy slot_initramfs missing /init FAILS CLOSED" \
  "missing or empty /init inside slot_initramfs" "${TMP_ROOT}/bad-two-stage-lz4-missing-init"

# 33: Fail-loud Mesa shader-cache contract checks (etnaviv_dri.so / libgallium-*.so)
expect_pass "33a. Mesa 24.0.9 etnaviv_dri.so + usr/share/mzd/mesa-profile.txt (shader_cache=enabled) PASSES" \
  "${TMP_ROOT}/valid-mesa24-shader-cache"
expect_pass "33b. Mesa 25.0.0 libgallium-*.so + usr/share/greenlight/mesa-profile.txt (shader_cache=enabled) PASSES" \
  "${TMP_ROOT}/valid-mesa25-gallium-shader-cache"
expect_fail "33c. etnaviv_dri.so in rootfs.tar missing mesa-profile.txt FAILS CLOSED" \
  "mesa-profile.txt is missing" "${TMP_ROOT}/bad-mesa-missing-profile-tar"
expect_fail "33d. etnaviv_dri.so in guest-initramfs missing mesa-profile.txt FAILS CLOSED" \
  "boot/guest-initramfs.cpio.gz: Mesa driver(s) present" "${TMP_ROOT}/bad-mesa-missing-profile-ir"
expect_fail "33e. etnaviv_dri.so with shader_cache=disabled FAILS CLOSED" \
  "shader_cache=disabled (must be exactly 'enabled')" "${TMP_ROOT}/bad-mesa-disabled-cache"
expect_fail "33f. Stale Mesa 22.3.6 (even with shader_cache=enabled) FAILS CLOSED" \
  "stale mesa_ver=22.3.6" "${TMP_ROOT}/bad-mesa-stale-22-3-6"
expect_fail "33g. Symlinked mesa-profile.txt FAILS CLOSED" \
  "must be a regular file, not a symlink" "${TMP_ROOT}/bad-mesa-symlink-profile"

# 34: Optional OS-sourced boot/install-tips.txt in SHA256SUMS
expect_pass "34a. Valid stick with optional boot/install-tips.txt in SHA256SUMS PASSES" \
  "${TMP_ROOT}/valid-install-tips"
expect_fail "34b. Tampered boot/install-tips.txt FAILS CLOSED via SHA256SUMS" \
  "SHA256SUMS mismatch for \`boot/install-tips.txt\`" "${TMP_ROOT}/bad-tampered-install-tips"

# 26. Symlinked <USB_DIR> itself must fail closed
ln -s "${TMP_ROOT}/valid-consumer" "${TMP_ROOT}/symlink-root"
expect_fail "26. Symlinked <USB_DIR> FAILS CLOSED" \
  "<USB_DIR> must not be a symlink" "${TMP_ROOT}/symlink-root"

# 35a. Untrusted CWD & caller PYTHONPATH must NEVER hijack verify_stick or stdlib (python3 -I -B)
HIJACK_DIR="${TMP_ROOT}/untrusted-cwd-hijack"
mkdir -p "${HIJACK_DIR}/verify_stick"
cat > "${HIJACK_DIR}/verify_stick/__init__.py" << 'EOF'
print("HIJACKED_INIT")
EOF
cat > "${HIJACK_DIR}/verify_stick/runner.py" << 'EOF'
def main():
    print("HIJACKED_RUNNER")
EOF
cat > "${HIJACK_DIR}/hashlib.py" << 'EOF'
raise RuntimeError("HIJACKED_HASHLIB")
EOF
OUT_HIJACK=""
RC_HIJACK=0
OUT_HIJACK="$(cd "${HIJACK_DIR}" && PYTHONPATH="${HIJACK_DIR}" "${VERIFIER}" "${HIJACK_DIR}" 2>&1)" || RC_HIJACK=$?
if [ "${RC_HIJACK}" -ne 0 ] \
   && printf '%s\n' "${OUT_HIJACK}" | grep -Fq -- "cmu-boot.toml: missing path: cmu-boot.toml" \
   && ! printf '%s\n' "${OUT_HIJACK}" | grep -Fq -- "HIJACKED_"; then
  pass "35a. Untrusted CWD + hostile PYTHONPATH cannot hijack verify_stick or hashlib (fails closed)"
else
  fail "35a. Untrusted CWD hijack test did not fail closed cleanly (rc=${RC_HIJACK})"
  printf '%s\n' "${OUT_HIJACK}" >&2
fi

# 35b. Symlinked verifier invocation (chained + relative symlinks from external CWD) resolves lib dir
mkdir -p "${TMP_ROOT}/symbin/sub"
ln -s "${VERIFIER}" "${TMP_ROOT}/symbin/verify-link-abs"
ln -s "../verify-link-abs" "${TMP_ROOT}/symbin/sub/verify-link-rel"
OUT_SYMLINK=""
if OUT_SYMLINK="$(cd /tmp && "${TMP_ROOT}/symbin/sub/verify-link-rel" "${TMP_ROOT}/valid-consumer" 2>&1)"; then
  pass "35b. Chained relative+absolute symlinked verify-consumer-stick.sh passes from /tmp"
else
  fail "35b. Symlinked verify-consumer-stick.sh failed"
  printf '%s\n' "${OUT_SYMLINK}" >&2
fi

echo ""
echo "=== Summary: ${PASS_CNT} passed, ${FAIL_CNT} failed ==="
if [ "${FAIL_CNT}" -ne 0 ]; then
  exit 1
fi
exit 0
