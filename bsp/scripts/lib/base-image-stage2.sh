#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Reproducible Pure-Stock-3.0.35 Stage 2 Overlay Builder (`build_stage2_overlay_cpio_gz`).

# Reproducible Pure-Stock-3.0.35 Stage 2 overlay builder (`#37 + #38`):
# Packs static ARMv7 musl `option-a2-ffx00` (/mzd-boot), static ARMv7 musl `mzd-carrier`
# (/bin/mzd-carrier), and `oc_kexec_jump.ko` (/lib/mzd-boot/oc_kexec_jump.ko) into a deterministic
# uid=0/gid=0/mtime=0 SVR4 newc CPIO compressed with gzip mtime=0 (`<= 12 MiB`).
build_stage2_overlay_cpio_gz() {
  local opt_a2="$1"
  local carrier="$2"
  local kexec_ko="$3"
  local out_path="$4"

  for req_f in "$opt_a2" "$carrier" "$kexec_ko"; do
    if [ -z "$req_f" ] || [ ! -f "$req_f" ] || [ -L "$req_f" ] || [ ! -s "$req_f" ]; then
      echo "ERROR: stage2-overlay input must be an existing non-empty regular non-symlink file: ${req_f:-<empty>}" >&2
      return 2
    fi
  done
  if [ -z "$out_path" ]; then
    echo "ERROR: stage2-overlay output path is required" >&2
    return 2
  fi
  mkdir -p "$(dirname "$out_path")"
  local tmp_out="${out_path}.tmp.$$"
  rm -f "$tmp_out"

  python3 - "$opt_a2" "$carrier" "$kexec_ko" "$tmp_out" "$out_path" << 'S2_OVL_PYEOF'
import gzip, hashlib, os, struct, sys

opt_a2_p, carrier_p, kexec_p, out_p, final_p = sys.argv[1:6]
MAX_OVERLAY_BYTES = 12 * 1024 * 1024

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
                raise SystemExit(f"ERROR: {label} has PT_INTERP (must be static ARMv7 musl ELF)")
            if p_type == 2:
                # PT_DYNAMIC: check DT_NEEDED == 0
                _, p_off, _, _, p_fsz = struct.unpack_from("<5I", data, e_phoff + i * e_phentsize)
                pos = p_off
                end = min(len(data), p_off + p_fsz)
                while pos + 8 <= end:
                    d_tag, _ = struct.unpack_from("<II", data, pos)
                    pos += 8
                    if d_tag == 0:
                        break
                    if d_tag == 1:
                        raise SystemExit(f"ERROR: {label} has DT_NEEDED (must be static ARMv7 musl ELF)")

with open(opt_a2_p, "rb") as fh:
    opt_a2 = fh.read()
with open(carrier_p, "rb") as fh:
    carrier = fh.read()
with open(kexec_p, "rb") as fh:
    kexec_ko = fh.read()

verify_static_arm32_elf(opt_a2, "option-a2-ffx00 (/mzd-boot)")
verify_static_arm32_elf(carrier, "mzd-carrier (/bin/mzd-carrier)")
if len(kexec_ko) < 52 or kexec_ko[:4] != b"\x7fELF":
    raise SystemExit("ERROR: oc_kexec_jump.ko is not an ELF object")
if b"glkx_abi=v2_cached" not in kexec_ko or b"glkx_stock_pid1=1" not in kexec_ko:
    raise SystemExit("ERROR: oc_kexec_jump.ko missing required glkx_abi=v2_cached / glkx_stock_pid1=1 ABI markers")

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

add_entry("bin", 0o040755, 2, b"")
add_entry("bin/mzd-carrier", 0o100755, 1, carrier)
add_entry("lib", 0o040755, 2, b"")
add_entry("lib/mzd-boot", 0o040755, 2, b"")
add_entry("lib/mzd-boot/oc_kexec_jump.ko", 0o100644, 1, kexec_ko)
add_entry("mzd-boot", 0o100755, 1, opt_a2)
ino = 0
add_entry("TRAILER!!!", 0, 1, b"")

if final_p.endswith(".cpio"):
    final_bytes = bytes(buf)
else:
    final_bytes = gzip.compress(bytes(buf), compresslevel=9, mtime=0)

if len(final_bytes) > MAX_OVERLAY_BYTES:
    raise SystemExit(f"ERROR: stage2-overlay ({len(final_bytes)} B) exceeds 12 MiB cap")

with open(out_p, "wb") as fh:
    fh.write(final_bytes)

print(f"MZD_STAGE2_OVERLAY_OK: bytes={len(final_bytes)} raw_cpio={len(buf)} sha256={hashlib.sha256(final_bytes).hexdigest()}")
S2_OVL_PYEOF
  mv -f "$tmp_out" "$out_path"
}
