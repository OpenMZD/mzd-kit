#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Reproducible Stage 1 Minimal `slot-initramfs` Builder (`build_slot_initramfs_cpio`).

# Reproducible Stage 1 (#38) minimal `slot-initramfs.cpio.{lz4,zst,gz,}` builder:
# Supports TWO modes (auto-detected from `--slot-init`):
#   1. Static ARMv7 ELF (`bsp/mazda-gen1/init/slot-init-c/slot-init.c` compiled freestanding ~8.5 KiB):
#      omits 1.28 MiB `/bin/busybox` + userspace-only `wl128x-fw-5-sr.bin`, packing ONLY `/init`
#      and the true early-probe `/lib/firmware/**` blobs (SDMA, CODA960 VPU, regulatory.db,
#      WL1285Q NVS + BT `.bts`) into a ~145 KiB `.cpio.lz4` (~5 ms Stage 1 read, ~2.5 ms unpack).
#   2. Legacy POSIX shell script (`bsp/mazda-gen1/init/slot-init`):
#      bundles static ARMv7 `/bin/busybox` (+ applets) and full `/lib/firmware/**`.
# Fails closed if any static ELF is dynamically linked or ANY required early-probe firmware is absent.
build_slot_initramfs_cpio() {
  local base_src="$1"
  local busybox_bin="$2"
  local fw_dir="$3"
  local slot_init="$4"
  local out_path="$5"

  [ -n "$slot_init" ] || slot_init="$REPO_DIR/bsp/mazda-gen1/init/slot-init"
  if [ -z "$out_path" ]; then
    echo "ERROR: build_slot_initramfs_cpio requires output path" >&2
    return 1
  fi
  if [ ! -f "$slot_init" ] || [ -L "$slot_init" ]; then
    echo "ERROR: non-symlink slot-init missing at ${slot_init}" >&2
    return 1
  fi
  local slot_init_is_elf=0
  if [ "$(head -c 4 "$slot_init" | od -An -tx1 | tr -d ' \n')" = "7f454c46" ]; then
    slot_init_is_elf=1
  fi
  if [ -z "$base_src" ]; then
    if [ "$slot_init_is_elf" -eq 1 ]; then
      if [ -z "$fw_dir" ]; then
        echo "ERROR: --emit-slot-initramfs with static ELF --slot-init requires --base-initramfs/--initramfs OR --firmware-dir" >&2
        return 1
      fi
    elif [ -z "$busybox_bin" ] || [ -z "$fw_dir" ]; then
      echo "ERROR: --emit-slot-initramfs requires --base-initramfs/--initramfs OR both --busybox-bin and --firmware-dir" >&2
      return 1
    fi
  fi
  if [ -n "$base_src" ] && { [ ! -f "$base_src" ] || [ -L "$base_src" ]; }; then
    echo "ERROR: non-symlink --base-initramfs missing at ${base_src}" >&2
    return 1
  fi
  if [ -n "$busybox_bin" ] && { [ ! -f "$busybox_bin" ] || [ -L "$busybox_bin" ]; }; then
    echo "ERROR: non-symlink --busybox-bin missing at ${busybox_bin}" >&2
    return 1
  fi
  if [ -n "$fw_dir" ] && { [ ! -d "$fw_dir" ] || [ -L "$fw_dir" ]; }; then
    echo "ERROR: non-symlink --firmware-dir missing at ${fw_dir}" >&2
    return 1
  fi

  mkdir -p "$(dirname "$out_path")"
  local tmp_raw="${out_path}.raw.tmp.$$"
  local tmp_out="${out_path}.tmp.$$"
  rm -f "$tmp_raw" "$tmp_out"

  python3 - "$base_src" "$busybox_bin" "$fw_dir" "$slot_init" "$tmp_raw" << 'SLOT_IR_PYEOF'
import gzip, hashlib, io, os, posixpath, stat, struct, subprocess, sys, tarfile, zlib

base_src, bb_bin, fw_dir, slot_init_p, out_raw_p = sys.argv[1:6]
MAX_SLOT_RAW_BYTES = 16 * 1024 * 1024

DEFAULT_BB_APPLETS = (
    "[", "ash", "cat", "chmod", "cp", "dd", "dmesg", "echo", "head", "ln", "ls",
    "mkdir", "mknod", "mount", "mv", "printf", "reboot", "rm", "rmdir", "sh",
    "sleep", "switch_root", "sync", "test", "tr", "umount", "usleep",
)

def verify_static_arm32_elf(data: bytes, label: str):
    if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
        raise SystemExit(f"ERROR: {label} is not a 32-bit little-endian ELF")
    e_type, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from("<HHIIIIIHHH", data, 16)
    if e_machine != 40 or e_type not in (2, 3):
        raise SystemExit(f"ERROR: {label} is not an ARMv7 executable/PIE ELF (e_machine={e_machine}, e_type={e_type})")
    if e_phnum > 0 and e_phoff + e_phnum * e_phentsize <= len(data):
        for i in range(e_phnum):
            p_type = struct.unpack_from("<I", data, e_phoff + i * e_phentsize)[0]
            if p_type == 3:
                raise SystemExit(f"ERROR: {label} has PT_INTERP (must be static ARMv7 busybox)")
            if p_type == 2:
                _, p_off, _, _, p_fsz = struct.unpack_from("<5I", data, e_phoff + i * e_phentsize)
                pos = p_off
                end = min(len(data), p_off + p_fsz)
                while pos + 8 <= end:
                    d_tag, _ = struct.unpack_from("<II", data, pos)
                    pos += 8
                    if d_tag == 0:
                        break
                    if d_tag == 1:
                        raise SystemExit(f"ERROR: {label} has DT_NEEDED (must be static ARMv7 busybox)")

def norm_rel(name: str) -> str:
    n = name.lstrip("./")
    while n.startswith("/"):
        n = n[1:]
    n = posixpath.normpath(n)
    if n in ("", ".") or n.startswith("../") or n == "..":
        return ""
    return n

def skip_zstd_frame(raw: bytes, pos: int) -> int:
    """RFC 8878 exact frame boundary parser so concatenated initramfs members parse cleanly."""
    n = len(raw)
    if pos + 5 > n or raw[pos:pos + 4] != b"\x28\xb5\x2f\xfd":
        raise ValueError(f"bad zstd frame magic at offset {pos}")
    p = pos + 4
    fhd = raw[p]
    p += 1
    single_seg = (fhd >> 5) & 1
    checksum_flag = (fhd >> 2) & 1
    dict_id_flag = fhd & 3
    fcs_flag = (fhd >> 6) & 3
    if not single_seg:
        p += 1
    dict_id_len = (0, 1, 2, 4)[dict_id_flag]
    p += dict_id_len
    fcs_len = (1 if single_seg else 0) if fcs_flag == 0 else (2, 4, 8)[fcs_flag - 1]
    p += fcs_len
    if p > n:
        raise ValueError("truncated zstd frame header")
    while True:
        if p + 3 > n:
            raise ValueError("truncated zstd block header")
        bh = raw[p] | (raw[p + 1] << 8) | (raw[p + 2] << 16)
        p += 3
        last_block = bh & 1
        block_type = (bh >> 1) & 3
        block_size = bh >> 3
        if block_type == 0 or block_type == 2:
            p += block_size
        elif block_type == 1:
            p += 1
        else:
            raise ValueError(f"reserved zstd block_type=3 at offset {p}")
        if p > n:
            raise ValueError("truncated zstd block payload")
        if last_block:
            break
    if checksum_flag:
        p += 4
        if p > n:
            raise ValueError("truncated zstd content checksum")
    return p

def iter_cpio_members(raw: bytes):
    """Yield uncompressed SVR4 newc CPIO byte chunks from a (possibly concatenated) initramfs."""
    n = len(raw)
    pos = 0
    while pos < n:
        while pos < n and raw[pos] == 0:
            pos += 1
        if pos >= n:
            break
        if raw[pos:pos + 4] == b"\x28\xb5\x2f\xfd":
            end = skip_zstd_frame(raw, pos)
            frame = raw[pos:end]
            proc = subprocess.run(["zstd", "-dc"], input=frame, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            yield proc.stdout
            pos = end
        elif raw[pos:pos + 2] == b"\x1f\x8b":
            decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            chunk = decomp.decompress(raw[pos:])
            chunk += decomp.flush()
            if not decomp.eof:
                raise ValueError(f"truncated gzip member at offset {pos}")
            yield chunk
            consumed = len(raw) - pos - len(decomp.unused_data)
            if consumed <= 0:
                raise ValueError(f"gzip parser made no progress at offset {pos}")
            pos += consumed
        elif raw[pos:pos + 4] == b"\x02\x21\x4c\x18":
            proc = subprocess.run(["lz4", "-dc"], input=raw[pos:], stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            yield proc.stdout
            break
        elif raw[pos:pos + 6] in (b"070701", b"070702"):
            yield raw[pos:]
            break
        else:
            raise ValueError(f"unsupported initramfs stream magic {raw[pos:pos + 6]!r} at offset {pos}")

files = {}    # rel -> (mode_perm, bytes)
symlinks = {} # rel -> target_str

def want_src_rel(rel: str) -> bool:
    if rel == "bin/busybox":
        return True
    if rel.startswith("bin/") and "/" not in rel[4:]:
        return True
    if rel.startswith("lib/firmware/"):
        return True
    return False

def parse_cpio_chunk(chunk: bytes):
    pos = 0
    nlen_total = len(chunk)
    while pos + 110 <= nlen_total:
        magic = chunk[pos:pos + 6]
        if magic not in (b"070701", b"070702"):
            while pos < nlen_total and chunk[pos] == 0:
                pos += 1
            if pos + 6 <= nlen_total and chunk[pos:pos + 6] in (b"070701", b"070702"):
                continue
            break
        mode = int(chunk[pos + 14:pos + 22], 16)
        fsz = int(chunk[pos + 54:pos + 62], 16)
        nsz = int(chunk[pos + 94:pos + 102], 16)
        name_raw = chunk[pos + 110:pos + 110 + nsz]
        name = name_raw.rstrip(b"\x00").decode("utf-8", errors="replace")
        dpos = (pos + 110 + nsz + 3) & ~3
        data = chunk[dpos:dpos + fsz]
        pos = (dpos + fsz + 3) & ~3
        if name == "TRAILER!!!":
            continue
        rel = norm_rel(name)
        if not rel or not want_src_rel(rel):
            continue
        ftype = stat.S_IFMT(mode)
        if ftype == stat.S_IFREG:
            if rel == "bin/busybox" or rel.startswith("lib/firmware/"):
                files[rel] = (stat.S_IMODE(mode) or 0o644, data)
                symlinks.pop(rel, None)
        elif ftype == stat.S_IFLNK:
            tgt = data.decode("utf-8", errors="strict")
            if (rel.startswith("bin/") and tgt == "busybox") or rel.startswith("lib/firmware/"):
                symlinks[rel] = tgt
                files.pop(rel, None)

if base_src:
    with open(base_src, "rb") as fh:
        raw_src = fh.read()
    is_tar = base_src.endswith((".tar", ".tar.gz", ".tgz", ".tar.zst"))
    if not is_tar and raw_src[:6] not in (b"070701", b"070702") and raw_src[:4] not in (b"\x28\xb5\x2f\xfd", b"\x02\x21\x4c\x18") and raw_src[:2] != b"\x1f\x8b":
        is_tar = True
    if not is_tar:
        for chunk in iter_cpio_members(raw_src):
            parse_cpio_chunk(chunk)
    else:
        tar_bytes = raw_src
        if raw_src[:4] == b"\x28\xb5\x2f\xfd":
            tar_bytes = subprocess.check_output(["zstd", "-dc", base_src])
        elif raw_src[:2] == b"\x1f\x8b":
            tar_bytes = gzip.decompress(raw_src)
        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:*") as tf:
            for m in tf.getmembers():
                rel = norm_rel(m.name)
                if not rel or not want_src_rel(rel):
                    continue
                if m.isfile():
                    if rel == "bin/busybox" or rel.startswith("lib/firmware/"):
                        ex = tf.extractfile(m)
                        if ex is not None:
                            files[rel] = (m.mode & 0o777 or 0o644, ex.read())
                            symlinks.pop(rel, None)
                elif m.issym():
                    if (rel.startswith("bin/") and m.linkname == "busybox") or rel.startswith("lib/firmware/"):
                        symlinks[rel] = m.linkname
                        files.pop(rel, None)

if bb_bin:
    with open(bb_bin, "rb") as fh:
        files["bin/busybox"] = (0o755, fh.read())
        symlinks.pop("bin/busybox", None)

if fw_dir:
    for root, _dirs, fnames in os.walk(fw_dir):
        for fn in sorted(fnames):
            full = os.path.join(root, fn)
            rel_sub = os.path.relpath(full, fw_dir).replace(os.sep, "/")
            rel = norm_rel(f"lib/firmware/{rel_sub}")
            if not rel:
                continue
            if os.path.islink(full):
                symlinks[rel] = os.readlink(full)
                files.pop(rel, None)
            elif os.path.isfile(full):
                with open(full, "rb") as fh:
                    files[rel] = (0o644, fh.read())
                    symlinks.pop(rel, None)

with open(slot_init_p, "rb") as fh:
    init_bytes = fh.read()
if not init_bytes:
    raise SystemExit("ERROR: slot-init is empty")
init_is_elf = init_bytes[:4] == b"\x7fELF"
if init_is_elf:
    verify_static_arm32_elf(init_bytes, "init")
    # Static C `/init` requires zero busybox and zero userspace-only Wi-Fi FW
    # (`wl128x-fw-5-sr.bin` loads from mounted p4 when hostapd opens wlan0).
    for k in [k for k in list(files.keys()) if k == "bin/busybox" or k.startswith("bin/")]:
        files.pop(k, None)
    for k in [k for k in list(symlinks.keys()) if k.startswith("bin/")]:
        symlinks.pop(k, None)
    files.pop("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin", None)
    symlinks.pop("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin", None)
else:
    if "bin/busybox" not in files or not files["bin/busybox"][1]:
        raise SystemExit("ERROR: slot-initramfs missing static /bin/busybox")
    verify_static_arm32_elf(files["bin/busybox"][1], "bin/busybox")
    files["bin/busybox"] = (0o755, files["bin/busybox"][1])

    # Ensure core applets exist as busybox symlinks even when building from --busybox-bin
    for app in DEFAULT_BB_APPLETS:
        symlinks.setdefault(f"bin/{app}", "busybox")

files["init"] = (0o755, init_bytes)

# Guarantee both `vpu_fw_imx6q.bin` and `v4l-coda960-imx6q.bin` resolve if either is supplied
def has_entry(rel: str) -> bool:
    return rel in files or rel in symlinks

if has_entry("lib/firmware/vpu_fw_imx6q.bin") and not has_entry("lib/firmware/v4l-coda960-imx6q.bin"):
    symlinks["lib/firmware/v4l-coda960-imx6q.bin"] = "vpu_fw_imx6q.bin"
elif has_entry("lib/firmware/v4l-coda960-imx6q.bin") and not has_entry("lib/firmware/vpu_fw_imx6q.bin"):
    symlinks["lib/firmware/vpu_fw_imx6q.bin"] = "v4l-coda960-imx6q.bin"
if has_entry("lib/firmware/vpu_fw_imx6q.bin") and not has_entry("lib/firmware/vpu/vpu_fw_imx6q.bin"):
    symlinks["lib/firmware/vpu/vpu_fw_imx6q.bin"] = "../vpu_fw_imx6q.bin"
if has_entry("lib/firmware/ti-connectivity/wl1271-nvs.bin") and not has_entry("lib/firmware/ti-connectivity/wl128x-nvs.bin"):
    symlinks["lib/firmware/ti-connectivity/wl128x-nvs.bin"] = "wl1271-nvs.bin"
if has_entry("lib/firmware/ti-connectivity/TI128x_INIT.bts") and not has_entry("lib/firmware/ti-connectivity/TIInit_10.6.15.bts"):
    symlinks["lib/firmware/ti-connectivity/TIInit_10.6.15.bts"] = "TI128x_INIT.bts"

def resolve_in_archive(rel: str, required_prefix: str = ""):
    cur = rel
    for _ in range(8):
        if required_prefix and not cur.startswith(required_prefix):
            return None, None
        if cur in files:
            return cur, files[cur][1]
        if cur not in symlinks:
            return None, None
        tgt = symlinks[cur]
        if tgt.startswith("/"):
            cur = norm_rel(tgt)
        else:
            cur = norm_rel(posixpath.join(posixpath.dirname(cur), tgt))
        if not cur:
            return None, None
    return None, None

# Confine every staged `lib/firmware/` symlink strictly inside `lib/firmware/` so a rogue
# symlink (e.g. `../../bin/busybox` or `/init`) can never escape the firmware tree (`P2-2`).
for sym_rel, sym_tgt in sorted(symlinks.items()):
    if not sym_rel.startswith("lib/firmware/"):
        continue
    if sym_tgt.startswith("/"):
        next_rel = norm_rel(sym_tgt)
    else:
        next_rel = norm_rel(posixpath.join(posixpath.dirname(sym_rel), sym_tgt))
    if not next_rel or not next_rel.startswith("lib/firmware/"):
        raise SystemExit(
            f"ERROR: slot-initramfs firmware symlink escapes lib/firmware/: {sym_rel} -> {sym_tgt}"
        )

REQUIRED_FW = (
    "lib/firmware/ti-connectivity/wl128x-nvs.bin",
    "lib/firmware/ti-connectivity/TIInit_10.6.15.bts",
    "lib/firmware/v4l-coda960-imx6q.bin",
    "lib/firmware/regulatory.db",
)
if not init_is_elf:
    REQUIRED_FW = REQUIRED_FW + ("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin",)
missing_fw = []
for req in REQUIRED_FW:
    tgt, blob = resolve_in_archive(req, required_prefix="lib/firmware/")
    if tgt is None or not blob:
        missing_fw.append(req)
if missing_fw:
    raise SystemExit(
        "ERROR: slot-initramfs missing required early-probe firmware blob(s): "
        + ", ".join(missing_fw)
    )

# Collect all needed directories deterministically
dirs = {
    "bin", "dev", "lib", "lib/firmware", "mnt", "newroot",
    "proc", "run", "sbin", "sys", "tmp", "var",
}
for rel in list(files.keys()) + list(symlinks.keys()):
    d = posixpath.dirname(rel)
    while d:
        dirs.add(d)
        d = posixpath.dirname(d)

buf = bytearray()
ino = 1
def add_entry(name: str, mode: int, nlink: int, data: bytes):
    global ino
    nb = name.encode("ascii") + b"\x00"
    hdr = (
        f"070701{ino:08x}{mode:08x}{0:08x}{0:08x}{nlink:08x}{0:08x}"
        f"{len(data):08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(nb):08x}{0:08x}"
    ).encode("ascii")
    ino += 1
    buf.extend(hdr)
    buf.extend(nb)
    while len(buf) % 4:
        buf.append(0)
    buf.extend(data)
    while len(buf) % 4:
        buf.append(0)

for d in sorted(dirs):
    add_entry(d, 0o040755, 2, b"")
for rel in sorted(set(files.keys()) | set(symlinks.keys())):
    if rel in files:
        perm, blob = files[rel]
        add_entry(rel, 0o100000 | (perm & 0o777), 1, blob)
    else:
        add_entry(rel, 0o120777, 1, symlinks[rel].encode("utf-8"))

ino = 0
add_entry("TRAILER!!!", 0, 1, b"")

if len(buf) > MAX_SLOT_RAW_BYTES:
    raise SystemExit(f"ERROR: raw slot-initramfs ({len(buf)} B) exceeds {MAX_SLOT_RAW_BYTES} B cap")

with open(out_raw_p, "wb") as fh:
    fh.write(buf)

fw_count = sum(1 for k in files if k.startswith("lib/firmware/"))
fw_symlinks = sum(1 for k in symlinks if k.startswith("lib/firmware/"))
print(f"SLOT_INITRAMFS_RAW_OK: raw_cpio={len(buf)} fw_files={fw_count} fw_symlinks={fw_symlinks}")
SLOT_IR_PYEOF

  case "$out_path" in
    *.cpio.lz4)
      if ! command -v lz4 >/dev/null 2>&1; then
        rm -f "$tmp_raw"
        echo "ERROR: lz4 required to emit ${out_path}" >&2
        return 1
      fi
      # Linux CONFIG_RD_LZ4 requires legacy LZ4 framing (`-l`, magic 02 21 4c 18)
      lz4 -l -9 -q -f "$tmp_raw" "$tmp_out"
      rm -f "$tmp_raw"
      ;;
    *.cpio.zst)
      if ! command -v zstd >/dev/null 2>&1; then
        rm -f "$tmp_raw"
        echo "ERROR: zstd required to emit ${out_path}" >&2
        return 1
      fi
      zstd -19 -T1 -q -f "$tmp_raw" -o "$tmp_out"
      rm -f "$tmp_raw"
      ;;
    *.cpio.gz)
      gzip -n -9 -c "$tmp_raw" > "$tmp_out"
      rm -f "$tmp_raw"
      ;;
    *.cpio)
      mv -f "$tmp_raw" "$tmp_out"
      ;;
    *)
      if command -v zstd >/dev/null 2>&1; then
        zstd -19 -T1 -q -f "$tmp_raw" -o "$tmp_out"
        rm -f "$tmp_raw"
      else
        gzip -n -9 -c "$tmp_raw" > "$tmp_out"
        rm -f "$tmp_raw"
      fi
      ;;
  esac

  mv -f "$tmp_out" "$out_path"
  local out_sz out_sha
  out_sz=$(wc -c < "$out_path" | tr -d ' ')
  out_sha=$(python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$out_path")
  echo "MZD_SLOT_INITRAMFS_OK: out=${out_path} bytes=${out_sz} sha256=${out_sha}"
}
