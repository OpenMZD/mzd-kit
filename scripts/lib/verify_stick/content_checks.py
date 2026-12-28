# SPDX-License-Identifier: GPL-3.0-or-later
"""CarPlay (`cprxd` ELF + `cprxd.sh` hook) and Mesa shader-cache archive validators."""

import posixpath
import re
import tarfile

from verify_stick.archives import (
    is_mesa_driver_path,
    normalize_archive_path,
    resolve_link_target,
    verify_radio_nvs,
    walk_initramfs_stream,
)
from verify_stick.elf_abi import parse_elf32_arm
from verify_stick.report import (
    CPRXD_CANONICAL_PATHS,
    WL128X_FW,
    WL128X_NVS,
    CPRXD_HOOK_PATH,
    CPRXD_REQUIRED_NEEDED,
    CPRXD_REQUIRED_STAGE,
    CPRXD_REQUIRED_UUID,
    DEFAULT_CANONICAL_CARPLAY_VAULT,
    DEFAULT_RETIRED_CARPLAY_VAULT,
    MAX_ARCHIVE_MEMBER_BYTES,
    MAX_MESA_PROFILE_BYTES,
    MESA_PROFILE_PATHS,
    MESA_PROFILE_PATH_SET,
)


def is_cprxd_path(norm_path, data_prefix=b""):
    if norm_path in CPRXD_CANONICAL_PATHS:
        return True
    if posixpath.basename(norm_path) == "cprxd" and data_prefix.startswith(b"\x7fELF"):
        return True
    return False


def validate_cprxd_binary(report, data, source_desc):
    try:
        info = parse_elf32_arm(data, source_desc)
    except ValueError as exc:
        report.fail(f"{source_desc}: invalid ARMv7 ELF ({exc})")
        return

    errs = []
    if CPRXD_REQUIRED_NEEDED not in info["dt_needed"]:
        errs.append(
            f"missing DT_NEEDED `{CPRXD_REQUIRED_NEEDED}` (found: {info['dt_needed']})"
        )
    if CPRXD_REQUIRED_UUID not in data:
        errs.append(
            f"missing Wireless CarPlay EIR UUID `{CPRXD_REQUIRED_UUID.decode('ascii')}`"
        )
    if CPRXD_REQUIRED_STAGE not in data:
        errs.append(f"missing `{CPRXD_REQUIRED_STAGE.decode('ascii')}` stage marker")

    if errs:
        report.fail(
            f"{source_desc}: lobotomized cprxd rejected (rebuild via "
            f"`cprxd/scripts/build-armhf-repro.sh` with `--features bluez-dbus`): "
            f"{'; '.join(errs)}"
        )
    else:
        report.ok(
            f"{source_desc}: verified BlueZ-DBus CarPlay cprxd "
            f"(ARMv7 LE ELF, DT_NEEDED {CPRXD_REQUIRED_NEEDED}, EIR UUID + {CPRXD_REQUIRED_STAGE.decode('ascii')})"
        )


def resolve_archive_cprxd_candidates(report, files_map, symlinks_map, archive_label):
    """Yield (source_desc, bytes) for every cprxd binary found in an archive."""
    resolved = []
    seen_paths = set()
    for cpath in sorted(CPRXD_CANONICAL_PATHS):
        if cpath in files_map:
            resolved.append((f"{archive_label}:/{cpath}", files_map[cpath]))
            seen_paths.add(cpath)
        elif cpath in symlinks_map:
            cur = cpath
            hops = 0
            while cur in symlinks_map and hops < 8:
                cur = resolve_link_target(cur, symlinks_map[cur])
                hops += 1
            if cur in files_map:
                resolved.append((f"{archive_label}:/{cpath} -> /{cur}", files_map[cur]))
                seen_paths.add(cur)
            else:
                report.fail(
                    f"{archive_label}:/{cpath} is a dangling symlink -> {symlinks_map[cpath]!r}"
                )
    for path, blob in sorted(files_map.items()):
        if path not in seen_paths and is_cprxd_path(path, blob[:4]):
            resolved.append((f"{archive_label}:/{path}", blob))
    return resolved


def validate_cprxd_hook_script(
    report,
    files_map,
    symlinks_map,
    archive_label,
    canonical_vault=DEFAULT_CANONICAL_CARPLAY_VAULT,
    retired_vault=DEFAULT_RETIRED_CARPLAY_VAULT,
):
    """Fail-closed validation of `/etc/mzd/services.d/cprxd.sh` when present in an archive."""
    if CPRXD_HOOK_PATH in symlinks_map:
        report.fail(
            f"{archive_label}:/{CPRXD_HOOK_PATH} must be a regular file, not a symlink "
            f"(init launch_mzd_services skips symlinked hooks)"
        )
        return
    if CPRXD_HOOK_PATH not in files_map:
        return
    src = f"{archive_label}:/{CPRXD_HOOK_PATH}"
    try:
        text = files_map[CPRXD_HOOK_PATH].decode("utf-8")
    except UnicodeDecodeError as exc:
        report.fail(f"{src}: invalid UTF-8 ({exc})")
        return

    active_lines = [ln for ln in text.splitlines() if not ln.lstrip().startswith("#")]
    active = "\n".join(active_lines)
    errs = []
    ret_re = re.escape(retired_vault)
    can_re = re.escape(canonical_vault)

    if re.search(
        rf'(?:^|[;\s])STATE_DIR\s*=\s*["\']?(?:\$\{{?CPRX_ROOT\}}?)?{ret_re}\b',
        active,
        re.M,
    ):
        errs.append(
            f"assigns STATE_DIR to unpersisted {retired_vault} "
            f"(wipes CarPlay HAP pairings on cold reboot)"
        )
    if re.search(rf'\bCPRX_(?:HOMEKIT|BT_CACHE)\s*=[^\n]*{ret_re}\b', active):
        errs.append(f"points CPRX_HOMEKIT or CPRX_BT_CACHE into unpersisted {retired_vault}")
    if re.search(rf'\bmkdir\b[^\n]*{ret_re}\b', active):
        errs.append(f"creates unpersisted {retired_vault} directory")

    direct_vault_hk = re.search(
        rf'\bexport\s+CPRX_HOMEKIT\s*=\s*["\']?(?:\$\{{?CPRX_ROOT\}}?)?{can_re}/homekit\.bin["\']?',
        active,
    )
    state_dir_vault = re.search(
        rf'(?:^|[;\s])STATE_DIR\s*=\s*["\']?(?:\$\{{?CPRX_ROOT\}}?)?{can_re}["\']?(?:$|[;\s])',
        active,
        re.M,
    )
    state_dir_hk = re.search(
        r'\bexport\s+CPRX_HOMEKIT\s*=\s*["\']?\$\{?STATE_DIR\}?/homekit\.bin["\']?',
        active,
    )
    if not (direct_vault_hk or (state_dir_vault and state_dir_hk)):
        errs.append(
            f"CPRX_HOMEKIT must point inside vaulted {canonical_vault} "
            f"(matching init and mzd-persist)"
        )

    if not re.search(r'\bexport\s+CPRX_NAME\s*=', active):
        errs.append("missing `export CPRX_NAME=...` to sync AirPlay /info & BlueZ alias with mzdd")

    if re.search(r'\belse\s*\n\s*exit\s+0\b', active):
        errs.append("silently exits 0 on missing/symlinked cprxd binary (must fail loudly)")

    if errs:
        report.fail(f"{src}: invalid cprxd service hook: {'; '.join(errs)}")
    else:
        report.ok(
            f"{src}: verified vaulted CarPlay state dir ({canonical_vault}), "
            f"CPRX_NAME sync & fail-loudly binary check"
        )


def validate_mesa_shader_cache(report, files_map, symlinks_map, mesa_drivers, archive_label):
    """Fail-closed Mesa shader-cache contract gate whenever etnaviv_dri.so or libgallium-*.so is present."""
    if not mesa_drivers:
        return
    drv_desc = ", ".join(sorted(mesa_drivers))
    symlink_hits = [p for p in MESA_PROFILE_PATHS if p in symlinks_map]
    if symlink_hits:
        report.fail(
            f"{archive_label}: Mesa profile {', '.join('/' + p for p in symlink_hits)} must be a "
            f"regular file, not a symlink (drivers: {drv_desc})"
        )
        return
    present = [p for p in MESA_PROFILE_PATHS if p in files_map]
    if not present:
        report.fail(
            f"{archive_label}: Mesa driver(s) present ({drv_desc}) but "
            f"/usr/share/{{mzd,greenlight}}/mesa-profile.txt is missing — refuses stale/unverified "
            f"Mesa without shader_cache=enabled"
        )
        return
    for prof_path in present:
        src = f"{archive_label}:/{prof_path}"
        try:
            text = files_map[prof_path].decode("utf-8")
        except UnicodeDecodeError as exc:
            report.fail(f"{src}: invalid UTF-8 in mesa-profile.txt ({exc})")
            continue
        sc_vals = []
        ver_vals = []
        for raw_ln in text.splitlines():
            ln = raw_ln.rstrip("\r")
            if ln.startswith("shader_cache="):
                sc_vals.append(ln[len("shader_cache=") :])
            elif ln.startswith("mesa_ver="):
                ver_vals.append(ln[len("mesa_ver=") :])
        errs = []
        if len(sc_vals) != 1 or sc_vals[0] != "enabled":
            got = sc_vals[0] if len(sc_vals) == 1 else (repr(sc_vals) if sc_vals else "<missing>")
            errs.append(f"shader_cache={got} (must be exactly 'enabled')")
        ver_str = ver_vals[-1] if ver_vals else "unknown"
        for v in ver_vals:
            if v == "22.3" or v.startswith("22.3."):
                errs.append(
                    f"stale mesa_ver={v} (Mesa 22.3.x lacks verified etnaviv disk shader cache; require 24.0.9+)"
                )
        if errs:
            report.fail(f"{src}: failed Mesa shader-cache gate ({'; '.join(errs)}; drivers: {drv_desc})")
        else:
            report.ok(f"{src}: verified Mesa {ver_str} shader_cache=enabled (drivers: {drv_desc})")


def inspect_rootfs_tar(
    report,
    tar_path,
    rel_label,
    canonical_vault=DEFAULT_CANONICAL_CARPLAY_VAULT,
    retired_vault=DEFAULT_RETIRED_CARPLAY_VAULT,
):
    files_map = {}
    symlinks_map = {}
    hardlinks_map = {}
    mesa_drivers = set()

    def scan_tar(extra_targets=None):
        with tarfile.open(tar_path, "r:") as tf:
            for member in tf:
                norm = normalize_archive_path(member.name)
                if not norm:
                    continue
                if extra_targets is None and (member.isfile() or member.islnk() or member.issym()):
                    if is_mesa_driver_path(norm):
                        mesa_drivers.add(norm)
                if extra_targets is not None:
                    wanted = norm in extra_targets
                else:
                    wanted = (
                        norm in CPRXD_CANONICAL_PATHS
                        or norm in (WL128X_NVS, WL128X_FW)
                        or norm == CPRXD_HOOK_PATH
                        or norm in MESA_PROFILE_PATH_SET
                        or posixpath.basename(norm) == "cprxd"
                    )
                if not wanted:
                    continue
                if member.isfile():
                    cap = MAX_MESA_PROFILE_BYTES if norm in MESA_PROFILE_PATH_SET else MAX_ARCHIVE_MEMBER_BYTES
                    if member.size > cap:
                        raise tarfile.TarError(f"/{norm} exceeds max archive member size cap")
                    fobj = tf.extractfile(member)
                    if fobj is not None:
                        files_map[norm] = fobj.read()
                        symlinks_map.pop(norm, None)
                elif member.issym():
                    symlinks_map[norm] = member.linkname
                    files_map.pop(norm, None)
                elif member.islnk():
                    hardlinks_map[norm] = normalize_archive_path(member.linkname)

    try:
        scan_tar()
        # Only re-scan if a selected path was a symlink/hardlink to another archive path.
        tried = set()
        for _hop in range(8):
            needed = set()
            for sp, raw_tgt in symlinks_map.items():
                if sp == CPRXD_HOOK_PATH or sp in MESA_PROFILE_PATH_SET:
                    continue
                tgt = resolve_link_target(sp, raw_tgt)
                if tgt and tgt not in files_map and tgt not in symlinks_map and tgt not in tried:
                    needed.add(tgt)
            for _hp, tgt in hardlinks_map.items():
                if tgt and tgt not in files_map and tgt not in tried:
                    needed.add(tgt)
            if not needed:
                break
            tried.update(needed)
            scan_tar(extra_targets=needed)
    except (tarfile.TarError, OSError) as exc:
        report.fail(f"{rel_label}: failed to parse tar archive: {exc}")
        return 0

    for hpath, tgt in hardlinks_map.items():
        if tgt in files_map:
            files_map[hpath] = files_map[tgt]
        else:
            report.fail(f"{rel_label}:/{hpath} hardlink target `/{tgt}` missing in archive")

    verify_radio_nvs(report, files_map, symlinks_map, rel_label)
    validate_cprxd_hook_script(report, files_map, symlinks_map, rel_label, canonical_vault, retired_vault)
    validate_mesa_shader_cache(report, files_map, symlinks_map, mesa_drivers, rel_label)
    candidates = resolve_archive_cprxd_candidates(report, files_map, symlinks_map, rel_label)
    for desc, blob in candidates:
        validate_cprxd_binary(report, blob, desc)
    return len(candidates)


def inspect_initramfs_file(
    report,
    ir_path,
    rel_label,
    zstd_cmd,
    allow_missing_zstd,
    canonical_vault=DEFAULT_CANONICAL_CARPLAY_VAULT,
    retired_vault=DEFAULT_RETIRED_CARPLAY_VAULT,
    *,
    is_slot,
):
    try:
        with open(ir_path, "rb") as fh:
            raw = fh.read()
    except OSError as exc:
        report.fail(f"{rel_label}: unreadable initramfs: {exc}")
        return 0, 0

    files_map = {}
    symlinks_map = {}
    mesa_drivers = set()
    state = {"skipped_zstd_frames": 0}
    try:
        walk_initramfs_stream(
            raw, files_map, symlinks_map, rel_label, zstd_cmd, state, 0, mesa_drivers=mesa_drivers
        )
        tried = set()
        for _hop in range(8):
            needed = set()
            for sp, raw_tgt in symlinks_map.items():
                if sp == CPRXD_HOOK_PATH or sp in MESA_PROFILE_PATH_SET:
                    continue
                tgt = resolve_link_target(sp, raw_tgt)
                if tgt and tgt not in files_map and tgt not in symlinks_map and tgt not in tried:
                    needed.add(tgt)
            if not needed:
                break
            tried.update(needed)
            hop_state = {"skipped_zstd_frames": 0}
            walk_initramfs_stream(
                raw, files_map, symlinks_map, rel_label, zstd_cmd, hop_state, 0, extra_targets=needed
            )
    except ValueError as exc:
        report.fail(str(exc))
        return 0, state["skipped_zstd_frames"]

    skipped = state["skipped_zstd_frames"]
    if skipped > 0:
        if allow_missing_zstd:
            report.warn(
                f"{rel_label}: --allow-missing-zstd enabled; skipped {skipped} zstd frame(s) "
                f"without decompression (uncompressed overlays still inspected)"
            )
        else:
            report.fail(
                f"{rel_label}: zstd decompressor not installed on host; cannot inspect "
                f"{skipped} zstd frame(s) (install zstd or pass --allow-missing-zstd)"
            )

    if not is_slot and not skipped:  # slot firmware was checked during manifest verification
        verify_radio_nvs(report, files_map, symlinks_map, rel_label)
    validate_cprxd_hook_script(report, files_map, symlinks_map, rel_label, canonical_vault, retired_vault)
    validate_mesa_shader_cache(report, files_map, symlinks_map, mesa_drivers, rel_label)
    candidates = resolve_archive_cprxd_candidates(report, files_map, symlinks_map, rel_label)
    for desc, blob in candidates:
        validate_cprxd_binary(report, blob, desc)
    return len(candidates), skipped
