#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Early-boot menu trigger, Path A MZB1 v2 boot dispatcher, reboot intents & bench-stdin.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 20l: Early-boot Commander-only mzd-boot menu trigger (0 ms normal boot) & supervise.sh recovery menu handoff
BM_DIR="${TMP_ROOT}/boot-menu-init"
mkdir -p "$BM_DIR"
BM_LOG="${BM_DIR}/mzd-boot.log"
BM_MOCK="${BM_DIR}/mock-mzd-boot"
cat > "$BM_MOCK" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$BM_LOG"
if [ "\$1" = "menu" ] && [ "\$2" = "--check-trigger" ]; then
    exit \${MOCK_TRIGGER_RC:-1}
fi
exit \${MOCK_MENU_RC:-0}
EOF
chmod 755 "$BM_MOCK"
printf 'TOOB' > "${BM_DIR}/stock.bin"

# 1. Normal Fast-Boot (--check-trigger rc=1): zero interactive menu launch, zero marker
rm -f "$BM_LOG"
rm -rf "${BM_DIR}/run1"
MOCK_TRIGGER_RC=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run1'"
assert_eq "$(cat "$BM_LOG" 2>/dev/null || echo none)" "menu --check-trigger" \
    "Phase 2 init: normal boot checks trigger once and skips interactive menu (0 ms DRM overhead)"
if [ ! -e "${BM_DIR}/run1/menu-ran" ]; then
    pass "Phase 2 init: normal boot writes zero menu-ran marker"
else
    fail "Phase 2 init: normal boot unexpectedly wrote menu-ran marker"
fi

# 2. Triggered (--check-trigger rc=0): runs interactive menu before mzdd and writes menu-ran
rm -f "$BM_LOG"
rm -rf "${BM_DIR}/run2"
MOCK_TRIGGER_RC=0 sh -c ". '${INIT_DIR}/lib-runtime.sh'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run2'"
if grep -Fq "menu --stock-toob ${BM_DIR}/stock.bin --drm-device /dev/dri/card1" "$BM_LOG" \
    && [ -f "${BM_DIR}/run2/menu-ran" ]; then
    pass "Phase 2 init: triggered boot runs interactive mzd-boot menu and stamps menu-ran"
else
    fail "Phase 2 init: triggered boot did not run interactive menu ($(cat "$BM_LOG" 2>/dev/null || echo none))"
fi

# 2b. P2-1: Reverse preemption (rc=12) or non-zero exit from menu MUST NOT stamp menu-ran
rm -f "$BM_LOG"
rm -rf "${BM_DIR}/run2b"
MOCK_TRIGGER_RC=0 MOCK_MENU_RC=12 sh -c ". '${INIT_DIR}/lib-runtime.sh'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run2b'"
if [ ! -e "${BM_DIR}/run2b/menu-ran" ]; then
    pass "Phase 2 init (P2-1): Reverse-preempted menu (rc=12) does not stamp menu-ran"
else
    fail "Phase 2 init (P2-1): Reverse-preempted menu unexpectedly stamped menu-ran"
fi

# 3. Cmdline mzd_boot.skip_menu=1 bypasses even --check-trigger
printf 'console=ttymxc1,115200 mzd_boot.skip_menu=1\n' > "${BM_DIR}/cmd-skip"
rm -f "$BM_LOG"
MOCK_TRIGGER_RC=0 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${BM_DIR}/cmd-skip'; maybe_run_early_boot_menu '${BM_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${BM_DIR}/run3'"
if [ ! -e "$BM_LOG" ]; then
    pass "Phase 2 init: cmdline mzd_boot.skip_menu=1 bypasses early-boot menu trigger cleanly"
else
    fail "Phase 2 init: mzd_boot.skip_menu=1 still invoked mzd-boot"
fi

# 4. supervise.sh 3 crashes in <=30s invokes MZD_MENU_BIN --recovery first, and falls back to kexec-stock on menu error
rm -f "$BM_LOG" "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${BM_DIR}/sup-m1" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 \
    MZD_MENU_BIN="$BM_MOCK" MOCK_MENU_RC=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${BM_DIR}/sup-m1.log" 65536 --crash-rescue-stock "${BM_DIR}/stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
assert_eq "$(cat "$BM_LOG" 2>/dev/null || echo none)" "menu --recovery --stock-toob ${BM_DIR}/stock.bin" \
    "Phase 2 supervise: 3x crash loop invokes mzd-boot menu --recovery"
if [ ! -e "$RESCUE_BOOT_LOG" ]; then
    pass "Phase 2 supervise: successful recovery menu skips duplicate kexec-stock fallback"
else
    fail "Phase 2 supervise: unexpectedly ran kexec-stock after recovery menu succeeded"
fi

rm -f "$BM_LOG" "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${BM_DIR}/sup-m2" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 \
    MZD_MENU_BIN="$BM_MOCK" MOCK_MENU_RC=1 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${BM_DIR}/sup-m2.log" 65536 --crash-rescue-stock "${BM_DIR}/stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
assert_eq "$(cat "$RESCUE_BOOT_LOG" 2>/dev/null || echo none)" "kexec-stock --ffx00-image ${BM_DIR}/stock.bin" \
    "Phase 2 supervise: falls back cleanly to kexec-stock if recovery menu returns non-zero"

# 20m: Single-Slot `MZB1 v2` (`p4:/mzd-boot/os/`) boot dispatcher & retirement of legacy A/B `boot-state.toml`
P3_DIR="${TMP_ROOT}/path-a-p3"
mkdir -p "${P3_DIR}/mnt/mzd-boot/os/rootfs/sbin" "${P3_DIR}/run-empty" "${P3_DIR}/run-menu"
cat > "${P3_DIR}/mnt/mzd-boot/os/meta.toml" << 'EOF'
schema = 1
id = "greenlight"
name = "Greenlight"
version = "2.0.0"
rootfs_tar_sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
EOF
printf '#!/bin/sh\nexit 0\n' > "${P3_DIR}/mnt/mzd-boot/os/rootfs/sbin/init"
chmod 755 "${P3_DIR}/mnt/mzd-boot/os/rootfs/sbin/init"
: > "${P3_DIR}/run-menu/menu-ran"
P3_LOG="${P3_DIR}/mzd-boot.log"
P3_MOCK="${P3_DIR}/mock-mzd-boot"
cat > "$P3_MOCK" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$P3_LOG"
exit 1
EOF
chmod 755 "$P3_MOCK"

# 1. Stage 1 `mzd_boot.target=os` dispatches `p4:/mzd-boot/os/rootfs` read-only with zero `boot-state` calls
rm -f "$P3_LOG" "${P3_DIR}/run-empty/p3-booted"
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os mzd_boot.attempt=1/3\n' > "${P3_DIR}/cmd-s1-os"
p3_out=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_DIR}/cmd-s1-os'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${P3_DIR}/run-empty'")
assert_eq "$p3_out" "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root rootfs=${P3_DIR}/mnt/mzd-boot/os/rootfs init=/sbin/init os=Greenlight" \
    "Two-Stage p4: Stage 1 target=os switch_root dispatches executable /sbin/init cleanly"
if [ ! -e "$P3_LOG" ] && grep -Fxq 'target=os' "${P3_DIR}/run-empty/p3-booted"; then
    pass "Two-Stage p4: Stage 1 target=os never invokes retired mzd-boot boot-state and stamps target=os"
else
    fail "Two-Stage p4: unexpected mzd-boot invocation or missing target=os stamp"
fi

# 2. Non-Stage-1 boot (no mzd_boot.stage1_ver/target=os) returns 1 cleanly (legacy boot-state.toml dispatcher retired)
rm -f "$P3_LOG" "${P3_DIR}/run-empty/p3-booted"
printf 'console=ttymxc1,115200\n' > "${P3_DIR}/cmd-no-s1"
if ! MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_DIR}/cmd-no-s1'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${P3_DIR}/run-empty'" && [ ! -e "$P3_LOG" ]; then
    pass "Two-Stage p4: non-Stage-1 boot declines dispatch without invoking retired boot-state select"
else
    fail "Two-Stage p4: non-Stage-1 boot unexpectedly dispatched or invoked mzd-boot"
fi

# 3. Cmdline mzd_boot.skip_p3=1 and mzd_boot.live_usb=1 bypass Path A cleanly (0 ms)
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os mzd_boot.skip_p3=1\n' > "${P3_DIR}/cmd-skip-p3"
rm -f "$P3_LOG"
if ! MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_DIR}/cmd-skip-p3'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${BM_DIR}/stock.bin' '/dev/dri/card1' '${P3_DIR}/run-empty'" && [ ! -e "$P3_LOG" ]; then
    pass "Two-Stage p4: cmdline mzd_boot.skip_p3=1 bypasses mmcblk0p4 dispatch cleanly"
else
    fail "Two-Stage p4: mzd_boot.skip_p3=1 failed to bypass mmcblk0p4 dispatch"
fi

# 4. Static wiring in /init and settle-boot.sh (MZB1 v2 sole settle authority; legacy boot-state settle retired)
if grep -Fq 'try_path_a_mmcblk0p3_boot' "${INIT_ALL[@]}" \
    && grep -Fq 'settle_mzb1_boot_state' "${INIT_DIR}/settle-boot.sh" \
    && ! grep -Fq 'settle_path_a_boot_state' "${INIT_DIR}/settle-boot.sh" \
    && ! grep -Fq 'settle_path_a_boot_state' "${RT_ALL[@]}"; then
    pass "Two-Stage p4: /init and settle-boot.sh wire Stage 1 dispatch and MZB1 v2 settle (legacy boot-state settle retired)"
else
    fail "Two-Stage p4: missing /init or settle-boot.sh MZB1 v2 wiring or legacy settle still present"
fi

# 5. P0-1: Post-switch_root handoff preserves ffx00-stock.bin, stamps p3-booted guard,
#    blocks menu & p4 re-entry even after parse_cmdline resets MZD_SKIP_P3_BOOT=0, and mounts
#    writable tmpfs on /run, /tmp, /var, /mnt!
P3_SR_DIR="${P3_DIR}/p3-switch-root-p0-1"
mkdir -p "${P3_SR_DIR}/lib/stock" "${P3_SR_DIR}/run-boot"
printf 'TOOB_STOCK_3035_BYTES' > "${P3_SR_DIR}/lib/stock/ffx00-stock.bin"
P3_RF_SHA="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; prepare_p3_switch_root_handoff '${P3_SR_DIR}/lib/stock/ffx00-stock.bin' '${P3_SR_DIR}/run-boot' 'os' 'greenlight' '0.5.0' '${P3_RF_SHA}'" \
    && cmp -s "${P3_SR_DIR}/lib/stock/ffx00-stock.bin" "${P3_SR_DIR}/run-boot/ffx00-stock.bin" \
    && grep -Fxq 'target=os' "${P3_SR_DIR}/run-boot/p3-booted" \
    && grep -Fxq 'OS_ID=greenlight' "${P3_SR_DIR}/run-boot/p3-booted" \
    && grep -Fxq 'OS_VERSION=0.5.0' "${P3_SR_DIR}/run-boot/p3-booted" \
    && grep -Fxq "ROOTFS_TAR_SHA256=${P3_RF_SHA}" "${P3_SR_DIR}/run-boot/p3-booted"; then
    pass "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff preserves ffx00-stock.bin and stamps target + OS_ID/OS_VERSION/ROOTFS_TAR_SHA256 in p3-booted"
else
    fail "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff failed"
fi

# Legacy 3-arg call (empty OS_ID/OS_VERSION/ROOTFS_TAR_SHA256) MUST still exit 0, create p3-booted,
# and leave zero leftover p3-booted.tmp (POSIX `if` exit status regression check)!
P3_SR_EMPTY="${P3_DIR}/p3-switch-root-empty-id"
mkdir -p "${P3_SR_EMPTY}/run-boot"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; prepare_p3_switch_root_handoff '' '${P3_SR_EMPTY}/run-boot' 'os'" \
    && [ -f "${P3_SR_EMPTY}/run-boot/p3-booted" ] \
    && [ ! -e "${P3_SR_EMPTY}/run-boot/p3-booted.tmp" ] \
    && grep -Fxq 'target=os' "${P3_SR_EMPTY}/run-boot/p3-booted" \
    && ! grep -q '^OS_ID=\|^OS_VERSION=\|^ROOTFS_TAR_SHA256=' "${P3_SR_EMPTY}/run-boot/p3-booted"; then
    pass "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff 3-arg empty-identity call exits 0 and creates clean p3-booted"
else
    fail "Two-Stage p4 (P0-1/P1-2): prepare_p3_switch_root_handoff 3-arg empty-identity call failed"
fi

# Fallback stock resolution when /lib/stock/ffx00-stock.bin was wiped by switch_root
resolved_stock=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_stock_toob_path '${P3_SR_DIR}/nonexistent/ffx00-stock.bin' '${P3_SR_DIR}/run-boot/ffx00-stock.bin'")
assert_eq "$resolved_stock" "${P3_SR_DIR}/run-boot/ffx00-stock.bin" "Path A p3 (P0-1): resolve_stock_toob_path falls back to /run/mzd-boot/ffx00-stock.bin post-switch_root"

# Post-switch_root guard blocks BOTH maybe_run_early_boot_menu AND try_path_a_mmcblk0p3_boot
# even after parse_cmdline resets MZD_SKIP_P3_BOOT=0!
rm -f "$BM_LOG" "$P3_LOG"
printf 'greenlight.direct_ibc=1\n' > "${P3_SR_DIR}/cmdline"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_SR_DIR}/cmdline'; maybe_run_early_boot_menu '${BM_MOCK}' '${P3_SR_DIR}/run-boot/ffx00-stock.bin' '/dev/dri/card1' '${P3_SR_DIR}/run-boot'" \
    && [ ! -e "$BM_LOG" ]; then
    pass "Path A p3 (P0-1): p3-booted guard suppresses early boot menu re-entry post-switch_root"
else
    fail "Path A p3 (P0-1): early boot menu re-ran despite p3-booted guard!"
fi

if ! MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${P3_SR_DIR}/cmdline'; try_path_a_mmcblk0p3_boot /dev/null '${P3_DIR}/mnt' '${P3_MOCK}' '${P3_SR_DIR}/run-boot/ffx00-stock.bin' '/dev/dri/card1' '${P3_SR_DIR}/run-boot'" \
    && [ ! -e "$P3_LOG" ]; then
    pass "Path A p3 (P0-1): p3-booted guard suppresses Path A p3 re-entry after parse_cmdline reset"
else
    fail "Path A p3 (P0-1): try_path_a_mmcblk0p3_boot re-ran despite p3-booted guard!"
fi

# Verify /init mounts writable tmpfs for /run, /tmp, /var, /mnt on ro rootfs, moves /run across
# switch_root, unmounts $p3_mnt before switch_root, and defers run_early_wdi_kicker after p3 boot.
wdi_line=$(grep -n 'run_early_wdi_kicker /sys/class/gpio /run/mzd/healthy' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
p3_line=$(grep -n 'try_path_a_mmcblk0p3_boot ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if [ -n "$wdi_line" ] && [ -n "$p3_line" ] && [ "$wdi_line" -gt "$p3_line" ] \
    && grep -Fq 'tmpfs /run' "${INIT_ALL[@]}" \
    && grep -Fq 'tmpfs /tmp' "${INIT_ALL[@]}" \
    && grep -Fq 'tmpfs /var' "${INIT_ALL[@]}" \
    && grep -Fq 'tmpfs /mnt' "${INIT_ALL[@]}" \
    && grep -Fq 'mount --move /run /newroot/run' "${RT_ALL[@]}" \
    && ! grep -Fq 'maybe_run_pending_stock_pid1_helper' "${INIT_ALL[@]}" \
    && ! grep -Fq 'maybe_run_pending_stock_pid1_helper' "${RT_ALL[@]}"; then
    pass "Path A p3 (#37 PR-4): /init mounts ro-safe tmpfs, moves /run, defers WDI kicker, and retired legacy pending-pid1 juggling"
else
    fail "Path A p3 (#37 PR-4): /init missing ro-safe tmpfs, /run move, deferred WDI kicker (wdi=$wdi_line p3=$p3_line), or legacy pending-pid1 juggling still present"
fi

# 10. P1-2: ensure_direct_ibc_cmdline guarantees direct_ibc=1 and strips transient Live-USB flags.
norm_cl=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_direct_ibc_cmdline 'console=ttymxc1,115200 mzd_boot.live_usb=1 mzd_boot.stock_pid1=1'")
assert_eq "$norm_cl" "console=ttymxc1,115200 mzd.direct_ibc=1" "Path A p3 (P1-2): ensure_direct_ibc_cmdline strips live flags and appends mzd.direct_ibc=1"
norm_cl2=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_direct_ibc_cmdline 'greenlight.direct_ibc=1 mzd.bench=1'")
assert_eq "$norm_cl2" "greenlight.direct_ibc=1 mzd.bench=1" "Path A p3 (P1-2): ensure_direct_ibc_cmdline preserves existing greenlight.direct_ibc=1"

# 11. Path A BusyBox applet guarantees: build-base-image.sh must stage & fail-closed verify
#     switch_root and sha256sum symlinks, and lib-runtime.sh must guard switch_root before
#     mount --move, move /run before /dev, and prefer /bin/busybox switch_root fallback.
bb_loop=$(sed -n '/for app in sh ash/,/ln -sf busybox "\$STAGE\/bin\/\$app"/p' "${REPO_DIR}/bsp/scripts/lib/base-image-container-initramfs.sh")
sr_run_line=$(grep -n 'mount --move /run /newroot/run' "${INIT_DIR}/lib-runtime-boot.sh" | head -n 1 | cut -d: -f1)
sr_dev_line=$(grep -n 'mount --move /dev /newroot/dev' "${INIT_DIR}/lib-runtime-boot.sh" | head -n 1 | cut -d: -f1)
if printf '%s\n' "$bb_loop" | grep -Eq '(^|[[:space:]])switch_root([[:space:]]|;|$)' \
    && printf '%s\n' "$bb_loop" | grep -Eq '(^|[[:space:]])sha256sum([[:space:]]|;|$)' \
    && grep -Fq 'REQ_APPLETS_PYEOF' "${BUILD_ALL[@]}" \
    && grep -Fq 'exec /bin/busybox switch_root /newroot "$s1_init"' "${RT_ALL[@]}" \
    && grep -Fq 'PATH_A_DISPATCH_FAIL: switch_root unavailable' "${RT_ALL[@]}" \
    && [ -n "$sr_run_line" ] && [ -n "$sr_dev_line" ] && [ "$sr_run_line" -lt "$sr_dev_line" ]; then
    pass "Path A p3: BusyBox stages & verifies switch_root + sha256sum and lib-runtime.sh guards exec switch_root cleanly"
else
    fail "Path A p3: missing switch_root/sha256sum BusyBox staging, /run-before-/dev move, or /bin/busybox switch_root guard"
fi

# 12. Bookworm sysroot busybox-static:armhf extraction guard: must use explicit canonical
#     /bin/busybox -> /usr/bin/busybox paths (never unanchored `find ... -name busybox`, which can
#     pick /usr/share/initramfs-tools/conf-hooks.d/busybox 'BUSYBOX=y') and fail-closed validate
#     32-bit LE ARM static ELF (no PT_INTERP, >= 100 KiB) + required applets (ash, switch_root, sha256sum).
BUILD_SYSROOT_SH="${REPO_DIR}/bsp/scripts/build-bookworm-sysroot.sh"
if grep -Fq '/tmp/bb-extract/bin/busybox /tmp/bb-extract/usr/bin/busybox' "$BUILD_SYSROOT_SH" \
    && ! grep -Eq 'find[[:space:]].*-name[[:space:]]+["'"'"']?busybox' "$BUILD_SYSROOT_SH" \
    && grep -Fq 'BB_ELF_PYEOF' "$BUILD_SYSROOT_SH" \
    && grep -Fq 'e_machine != 40' "$BUILD_SYSROOT_SH" \
    && grep -Fq 'p_type == 3' "$BUILD_SYSROOT_SH" \
    && grep -Fq '("ash", "switch_root", "sha256sum")' "$BUILD_SYSROOT_SH"; then
    pass "Bookworm sysroot: explicit bin/busybox extraction (no unanchored find) + static ARM ELF/applet gate present"
else
    fail "Bookworm sysroot: missing explicit bin/busybox path, unanchored find still present, or missing ELF/applet gate"
fi

if command -v python3 >/dev/null 2>&1; then
    BB_GATE_PY="${TMP_ROOT}/bb-elf-gate.py"
    sed -n '/<< "BB_ELF_PYEOF"/,/^BB_ELF_PYEOF$/p' "$BUILD_SYSROOT_SH" | sed '1d;$d' > "$BB_GATE_PY"
    BB_TEST_DIR="${TMP_ROOT}/bb-gate-test"
    mkdir -p "$BB_TEST_DIR"
    printf 'BUSYBOX=y\n' > "${BB_TEST_DIR}/conf-hook-busybox"
    python3 - "$BB_TEST_DIR" << 'MK_ELF_PYEOF'
import os, struct, sys

out_dir = sys.argv[1]

def make_elf32(ei_class=1, ei_data=1, e_machine=40, p_types=(1,), payload=b"", total_len=131072):
    buf = bytearray(total_len)
    buf[0:4] = b"\x7fELF"
    buf[4] = ei_class
    buf[5] = ei_data
    buf[6] = 1
    struct.pack_into("<H", buf, 16, 2)  # ET_EXEC
    struct.pack_into("<H", buf, 18, e_machine)
    struct.pack_into("<I", buf, 20, 1)  # EV_CURRENT
    struct.pack_into("<I", buf, 28, 52) # e_phoff
    struct.pack_into("<H", buf, 40, 52) # e_ehsize
    struct.pack_into("<H", buf, 42, 32) # e_phentsize
    struct.pack_into("<H", buf, 44, len(p_types))
    for i, pt in enumerate(p_types):
        struct.pack_into("<I", buf, 52 + i * 32, pt)
    buf[4096:4096 + len(payload)] = payload
    return bytes(buf)

good_applets = b"\x00ash\x00sh\x00switch_root\x00sha256sum\x00"
open(os.path.join(out_dir, "good-arm-static"), "wb").write(make_elf32(payload=good_applets))
open(os.path.join(out_dir, "bad-dynamic"), "wb").write(make_elf32(p_types=(1, 3), payload=good_applets))
open(os.path.join(out_dir, "bad-arch"), "wb").write(make_elf32(ei_class=2, e_machine=62, payload=good_applets))
open(os.path.join(out_dir, "bad-missing-applet"), "wb").write(make_elf32(payload=b"\x00ash\x00sha256sum\x00"))
MK_ELF_PYEOF

    if python3 "$BB_GATE_PY" "${BB_TEST_DIR}/good-arm-static" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/conf-hook-busybox" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/bad-dynamic" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/bad-arch" >/dev/null 2>&1 \
        && ! python3 "$BB_GATE_PY" "${BB_TEST_DIR}/bad-missing-applet" >/dev/null 2>&1; then
        pass "Bookworm sysroot: BB_ELF_PYEOF accepts valid static ARMv7 BusyBox and rejects BUSYBOX=y, PT_INTERP, wrong arch & missing applets"
    else
        fail "Bookworm sysroot: BB_ELF_PYEOF behavioral positive/negative check failed"
    fi
fi

# Verify build-bookworm-sysroot.sh inner `bash -euo pipefail -c '...'` container script has
# ZERO embedded single quotes (which silently split docker argv while passing outer `bash -n`)
# and passes `bash -n` on its own.
INNER_SYSROOT_SH="${TMP_ROOT}/bookworm-sysroot-inner.sh"
sed -n "/bash -euo pipefail -c '/,/^'\$/p" "$BUILD_SYSROOT_SH" | sed '1d;$d' > "$INNER_SYSROOT_SH"
if [ -s "$INNER_SYSROOT_SH" ] \
    && ! grep -Fq "'" "$INNER_SYSROOT_SH" \
    && bash -n "$INNER_SYSROOT_SH"; then
    pass "Bookworm sysroot: inner docker bash -c script contains zero embedded single quotes and passes bash -n"
else
    fail "Bookworm sysroot: inner docker bash -c script contains embedded single quotes or fails bash -n"
fi

# 13. #37 PR-4: legacy Linux 7 <-> Stock 3.0.35 `pending-pid1.env` juggling is permanently retired
#     (Pure-Stock-3.0.35 Stage 2 boots directly from Stock 3.0.35 via `oc_kexec_jump.ko`).
if ! grep -Fq 'pending-pid1.env' "${RT_ALL[@]}" \
    && ! grep -Fq 'PID1_HANDOFF_' "${RT_ALL[@]}"; then
    pass "#37 PR-4: legacy pending-pid1.env Linux 7 <-> Stock 3.0.35 juggling retired from lib-runtime.sh"
else
    fail "#37 PR-4: stale pending-pid1.env juggling references remain in lib-runtime.sh"
fi

# 14. P1: init & supervise.sh pass --stock-backup /run/mzd-boot/ffx00-stock.bin to mzdd
#     without duplicating an explicit flag or mutating non-mzdd commands!
P1_SUP_DIR="${TMP_ROOT}/p1-sup-stock-backup"
mkdir -p "${P1_SUP_DIR}/bin" "${P1_SUP_DIR}/run"
cat > "${P1_SUP_DIR}/bin/mzdd" << 'EOF'
#!/bin/sh
printf 'MZDD_ARGV: %s\n' "$*"
exit 0
EOF
chmod +x "${P1_SUP_DIR}/bin/mzdd"
P1_LOG1="${P1_SUP_DIR}/mzdd1.log"
P1_LOG2="${P1_SUP_DIR}/mzdd2.log"
P1_LOG3="${P1_SUP_DIR}/sh.log"
MZD_SUPERVISE_RUN_DIR="${P1_SUP_DIR}/run" MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" mzdd "$P1_LOG1" 65536 --crash-rescue-stock /run/mzd-boot/ffx00-stock.bin -- "${P1_SUP_DIR}/bin/mzdd" --cmu >/dev/null 2>&1
MZD_SUPERVISE_RUN_DIR="${P1_SUP_DIR}/run" MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" mzdd "$P1_LOG2" 65536 --crash-rescue-stock /run/mzd-boot/ffx00-stock.bin -- "${P1_SUP_DIR}/bin/mzdd" --cmu --stock-backup /custom/stock.bin >/dev/null 2>&1
MZD_SUPERVISE_RUN_DIR="${P1_SUP_DIR}/run" MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" mzd-guest "$P1_LOG3" 65536 --crash-rescue-stock /run/mzd-boot/ffx00-stock.bin -- /bin/sh -c 'printf "GUEST_ARGV: %s\n" "$*"' _ arg1 >/dev/null 2>&1

if grep -Fq 'MZDD_ARGV: --cmu --stock-backup /run/mzd-boot/ffx00-stock.bin' "$P1_LOG1" \
    && grep -Fq 'MZDD_ARGV: --cmu --stock-backup /custom/stock.bin' "$P1_LOG2" \
    && ! grep -Fq '/run/mzd-boot/ffx00-stock.bin' "$P1_LOG2" \
    && ! grep -Fq -- '--stock-backup' "$P1_LOG3" \
    && grep -Fq -- '-- /bin/mzdd --cmu --stock-backup "$MZD_STOCK_TOOB"' "${INIT_ALL[@]}"; then
    pass "Path A P1: init + supervise.sh pass --stock-backup to mzdd without duplicating or mutating non-mzdd commands"
else
    fail "Path A P1: --stock-backup propagation check failed (log1=$(cat "$P1_LOG1" 2>/dev/null) log2=$(cat "$P1_LOG2" 2>/dev/null) log3=$(cat "$P1_LOG3" 2>/dev/null))"
fi

# 15. Reboot-to-mzd-boot: cmdline `mzd_boot.confirm_install=1` and one-shot `p3:/mzd-boot/next-action`
NA_DIR="${TMP_ROOT}/next-action-init"
NA_P3="${NA_DIR}/p3"
NA_LOG="${NA_DIR}/menu.log"
NA_EXISTED="${NA_DIR}/existed-during-menu"
mkdir -p "${NA_P3}/mzd-boot/os" "${NA_DIR}/run"
printf 'TOOB' > "${NA_DIR}/stock.bin"
printf 'schema = 1\nname = "Greenlight"\n' > "${NA_P3}/mzd-boot/os/meta.toml"
cat > "${NA_DIR}/mock-mzd-boot" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "${NA_LOG}"
if [ "\$1" = "menu" ] && [ "\$2" = "--check-trigger" ]; then
    exit \${MOCK_TRIGGER_RC:-1}
fi
if [ -e "${NA_P3}/mzd-boot/next-action" ] || [ -L "${NA_P3}/mzd-boot/next-action" ]; then
    : > "${NA_EXISTED}"
fi
exit 0
EOF
chmod +x "${NA_DIR}/mock-mzd-boot"

# 15a. `parse_cmdline` parses `mzd_boot.confirm_install=1` and `ensure_direct_ibc_cmdline` strips it
printf 'console=ttymxc1,115200 mzd_boot.live_usb=1 mzd_boot.confirm_install=1\n' > "${NA_DIR}/cmd-ci"
ci_stripped=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_direct_ibc_cmdline 'console=ttymxc1,115200 mzd_boot.confirm_install=1 mzd_boot.live_usb=1'")
assert_eq "$ci_stripped" "console=ttymxc1,115200 mzd.direct_ibc=1" \
    "Reboot-to-mzd-boot: ensure_direct_ibc_cmdline strips mzd_boot.confirm_install=1"

# 15c. `mzd_boot.confirm_install=1` skips `--check-trigger`, launches `--initial-screen confirm-install`, and clears MZD_LIVE_USB_BOOT when p3 exists
rm -f "$NA_LOG" "$NA_EXISTED" "${NA_DIR}/run/menu-ran"
na_live_after=$(MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${NA_DIR}/cmd-ci'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
    printf '%s\n' \"\$MZD_LIVE_USB_BOOT\"
")
if grep -Fq "menu --initial-screen confirm-install --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1" "$NA_LOG" \
    && ! grep -Fq -- "--check-trigger" "$NA_LOG" \
    && [ -f "${NA_DIR}/run/menu-ran" ] \
    && [ "$na_live_after" = "0" ]; then
    pass "Reboot-to-mzd-boot: cmdline confirm_install=1 launches --initial-screen confirm-install & allows p3 boot after swap/cancel"
else
    fail "Reboot-to-mzd-boot: cmdline confirm_install=1 failed (log=$(cat "$NA_LOG" 2>/dev/null) live=$na_live_after)"
fi

# 15d. One-shot `p3:/mzd-boot/next-action` (`menu`, `confirm-install`, `confirm-restore`) deletes intent BEFORE launching mzd-boot
for na_val in menu confirm-install confirm-restore; do
    rm -f "$NA_LOG" "$NA_EXISTED" "${NA_DIR}/run/menu-ran"
    printf '%s\n' "$na_val" > "${NA_P3}/mzd-boot/next-action"
    MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
        . '${INIT_DIR}/lib-runtime.sh'
        maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
    "
    if grep -Fq "menu --initial-screen ${na_val} --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1" "$NA_LOG" \
        && [ ! -e "${NA_P3}/mzd-boot/next-action" ] \
        && [ ! -e "$NA_EXISTED" ] \
        && [ -f "${NA_DIR}/run/menu-ran" ]; then
        pass "Reboot-to-mzd-boot: one-shot next-action=${na_val} deleted BEFORE launching mzd-boot menu"
    else
        fail "Reboot-to-mzd-boot: next-action=${na_val} failed (log=$(cat "$NA_LOG" 2>/dev/null) existed=$([ -e "$NA_EXISTED" ] && echo yes || echo no))"
    fi
done

# 15d-2. One-shot `p3:/mzd-boot/next-action` (`boot-stock`) deletes intent BEFORE jumping straight to Stock without showing menu
rm -f "$NA_LOG" "$NA_EXISTED" "${NA_DIR}/run/menu-ran"
printf 'boot-stock\n' > "${NA_P3}/mzd-boot/next-action"
NA_BS_OUT=$(MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
")
if grep -Fq "reboot-stock --stock-toob ${NA_DIR}/stock.bin" "$NA_LOG" \
    && ! grep -Fq "menu " "$NA_LOG" \
    && printf '%s\n' "$NA_BS_OUT" | grep -Fq "MZD_BOOT_NEXT_ACTION: boot-stock" \
    && [ ! -e "${NA_P3}/mzd-boot/next-action" ] \
    && [ ! -e "$NA_EXISTED" ] \
    && [ ! -e "${NA_DIR}/run/menu-ran" ]; then
    pass "Reboot-to-mzd-boot: one-shot next-action=boot-stock deletes intent and jumps straight to reboot-stock without menu"
else
    fail "Reboot-to-mzd-boot: next-action=boot-stock failed (out=${NA_BS_OUT} log=$(cat "$NA_LOG" 2>/dev/null) existed=$([ -e "$NA_EXISTED" ] && echo yes || echo no))"
fi

# 15e. Invalid or symlinked `next-action` is unlinked fail-closed and falls through to normal --check-trigger
rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
printf 'evil-action\n' > "${NA_P3}/mzd-boot/next-action"
MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
"
if [ ! -e "${NA_P3}/mzd-boot/next-action" ] \
    && [ "$(cat "$NA_LOG" 2>/dev/null || echo none)" = "menu --check-trigger" ] \
    && [ ! -e "${NA_DIR}/run/menu-ran" ]; then
    pass "Reboot-to-mzd-boot: invalid next-action unlinked fail-closed without launching menu"
else
    fail "Reboot-to-mzd-boot: invalid next-action handling failed (log=$(cat "$NA_LOG" 2>/dev/null))"
fi

rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
printf 'confirm-restore\n' > "${NA_DIR}/outside-intent"
ln -s "${NA_DIR}/outside-intent" "${NA_P3}/mzd-boot/next-action"
MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}'
"
if [ ! -L "${NA_P3}/mzd-boot/next-action" ] \
    && [ -f "${NA_DIR}/outside-intent" ] \
    && [ "$(cat "$NA_LOG" 2>/dev/null || echo none)" = "menu --check-trigger" ]; then
    pass "Reboot-to-mzd-boot: symlinked next-action unlinked without following & ignored fail-closed"
else
    fail "Reboot-to-mzd-boot: symlinked next-action handling failed (log=$(cat "$NA_LOG" 2>/dev/null))"
fi

# 15f (P1-2): `init` re-resolves `MZD_STOCK_TOOB` strictly between `maybe_run_early_boot_menu`
# and `try_path_a_mmcblk0p3_boot` so a newly staged `/run/mzd-boot/ffx00-stock.bin` propagates.
if awk '
    /maybe_run_early_boot_menu/ { seen_menu = NR }
    seen_menu && !seen_p3 && /MZD_STOCK_TOOB=\$\(resolve_stock_toob_path/ { seen_refresh = NR }
    /try_path_a_mmcblk0p3_boot/ { seen_p3 = NR }
    END { exit((seen_menu && seen_refresh && seen_p3 && seen_menu < seen_refresh && seen_refresh < seen_p3) ? 0 : 1) }
' "${INIT_DIR}/init"; then
    pass "Reboot-to-mzd-boot (P1-2): init refreshes MZD_STOCK_TOOB between maybe_run_early_boot_menu and try_path_a_mmcblk0p3_boot"
else
    fail "Reboot-to-mzd-boot (P1-2): init missing MZD_STOCK_TOOB refresh between early boot menu and Path A p3 dispatch"
fi

# 16. Strictly opt-in `--bench-stdin` gating on `/proc/cmdline` containing exact `mzd.bench=1`
BS_DIR="${TMP_ROOT}/bench-stdin-gate"
mkdir -p "${BS_DIR}"
printf 'console=ttymxc1,115200 mzd.direct_ibc=1\n' > "${BS_DIR}/cmd-car"
printf 'console=ttymxc1,115200 mzd.bench=1\n' > "${BS_DIR}/cmd-bench"
printf 'mzd.bench=1\n' > "${BS_DIR}/cmd-bench-solo"
printf 'console=ttymxc1,115200\tmzd.bench=1\tquiet\n' > "${BS_DIR}/cmd-bench-tab"
printf 'console=ttymxc1,115200 greenlight.bench=1\n' > "${BS_DIR}/cmd-legacy"
printf 'console=ttymxc1,115200 mzd.bench=0 mzd.bench=10 xmzd.bench=1\n' > "${BS_DIR}/cmd-near"
ln -s "${BS_DIR}/cmd-bench" "${BS_DIR}/cmd-symlink"

# 16a. `cmdline_has_mzd_bench` exact token & symlink/missing fail-closed matrix
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-bench'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-bench-solo'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-bench-tab'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-car'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-legacy'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-near'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-missing'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; cmdline_has_mzd_bench '${BS_DIR}/cmd-symlink'"; then
    pass "Bench stdin gate: cmdline_has_mzd_bench matches exact mzd.bench=1 only and fails closed on near-matches/legacy/symlinks"
else
    fail "Bench stdin gate: cmdline_has_mzd_bench token/symlink matrix failed"
fi

# 16b. Normal car boot (even with MZD_BENCH=1 in env or greenlight.bench=1 on cmdline) NEVER passes --bench-stdin
for bs_cmd in "${BS_DIR}/cmd-car" "${BS_DIR}/cmd-legacy" "${BS_DIR}/cmd-near" "${BS_DIR}/cmd-missing" "${BS_DIR}/cmd-symlink"; do
    rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
    printf 'menu\n' > "${NA_P3}/mzd-boot/next-action"
    MZD_P3_DIR_MODE=1 MZD_BENCH=1 MOCK_TRIGGER_RC=1 sh -c "
        . '${INIT_DIR}/lib-runtime.sh'
        maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}' '${bs_cmd}'
    "
    if grep -Fq "menu --initial-screen menu --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1" "$NA_LOG" \
        && ! grep -Fq -- "--bench-stdin" "$NA_LOG"; then
        pass "Bench stdin gate: $(basename "$bs_cmd") never passes --bench-stdin"
    else
        fail "Bench stdin gate: $(basename "$bs_cmd") unexpectedly passed --bench-stdin (log=$(cat "$NA_LOG" 2>/dev/null))"
    fi
done

# 16c. Explicit `mzd.bench=1` passes `--bench-stdin` to interactive `mzd-boot menu` and NEVER to `--check-trigger`
rm -f "$NA_LOG" "${NA_DIR}/run/menu-ran"
MZD_P3_DIR_MODE=1 MOCK_TRIGGER_RC=0 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    maybe_run_early_boot_menu '${NA_DIR}/mock-mzd-boot' '${NA_DIR}/stock.bin' '/dev/dri/card1' '${NA_DIR}/run' /dev/null '${NA_P3}' '${BS_DIR}/cmd-bench'
"
if grep -Fxq "menu --check-trigger" "$NA_LOG" \
    && grep -Fxq "menu --os-meta ${NA_P3}/mzd-boot/os/meta.toml --stock-toob ${NA_DIR}/stock.bin --drm-device /dev/dri/card1 --bench-stdin" "$NA_LOG"; then
    pass "Bench stdin gate: mzd.bench=1 passes --bench-stdin strictly to interactive mzd-boot menu (never --check-trigger)"
else
    fail "Bench stdin gate: mzd.bench=1 menu argv mismatch (log=$(cat "$NA_LOG" 2>/dev/null))"
fi

