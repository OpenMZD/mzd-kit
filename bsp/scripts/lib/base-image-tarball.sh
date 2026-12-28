#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Base Tarball Packager, Mesa Overlay Gate & Post-Build Output Finalizer.

# Reproducible mzd-kit-base-<ver>.tar.zst (or .tar.gz / .tar) packager:
# Bundles kernel zImage + DTB + base initramfs + optional kexec .ko + optional Two-Stage Stage 1/2
# payloads + manifest.json + SHA256SUMS with deterministic uid/gid=0, mtime=0, sorted order.
pack_mzd_kit_base_tarball() {
  local kit_ver="$1"
  local profile="$2"
  local zimage="$3"
  local dtb="$4"
  local initramfs="$5"
  local kexec_ko="$6"
  local out_bundle="$7"
  local stage1_bin="${8:-}"
  local stage2_overlay="${9:-}"
  local slot_initramfs="${10:-}"

  case "$kit_ver" in
    ""|*[!A-Za-z0-9._+-]*)
      echo "ERROR: invalid --kit-version '$kit_ver'" >&2
      return 2
      ;;
  esac
  case "$profile" in
    sd-only|fastboot-emmc-boot1) ;;
    *)
      echo "ERROR: invalid --profile '$profile' (expected sd-only or fastboot-emmc-boot1)" >&2
      return 2
      ;;
  esac
  for req_f in "$zimage" "$dtb" "$initramfs"; do
    if [ -z "$req_f" ] || [ ! -f "$req_f" ] || [ -L "$req_f" ] || [ ! -s "$req_f" ]; then
      echo "ERROR: base bundle component must be an existing non-empty regular non-symlink file: ${req_f:-<empty>}" >&2
      return 2
    fi
  done
  if [ -n "$kexec_ko" ] && { [ ! -f "$kexec_ko" ] || [ -L "$kexec_ko" ] || [ ! -s "$kexec_ko" ]; }; then
    echo "ERROR: --kexec-ko must be an existing non-empty regular non-symlink file: $kexec_ko" >&2
    return 2
  fi
  if { [ -n "$stage1_bin" ] && [ -z "$stage2_overlay" ]; } || { [ -z "$stage1_bin" ] && [ -n "$stage2_overlay" ]; }; then
    echo "ERROR: --stage1-bin and --stage2-overlay must be supplied together" >&2
    return 2
  fi
  for opt_f in "$stage1_bin" "$stage2_overlay" "$slot_initramfs"; do
    if [ -n "$opt_f" ] && { [ ! -f "$opt_f" ] || [ -L "$opt_f" ] || [ ! -s "$opt_f" ]; }; then
      echo "ERROR: optional Two-Stage component must be an existing non-empty regular non-symlink file: $opt_f" >&2
      return 2
    fi
  done
  if [ -z "$out_bundle" ]; then
    echo "ERROR: --out-bundle path is required" >&2
    return 2
  fi
  mkdir -p "$(dirname "$out_bundle")"

  local tmp_tar=""
  local use_zstd=0
  local use_gzip=0
  case "$out_bundle" in
    *.tar.zst)
      if ! command -v zstd >/dev/null 2>&1; then
        echo "ERROR: zstd CLI is required to emit .tar.zst bundles: $out_bundle" >&2
        return 1
      fi
      use_zstd=1
      tmp_tar="${out_bundle}.tmp.$$.tar"
      ;;
    *.tar.gz)
      use_gzip=1
      tmp_tar="${out_bundle}.tmp.$$.tar"
      ;;
    *.tar)
      tmp_tar="${out_bundle}.tmp.$$.tar"
      ;;
    *)
      echo "ERROR: --out-bundle must end with .tar.zst, .tar.gz, or .tar: $out_bundle" >&2
      return 2
      ;;
  esac

  python3 - "$kit_ver" "$profile" "$zimage" "$dtb" "$initramfs" "$kexec_ko" "$tmp_tar" "${MZD_ALLOW_NO_PROPRIETARY_FIRMWARE:-0}" "$stage1_bin" "$stage2_overlay" "$slot_initramfs" << 'PACK_BASE_PYEOF'
import hashlib, io, json, os, struct, sys, tarfile, zlib

kit_ver, profile, zimage, dtb, initramfs, kexec_ko, out_tar, no_prop_fw, stage1_bin, stage2_overlay, slot_initramfs = sys.argv[1:12]
prefix = f"mzd-kit-base-{kit_ver}"

def sha256_bytes(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()

def load_file(path: str) -> bytes:
    with open(path, "rb") as fh:
        return fh.read()

def verify_mzd1_stage1(data: bytes):
    n = len(data)
    if n < 0x240 or n > 256 * 1024 or (n % 4) != 0:
        raise SystemExit(f"ERROR: stage1_bin invalid MZD1 length {n}")
    zmagic, zstart, zend = struct.unpack_from("<III", data, 0x24)
    if zmagic != 0x016F2818 or zstart != 0 or zend != n:
        raise SystemExit("ERROR: stage1_bin invalid ARM32 zImage preamble")
    hdr = data[0x40:0x80]
    if hdr[:4] != b"MZD1":
        raise SystemExit("ERROR: stage1_bin missing MZD1 magic at 0x40")
    abi_ver, hdr_len, _, _, _, _, _, payload_len, payload_crc = struct.unpack_from("<HHHHHHIII", hdr, 4)
    hdr_crc = struct.unpack_from("<I", hdr, 60)[0]
    if hdr_len != 64 or abi_ver == 0 or payload_len != n:
        raise SystemExit("ERROR: stage1_bin invalid MZD1 header fields")
    if (zlib.crc32(hdr[:60]) & 0xFFFFFFFF) != hdr_crc:
        raise SystemExit("ERROR: stage1_bin MZD1 hdr_crc32 mismatch")
    if (zlib.crc32(data[0x80:]) & 0xFFFFFFFF) != payload_crc:
        raise SystemExit("ERROR: stage1_bin MZD1 payload_crc32 mismatch")

entries = []
components = {}

def add_component(key: str, rel_subpath: str, src_path: str):
    data = load_file(src_path)
    if key == "stage1_bin":
        verify_mzd1_stage1(data)
    digest = sha256_bytes(data)
    components[key] = {
        "path": rel_subpath,
        "bytes": len(data),
        "sha256": digest,
    }
    entries.append((rel_subpath, data, 0o644))

add_component("zimage", "zImage", zimage)
add_component("dtb", f"dtb/{os.path.basename(dtb)}", dtb)
add_component("initramfs", f"initramfs/{os.path.basename(initramfs)}", initramfs)
if kexec_ko:
    add_component("kexec_ko", f"kexec/{os.path.basename(kexec_ko)}", kexec_ko)
if stage1_bin:
    add_component("stage1_bin", "stage1/mzd-stage1.bin", stage1_bin)
if stage2_overlay:
    ov_name = "stage2-overlay.cpio.gz" if stage2_overlay.endswith(".gz") else "stage2-overlay.cpio"
    add_component("stage2_overlay", f"stage2/{ov_name}", stage2_overlay)
if slot_initramfs:
    add_component("slot_initramfs", f"stage2/{os.path.basename(slot_initramfs)}", slot_initramfs)

manifest = {
    "schema_version": 1,
    "kit_version": kit_ver,
    "board": "mazda-gen1",
    "arch": "armv7-unknown-linux-gnueabihf",
    "profile": profile,
    "proprietary_firmware_included": (no_prop_fw != "1"),
    "kexec_initrd_addr": "0x1C000000",
    "runtime_dir": "/run/mzd",
    "guest_persist_root": "/var/lib/mzd/guest",
    "components": components,
}
manifest_bytes = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8")
entries.append(("manifest.json", manifest_bytes, 0o644))

sums_lines = []
for rel, data, _ in sorted(entries, key=lambda item: item[0]):
    sums_lines.append(f"{sha256_bytes(data)}  {rel}\n")
sums_bytes = "".join(sums_lines).encode("utf-8")
entries.append(("SHA256SUMS", sums_bytes, 0o644))

with tarfile.open(out_tar, "w", format=tarfile.PAX_FORMAT) as tf:
    for rel, data, mode in sorted(entries, key=lambda item: item[0]):
        ti = tarfile.TarInfo(name=f"{prefix}/{rel}")
        ti.size = len(data)
        ti.mode = mode
        ti.mtime = 0
        ti.uid = 0
        ti.gid = 0
        ti.uname = "root"
        ti.gname = "root"
        tf.addfile(ti, io.BytesIO(data))
PACK_BASE_PYEOF

  if [ "$use_zstd" -eq 1 ]; then
    zstd -19 -T1 -q -f "$tmp_tar" -o "${out_bundle}.tmp.$$"
    rm -f "$tmp_tar"
    mv -f "${out_bundle}.tmp.$$" "$out_bundle"
  elif [ "$use_gzip" -eq 1 ]; then
    gzip -n -9 -c "$tmp_tar" > "${out_bundle}.tmp.$$"
    rm -f "$tmp_tar"
    mv -f "${out_bundle}.tmp.$$" "$out_bundle"
  else
    mv -f "$tmp_tar" "$out_bundle"
  fi
  echo "MZD_KIT_BASE_BUNDLE_OK: out=${out_bundle} ver=${kit_ver} profile=${profile}"
}

# Fail-loud Mesa shader-cache contract gate (`AGENTS.md §5`):
# Refuses stale Mesa overlays (e.g. legacy Mesa 22.3.6 built with `-Dshader-cache=disabled` or
# missing `mesa-profile.txt`) unless explicit debug escape hatch `ALLOW_STALE_MESA_NO_SHADER_CACHE=1`
# is set. Always rejects symlinked `mesa-profile.txt` files.
validate_mesa_overlay_dir() {
  local ov_dir="$1"
  local ctx="${2:-mesa-overlay}"
  local allow_stale="${ALLOW_STALE_MESA_NO_SHADER_CACHE:-0}"

  if [ -z "$ov_dir" ] || [ -L "$ov_dir" ] || [ ! -d "$ov_dir" ]; then
    echo "ERROR (${ctx}): Mesa overlay dir must be an existing non-symlink directory: ${ov_dir:-<empty>}" >&2
    return 1
  fi

  local profs=()
  local cand=""
  for cand in "$ov_dir/usr/share/mzd/mesa-profile.txt" "$ov_dir/usr/share/greenlight/mesa-profile.txt"; do
    if [ -L "$cand" ]; then
      echo "ERROR (${ctx}): refusing symlinked Mesa profile ${cand}" >&2
      return 1
    fi
    if [ -e "$cand" ] && [ ! -f "$cand" ]; then
      echo "ERROR (${ctx}): refusing non-regular Mesa profile ${cand}" >&2
      return 1
    fi
    if [ -f "$cand" ]; then
      profs+=("$cand")
    fi
  done

  if [ "${#profs[@]}" -eq 0 ]; then
    if [ "$allow_stale" = "1" ]; then
      echo "WARNING (${ctx}): ALLOW_STALE_MESA_NO_SHADER_CACHE=1 overriding missing usr/share/{mzd,greenlight}/mesa-profile.txt in ${ov_dir}!" >&2
      return 0
    fi
    echo "ERROR (${ctx}): Mesa overlay at ${ov_dir} is missing usr/share/{mzd,greenlight}/mesa-profile.txt (stale/unverified Mesa without verified shader_cache=enabled!). Rebuild via bsp/scripts/build-etnaviv-userspace.sh or set ALLOW_STALE_MESA_NO_SHADER_CACHE=1 only for debugging." >&2
    return 1
  fi

  local prof=""
  for prof in "${profs[@]}"; do
    local sc_val=""
    local ver_val=""
    local line=""
    local sc_count=0
    local ver_count=0
    local fail_reasons=()
    while IFS= read -r line || [ -n "$line" ]; do
      line="${line%$'\r'}"
      case "$line" in
        shader_cache=*)
          sc_val="${line#shader_cache=}"
          sc_count=$((sc_count + 1))
          ;;
        mesa_ver=*)
          ver_val="${line#mesa_ver=}"
          ver_count=$((ver_count + 1))
          case "$ver_val" in
            22.3|22.3.*)
              fail_reasons+=("stale mesa_ver='${ver_val}' (Mesa 22.3.x lacks verified etnaviv disk shader cache; require 24.0.9+)")
              ;;
          esac
          ;;
      esac
    done < "$prof"

    if [ "$sc_count" -ne 1 ] || [ "$sc_val" != "enabled" ]; then
      fail_reasons+=("shader_cache='${sc_val:-<missing>}' (must be exactly 'enabled')")
    fi
    if [ "$ver_count" -gt 1 ]; then
      fail_reasons+=("duplicate mesa_ver entries (${ver_count})")
    fi

    if [ "${#fail_reasons[@]}" -gt 0 ]; then
      local joined
      joined=$(IFS='; '; echo "${fail_reasons[*]}")
      if [ "$allow_stale" = "1" ]; then
        echo "WARNING (${ctx}): ALLOW_STALE_MESA_NO_SHADER_CACHE=1 overriding Mesa gate on ${prof}: ${joined}" >&2
        continue
      fi
      echo "ERROR (${ctx}): Mesa overlay ${prof} failed shader-cache gate: ${joined}. Point ETNAVIV_OVERLAY_DIR at a Mesa 24.0.9+ build (or set ALLOW_STALE_MESA_NO_SHADER_CACHE=1 only for debugging)." >&2
      return 1
    fi

    echo "MESA_OVERLAY_GATE_OK (${ctx}): profile=${prof} mesa_ver=${ver_val:-unknown} shader_cache=${sc_val}"
  done
  return 0
}

dispatch_base_image_standalone_modes() {
if [ "$CHECK_MESA_OVERLAY_ONLY" = "1" ]; then
  validate_mesa_overlay_dir "$CHECK_MESA_OVERLAY_DIR" "cli --check-mesa-overlay"
  exit $?
fi

if [ "$EMIT_STAGE2_OVERLAY_ONLY" = "1" ]; then
  build_stage2_overlay_cpio_gz \
    "$GREENLIGHT_OPTION_A2_BIN" \
    "$MZD_CARRIER_BIN" \
    "$PACK_BUNDLE_KEXEC_KO" \
    "$EMIT_STAGE2_OVERLAY_OUT"
  exit $?
fi

if [ "$EMIT_SLOT_INITRAMFS_ONLY" = "1" ]; then
  build_slot_initramfs_cpio \
    "${SLOT_INITRAMFS_BASE_SRC:-$PACK_BUNDLE_INITRAMFS}" \
    "$SLOT_INITRAMFS_BUSYBOX_BIN" \
    "$SLOT_INITRAMFS_FW_DIR" \
    "$SLOT_INITRAMFS_INIT_SCRIPT" \
    "$EMIT_SLOT_INITRAMFS_OUT"
  exit $?
fi

if [ "$PACK_BASE_BUNDLE_ONLY" = "1" ]; then
  pack_mzd_kit_base_tarball \
    "$MZD_KIT_VERSION" \
    "$PACK_BUNDLE_PROFILE" \
    "$PACK_BUNDLE_ZIMAGE" \
    "$PACK_BUNDLE_DTB" \
    "$PACK_BUNDLE_INITRAMFS" \
    "$PACK_BUNDLE_KEXEC_KO" \
    "$PACK_BUNDLE_OUT" \
    "$PACK_BUNDLE_STAGE1_BIN" \
    "$PACK_BUNDLE_STAGE2_OVERLAY" \
    "$PACK_BUNDLE_SLOT_INITRAMFS"
  exit $?
fi
}

finalize_base_image_outputs() {
if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
  RAW_FB_CPIO="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio"
  ZST_FB_CPIO="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
  if [ -f "$RAW_FB_CPIO" ]; then
    echo "=== Compressing Split-TOOB type=1 initrd with host zstd -19 ==="
    zstd -19 -T1 -f -q "$RAW_FB_CPIO" -o "$ZST_FB_CPIO"
    rm -f "$RAW_FB_CPIO"
  fi
  ZIMG_FB="$GREENLIGHT_OUT_DIR/zImage-7.3.7-greenlight-${IMAGE_TAG}-fastboot-${GREENLIGHT_KERNEL_COMP}-dtb"
  python3 - "$ZIMG_FB" "$ZST_FB_CPIO" "$GREENLIGHT_KERNEL_COMP" << 'FB_SUM_PYEOF'
import os, sys
zimg, initrd, comp = sys.argv[1:4]
zsz = os.path.getsize(zimg)
isz = os.path.getsize(initrd)
safe_cap = 36472 * 512  # 18,673,664 B (17.808 MiB safe IBC /dev/ffx00 cap)
stock_cpio = 3987456    # ~3.803 MiB (7,788 Stock sectors packed inside type=1 CPIO)
tot = zsz + isz
tot_with_stock = tot + stock_cpio
print(f"=== Phase 2B Split-TOOB Footprint ({comp.upper()} kernel + ZSTD-19 initrd) ===")
print(f"  type=0 kernel+DTB ({os.path.basename(zimg)}): {zsz:>10,d} B ({zsz/1048576:6.3f} MiB)")
print(f"  type=1 initrd     ({os.path.basename(initrd)}): {isz:>10,d} B ({isz/1048576:6.3f} MiB)")
print(f"  Combined (no stock CPIO):           {tot:>10,d} B ({tot/1048576:6.3f} MiB)  headroom={(safe_cap - tot)/1024:+8.1f} KiB vs 17.808 MiB cap")
print(f"  Projected (+3.803 MiB Stock CPIO):  {tot_with_stock:>10,d} B ({tot_with_stock/1048576:6.3f} MiB)  headroom={(safe_cap - tot_with_stock)/1024:+8.1f} KiB vs 17.808 MiB cap")
FB_SUM_PYEOF
fi

# Emit reproducible mzd-kit-base-<ver>.tar.zst (or --emit-base-tarball) when requested or zstd is available
BASE_BUNDLE_OUT="${MZD_EMIT_BASE_TARBALL:-}"
if [ -z "$BASE_BUNDLE_OUT" ] && command -v zstd >/dev/null 2>&1; then
  BASE_BUNDLE_OUT="$GREENLIGHT_OUT_DIR/mzd-kit-base-${MZD_KIT_VERSION}.tar.zst"
fi
if [ -n "$BASE_BUNDLE_OUT" ]; then
  if [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ]; then
    BUNDLE_ZIMG="$GREENLIGHT_OUT_DIR/zImage-7.3.7-greenlight-${IMAGE_TAG}-fastboot-${GREENLIGHT_KERNEL_COMP}"
    BUNDLE_DTB="$GREENLIGHT_OUT_DIR/imx6q-mazda-cmu-fastboot.dtb"
    if [ -f "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio.zst" ]; then
      BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio.zst"
    else
      BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}-fastboot.cpio"
    fi
    BUNDLE_PROF="fastboot-emmc-boot1"
  else
    BUNDLE_ZIMG="$GREENLIGHT_OUT_DIR/zImage-7.3.7-greenlight-${IMAGE_TAG}"
    BUNDLE_DTB="$GREENLIGHT_OUT_DIR/imx6q-mazda-cmu.dtb"
    case "${GREENLIGHT_INITRAMFS_COMPRESS}" in
      xz) BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.xz" ;;
      *)  BUNDLE_INITRD="$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.gz" ;;
    esac
    if [ ! -f "$BUNDLE_INITRD" ]; then
      for cand in \
        "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.gz" \
        "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio.xz" \
        "$GREENLIGHT_OUT_DIR/initramfs-${IMAGE_TAG}.cpio"; do
        if [ -f "$cand" ]; then
          BUNDLE_INITRD="$cand"
          break
        fi
      done
    fi
    BUNDLE_PROF="sd-only"
  fi
  BUNDLE_KEXEC=""
  [ -f "$GREENLIGHT_OUT_DIR/oc_kexec_jump-${IMAGE_TAG}.ko" ] && BUNDLE_KEXEC="$GREENLIGHT_OUT_DIR/oc_kexec_jump-${IMAGE_TAG}.ko"
  BUNDLE_STAGE1="$MZD_STAGE1_BIN"
  BUNDLE_STAGE2_OV="$MZD_STAGE2_OVERLAY"
  if [ -z "$BUNDLE_STAGE2_OV" ] && [ -n "$BUNDLE_STAGE1" ] && [ "$GREENLIGHT_FASTBOOT_PROFILE" = "1" ] \
    && [ -f "$GREENLIGHT_OUT_DIR/option-a2-ffx00" ] && [ -f "$GREENLIGHT_OUT_DIR/mzd-carrier" ] \
    && [ -n "$BUNDLE_KEXEC" ]; then
    AUTO_S2_OV="$GREENLIGHT_OUT_DIR/stage2-overlay-${IMAGE_TAG}.cpio.gz"
    build_stage2_overlay_cpio_gz \
      "$GREENLIGHT_OUT_DIR/option-a2-ffx00" \
      "$GREENLIGHT_OUT_DIR/mzd-carrier" \
      "$BUNDLE_KEXEC" \
      "$AUTO_S2_OV"
    BUNDLE_STAGE2_OV="$AUTO_S2_OV"
  elif [ -z "$BUNDLE_STAGE1" ] && [ -n "$BUNDLE_STAGE2_OV" ]; then
    echo "INFO: --stage2-overlay provided without --stage1-bin; omitting unpaired stage2_overlay from base tarball" >&2
    BUNDLE_STAGE2_OV=""
  fi
  BUNDLE_SLOT_IR="$MZD_SLOT_INITRAMFS"
  if [ -z "$BUNDLE_SLOT_IR" ] && [ -n "$BUNDLE_STAGE1" ] && [ -f "$BUNDLE_INITRD" ]; then
    AUTO_SLOT_INIT="$REPO_DIR/bsp/mazda-gen1/init/slot-init"
    if [ -f "$GREENLIGHT_OUT_DIR/slot-init.elf" ]; then
      AUTO_SLOT_INIT="$GREENLIGHT_OUT_DIR/slot-init.elf"
    fi
    if [ "$AUTO_SLOT_INIT" = "$GREENLIGHT_OUT_DIR/slot-init.elf" ] && command -v lz4 >/dev/null 2>&1; then
      AUTO_SLOT_IR="$GREENLIGHT_OUT_DIR/slot-initramfs-${IMAGE_TAG}.cpio.lz4"
    else
      AUTO_SLOT_IR="$GREENLIGHT_OUT_DIR/slot-initramfs-${IMAGE_TAG}.cpio.zst"
    fi
    build_slot_initramfs_cpio \
      "$BUNDLE_INITRD" "" "" "$AUTO_SLOT_INIT" "$AUTO_SLOT_IR"
    BUNDLE_SLOT_IR="$AUTO_SLOT_IR"
  fi
  pack_mzd_kit_base_tarball \
    "$MZD_KIT_VERSION" "$BUNDLE_PROF" "$BUNDLE_ZIMG" "$BUNDLE_DTB" "$BUNDLE_INITRD" \
    "$BUNDLE_KEXEC" "$BASE_BUNDLE_OUT" "$BUNDLE_STAGE1" "$BUNDLE_STAGE2_OV" "$BUNDLE_SLOT_IR"
fi
}
