#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Step 2B-2 (Container): ELF DT_NEEDED closure, strip, VERNEED gate, /etc/mzd/init & CPIO pack.

# Populate transitive DT_NEEDED shared library closure for ALL RAM-resident initramfs ELFs,
# strip unneeded symbol/debug tables, and run fail-closed DT_NEEDED + VERNEED verification!
python3 - "$STAGE" "$OVL" "$ROOT" << "PYEOF"
import os, re, shutil, subprocess, sys

stage, ovl, root = sys.argv[1], sys.argv[2], sys.argv[3]
root_real = os.path.realpath(root)
stage_lib_dir = os.path.join(stage, "lib/arm-linux-gnueabihf")
lib_dirs = [stage_lib_dir, os.path.join(stage, "usr/lib/arm-linux-gnueabihf")]
src_lib_dirs = [
    os.path.join(ovl, "lib/arm-linux-gnueabihf"),
    os.path.join(ovl, "usr/lib/arm-linux-gnueabihf"),
    os.path.join(root, "lib/arm-linux-gnueabihf"),
    os.path.join(root, "usr/lib/arm-linux-gnueabihf"),
]

def is_elf(path):
    try:
        with open(path, "rb") as f:
            return f.read(4) == b"\x7fELF"
    except OSError:
        return False

def collect_stage_elfs():
    found = []
    for rel_dir in ("bin", "sbin", "usr/bin", "usr/sbin", "usr/libexec/bluetooth"):
        d = os.path.join(stage, rel_dir)
        if not os.path.isdir(d):
            continue
        for name in sorted(os.listdir(d)):
            p = os.path.join(d, name)
            if os.path.isfile(p) and not os.path.islink(p) and is_elf(p):
                found.append(p)
    for d in lib_dirs:
        if not os.path.isdir(d):
            continue
        for dp, _, files in os.walk(d):
            for name in sorted(files):
                if ".so" in name:
                    p = os.path.join(dp, name)
                    if os.path.isfile(p) and not os.path.islink(p) and is_elf(p):
                        found.append(p)
    return found

def find_staged_lib(soname):
    for d in lib_dirs:
        p = os.path.join(d, soname)
        if os.path.exists(p):
            return p
    return None

def resolve_src_lib(soname):
    for d in src_lib_dirs:
        cand = os.path.join(d, soname)
        if not (os.path.exists(cand) or os.path.islink(cand)):
            continue
        if d.startswith(ovl):
            real_c = os.path.realpath(cand)
            if os.path.isfile(real_c):
                return real_c
        else:
            cur = cand
            for _ in range(16):
                if not os.path.islink(cur):
                    real_c = os.path.realpath(cur)
                    if (real_c == root_real or real_c.startswith(root_real + os.sep)) and os.path.isfile(real_c):
                        return real_c
                    break
                target = os.readlink(cur)
                if os.path.isabs(target):
                    cur = os.path.normpath(os.path.join(root, target.lstrip("/")))
                else:
                    cur = os.path.normpath(os.path.join(os.path.dirname(cur), target))
    return None

def get_needed(path):
    try:
        out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-d", path], text=True, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError:
        return []
    return [line.split("[")[1].split("]")[0] for line in out.splitlines() if "(NEEDED)" in line and "[" in line]

# 1. Transitive DT_NEEDED library closure into $STAGE/lib/arm-linux-gnueabihf
queue = collect_stage_elfs()
copied_libs = 0
seen = set(queue)
while queue:
    cur = queue.pop()
    for soname in get_needed(cur):
        if soname.startswith("ld-linux"):
            continue
        if find_staged_lib(soname) is not None:
            continue
        src = resolve_src_lib(soname)
        if src is None:
            continue
        dst = os.path.join(stage_lib_dir, soname)
        shutil.copy2(src, dst)
        os.chmod(dst, 0o755)
        copied_libs += 1
        if dst not in seen:
            seen.add(dst)
            queue.append(dst)

# 2. Strip unneeded debug/symbol sections from all staged ELFs (preserve ld-linux*, busybox, & hardlink inodes)
elfs = collect_stage_elfs()
stripped_count = 0
saved_bytes = 0
seen_inodes = set()
for elf in elfs:
    base = os.path.basename(elf)
    if base == "busybox" or base.startswith("ld-linux"):
        continue
    st = os.stat(elf)
    ino_key = (st.st_dev, st.st_ino)
    if ino_key in seen_inodes:
        continue
    seen_inodes.add(ino_key)
    before = st.st_size
    rc = subprocess.run(["arm-linux-gnueabihf-strip", "--strip-unneeded", elf], stderr=subprocess.DEVNULL).returncode
    if rc == 0:
        stripped_count += 1
        saved_bytes += max(0, before - os.path.getsize(elf))

# 3. Fail-closed DT_NEEDED + VERNEED verification AFTER stripping
def get_verdef(path):
    out = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", path], text=True, stderr=subprocess.DEVNULL)
    in_def, defs = False, set()
    for line in out.splitlines():
        if "Version definition section" in line: in_def = True; continue
        if "Version needs section" in line or "Version symbols section" in line: in_def = False; continue
        if in_def:
            m = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
            if m: defs.add(m.group(1))
    return defs

verdef_cache = {}
missing_libs = []
missing_vers = []
for elf in elfs:
    for need in get_needed(elf):
        if find_staged_lib(need) is None:
            missing_libs.append(f"{need}(by {os.path.basename(elf)})")
    out_v = subprocess.check_output(["arm-linux-gnueabihf-readelf", "-W", "--version-info", elf], text=True, stderr=subprocess.DEVNULL)
    in_need, cur_file = False, None
    for line in out_v.splitlines():
        if "Version needs section" in line: in_need = True; continue
        if "Version definition section" in line or "Version symbols section" in line: in_need = False; continue
        if not in_need: continue
        fm = re.search(r"File:\s+(\S+)", line)
        if fm: cur_file = fm.group(1); continue
        nm = re.search(r"Name:\s+([A-Za-z0-9_.+-]+)", line)
        if nm and cur_file:
            lp = find_staged_lib(cur_file)
            if lp is not None:
                if cur_file not in verdef_cache:
                    verdef_cache[cur_file] = get_verdef(lp)
                if nm.group(1) not in verdef_cache[cur_file]:
                    missing_vers.append(f"{cur_file}:{nm.group(1)}(by {os.path.basename(elf)})")

if missing_libs:
    raise SystemExit("ERROR: Unresolved DT_NEEDED in single-stage initramfs: " + " ".join(sorted(set(missing_libs))))
if missing_vers:
    raise SystemExit("ERROR: Unresolved ELF VERNEED symbol versions in single-stage initramfs: " + " ".join(sorted(set(missing_vers))))
if os.environ.get("INCLUDE_SLIM_RADIO", "1") == "1" and os.environ.get("GREENLIGHT_STAGE_POSTDRIVE_STA", "0") != "1":
    # Note: libreadline + libtinfo are explicitly required by RAM-resident bluetoothctl.
    forbidden_slim = ("libsystemd", "libgcrypt", "libgpg-error", "libzstd", "liblz4", "libdw", "libelf", "libnl-route")
    leaked = [
        os.path.basename(e) for e in elfs
        if any(os.path.basename(e).startswith(pfx) for pfx in forbidden_slim)
    ]
    if leaked:
        raise SystemExit("ERROR: Slim radio gate violated — bloated transitive libs leaked into initramfs: " + " ".join(sorted(set(leaked))))
print(f"T=0 RAM initramfs ELF closure PASS ({len(elfs)} ELFs, +{copied_libs} transitive libs, stripped={stripped_count}, saved={saved_bytes // 1024} KiB, 0 missing DT_NEEDED, 0 VERNEED mismatches)")
PYEOF

cat > "$STAGE/etc/passwd" << "EOF"
root:x:0:0:root:/:/bin/sh
messagebus:x:100:101:D-Bus:/var/run/dbus:/bin/false
EOF
cat > "$STAGE/etc/group" << "EOF"
root:x:0:
messagebus:x:101:
bluetooth:x:102:root
EOF
if [ "${GREENLIGHT_STAGE_POSTDRIVE_STA:-0}" = "1" ]; then
cat > "$STAGE/etc/nsswitch.conf" << "EOF"
passwd: files
group: files
hosts: files dns
EOF
else
cat > "$STAGE/etc/nsswitch.conf" << "EOF"
passwd: files
group: files
hosts: files
EOF
fi

# Runtime firmware (WL1285Q SR single-VIF AP/STA Wi-Fi + 2017 automotive BT, CODA960 v3.1.1 VPU, SDMA, regdb)
# Note: Linux wlcore/main.c selects wl128x-fw-5-sr.bin for all single-VIF (last_vif_count <= 1) AP & STA modes;
# multi-role (-mr) firmware is only requested for concurrent multi-VIF (> 1) and is omitted to save 361 KiB.
cp -f /scratch/wl128x-fw5/wl128x-fw-5-sr.bin "$STAGE/lib/firmware/ti-connectivity/"
ti_fw="$STAGE/lib/firmware/ti-connectivity"
cp --remove-destination /scratch/cmu-bins/lib/firmware/ti-connectivity/{wl1271,wl128x}-nvs.bin "$ti_fw/"
ln -sf wl1271-nvs.bin "$ti_fw/wl127x-nvs.bin"
# wlcore rejects the 912-byte WL127x layout even if it is named wl128x-nvs.bin.
nvs_bytes=$(wc -c < "$ti_fw/wl128x-nvs.bin")
if [ "$nvs_bytes" -ne 1113 ]; then
  echo "ERROR: wl128x-nvs.bin is $nvs_bytes bytes, expected 1113. Rebuild the Bookworm sysroot." >&2
  exit 1
fi
if [ -f /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts ]; then
  cp -f /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts "$STAGE/lib/firmware/ti-connectivity/TI128x_INIT.bts"
  # Use Mazda 2017 automotive TI128x_INIT.bts (TI_P6_15.113) for hci_ll TIInit_10.6.15.bts as well (#41 P0-1)
  for sym in TIInit_10.6.15.bts TIInit_7.6.15.bts TIInit_7.2.31.bts TIInit_6.0.15.bts TIInit_11.8.32.bts; do
    ln -sf TI128x_INIT.bts "$STAGE/lib/firmware/ti-connectivity/$sym"
  done
elif [ "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" != "1" ]; then
  echo "ERROR: missing /scratch/cmu-bins/lib/firmware/TI128x_INIT.bts" >&2
  exit 1
fi
if [ -f /preview/vpu_fw_imx6q_311.bin ]; then
  cp -f /preview/vpu_fw_imx6q_311.bin "$STAGE/lib/firmware/vpu_fw_imx6q.bin"
  ln -sf ../vpu_fw_imx6q.bin "$STAGE/lib/firmware/vpu/vpu_fw_imx6q.bin"
elif [ "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" != "1" ]; then
  echo "ERROR: missing /preview/vpu_fw_imx6q_311.bin" >&2
  exit 1
fi
cp -f /scratch/sdma-imx6q.bin "$STAGE/lib/firmware/imx/sdma/sdma-imx6q.bin"
cp -f /scratch/regulatory.db "$STAGE/lib/firmware/regulatory.db"
cp -f /scratch/regulatory.db.p7s "$STAGE/lib/firmware/regulatory.db.p7s"

cat > "$STAGE/etc/udhcpd.conf" << "EOF"
interface wlan0
start 192.168.100.100
end 192.168.100.200
opt subnet 255.255.255.0
opt lease 86400
auto_time 15
pidfile /run/mzd-init/udhcpd.pid
lease_file /var/lib/misc/udhcpd.leases
EOF
touch "$STAGE/var/lib/misc/udhcpd.leases"

# Install modular offline /init and runtime supervision/settle/fast-connect helpers
cp -f /gl/bsp/mazda-gen1/init/init "$STAGE/init"
chmod 755 "$STAGE/init"
for helper in lib-boot-fast.sh lib-runtime.sh udhcpd-lease-sync.sh supervise.sh settle-boot.sh drive-diag.sh lib-boot-core.sh lib-boot-hw.sh lib-boot-p3-init.sh lib-boot-p3-mount.sh lib-boot-radio.sh lib-boot-stage.sh lib-diag-flush.sh lib-diag-mount.sh lib-diag-probes.sh lib-diag-stage.sh lib-diag-telemetry.sh lib-identity.sh lib-init-postboot.sh lib-init-radio.sh lib-init-subsystems.sh lib-runtime-boot.sh lib-runtime-persist.sh lib-runtime-storage.sh lib-runtime-wifi.sh; do
  if [ ! -f "/gl/bsp/mazda-gen1/init/$helper" ] || [ -L "/gl/bsp/mazda-gen1/init/$helper" ]; then
    echo "ERROR: missing or symlinked init helper: /gl/bsp/mazda-gen1/init/$helper" >&2
    exit 1
  fi
  cp -f "/gl/bsp/mazda-gen1/init/$helper" "$STAGE/etc/mzd/init/$helper"
  chmod 755 "$STAGE/etc/mzd/init/$helper"
done
for _src_sh in /gl/bsp/mazda-gen1/init/*.sh; do
  _bn="$(basename "$_src_sh")"
  if [ ! -f "$STAGE/etc/mzd/init/$_bn" ]; then
    echo "ERROR: unstaged bsp/mazda-gen1/init helper not in manifest: $_bn" >&2
    exit 1
  fi
done
if [ ! -f /gl/bsp/mazda-gen1/atod-calibration.json ]; then
  echo "ERROR: missing /gl/bsp/mazda-gen1/atod-calibration.json" >&2
  exit 1
fi
cp -f /gl/bsp/mazda-gen1/atod-calibration.json "$STAGE/etc/mzd/atod-calibration.json"
chmod 644 "$STAGE/etc/mzd/atod-calibration.json"
if [ ! -f /gl/bsp/mazda-gen1/mtd-allowlist.json ]; then
  echo "ERROR: missing /gl/bsp/mazda-gen1/mtd-allowlist.json" >&2
  exit 1
fi
cp -f /gl/bsp/mazda-gen1/mtd-allowlist.json "$STAGE/etc/mzd/mtd-allowlist.json"
chmod 644 "$STAGE/etc/mzd/mtd-allowlist.json"
if [ -d /guest-overlay ]; then
  cp -a /guest-overlay/. "$STAGE/"
fi
mknod -m 600 "$STAGE/dev/console" c 5 1 2>/dev/null || true
mknod -m 666 "$STAGE/dev/null" c 1 3 2>/dev/null || true

rm -f "/preview/initramfs-${IMAGE_TAG}.cpio" "/preview/initramfs-${IMAGE_TAG}.cpio.gz" "/preview/initramfs-${IMAGE_TAG}.cpio.xz" "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio" "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio.zst" "/tmp/initramfs-${IMAGE_TAG}.cpio"
# Normalize timestamps and emit a sorted, reproducible SVR4 newc CPIO (uid=0, gid=0, mtime=0)
find "$STAGE" -exec touch -h -d @0 {} + 2>/dev/null || true
pack_repro_cpio() {
  if cpio --help 2>&1 | grep -Fq -- "--reproducible"; then
    (cd "$STAGE" && LC_ALL=C find . -print0 | LC_ALL=C sort -z | cpio --null --reproducible -R 0:0 -o -H newc 2>/dev/null)
  else
    (cd "$STAGE" && LC_ALL=C find . -print0 | LC_ALL=C sort -z | cpio --null -R 0:0 -o -H newc 2>/dev/null)
  fi
}
if [ "${GREENLIGHT_FASTBOOT_PROFILE:-0}" = "1" ]; then
  # Phase 2B Split-TOOB: kernel-only type=0 zImage (CONFIG_INITRAMFS_SOURCE="") + external type=1 Zstd initrd!
  INITRAMFS_KERNEL_SRC=""
  INITRAMFS_RAW_OUT="/preview/initramfs-${IMAGE_TAG}-fastboot.cpio"
  INITRAMFS_OUT="$INITRAMFS_RAW_OUT"
  pack_repro_cpio > "$INITRAMFS_RAW_OUT"
  if command -v zstd >/dev/null 2>&1; then
    zstd -19 -T1 -f -q "$INITRAMFS_RAW_OUT" -o "/preview/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
    rm -f "$INITRAMFS_RAW_OUT"
    INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
  fi
elif [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "none" ]; then
  # Single-pass LZ4: embed raw uncompressed .cpio into CONFIG_INITRAMFS_SOURCE so CONFIG_KERNEL_LZ4=y
  # compresses ONCE, while emitting gzipped initramfs-*.cpio.gz (~18 MiB) for 63 MiB CMUBOOT (#41 P1-2)!
  INITRAMFS_KERNEL_SRC="/tmp/initramfs-${IMAGE_TAG}.cpio"
  INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}.cpio.gz"
  pack_repro_cpio > "$INITRAMFS_KERNEL_SRC"
  gzip -n -9 -c "$INITRAMFS_KERNEL_SRC" > "$INITRAMFS_OUT"
elif [ "${GREENLIGHT_INITRAMFS_COMPRESS:-none}" = "xz" ]; then
  INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}.cpio.xz"
  INITRAMFS_KERNEL_SRC="$INITRAMFS_OUT"
  # Linux CONFIG_RD_XZ requires --check=crc32 (NOT default crc64); --arm enables ARM BCJ filter
  pack_repro_cpio | xz --check=crc32 --arm --lzma2=dict=1MiB -6 -T1 > "$INITRAMFS_OUT"
else
  INITRAMFS_OUT="/preview/initramfs-${IMAGE_TAG}.cpio.gz"
  INITRAMFS_KERNEL_SRC="$INITRAMFS_OUT"
  pack_repro_cpio | gzip -n -9 > "$INITRAMFS_OUT"
fi
ls -lh "$INITRAMFS_OUT"

