# SPDX-License-Identifier: GPL-3.0-or-later
"""Stage 1..6 orchestrator for the read-only consumer USB stick verifier."""

import os
import stat
import sys

from verify_stick.archives import find_zstd_cli
from verify_stick.content_checks import inspect_initramfs_file, inspect_rootfs_tar
from verify_stick.elf_abi import verify_static_musl_arm_elf
from verify_stick.manifest import (
    find_forbidden_bench_tokens_in_text,
    parse_cmu_boot_toml,
    parse_fdt_chosen_bootargs,
    parse_sha256sums_file,
)
from verify_stick.report import (
    AuditReport,
    DEFAULT_CANONICAL_CARPLAY_VAULT,
    DEFAULT_RETIRED_CARPLAY_VAULT,
    FORBIDDEN_BENCH_RAW_RE,
    MAX_LIVE_INITRAMFS_BYTES,
    MAX_LIVE_KERNEL_BYTES,
    MAX_MANIFEST_BYTES,
    MAX_STAGE2_OVERLAY_BYTES,
    MZD1_MAX_BYTES,
    PAYLOAD_KEYS,
    REQUIRED_BOOTSTRAP_FILES,
    V74_UP_TRIGGER,
    resolve_no_symlink,
    sha256_file,
)
from verify_stick.two_stage import (
    verify_mzd1_stage1_file,
    verify_slot_initramfs_file,
    verify_stage2_overlay_file,
)


def check_manifest_and_sums(report, usb_dir, zstd_cmd, allow_missing_zstd):
    print("\n[1/6] cmu-boot.toml & SHA256SUMS integrity")
    toml_path, toml_st, toml_err = resolve_no_symlink(usb_dir, "cmu-boot.toml")
    root_kv, sha_kv, safety_kv = {}, {}, {}
    payload_sizes = {}
    dtb_full_path = None

    if toml_err is not None:
        report.fail(f"cmu-boot.toml: {toml_err}")
    elif toml_st.st_size == 0 or toml_st.st_size > MAX_MANIFEST_BYTES:
        report.fail(f"cmu-boot.toml invalid size ({toml_st.st_size} bytes)")
    else:
        with open(toml_path, "rb") as fh:
            toml_raw = fh.read()
        try:
            toml_text = toml_raw.decode("utf-8")
            root_kv, sha_kv, safety_kv = parse_cmu_boot_toml(toml_text)
        except (UnicodeDecodeError, ValueError) as exc:
            report.fail(f"cmu-boot.toml parse failed: {exc}")
        else:
            if safety_kv.get("defer_on_reverse") is False:
                report.fail("cmu-boot.toml: [safety].defer_on_reverse = false violates FMVSS 111 default")
            report.ok(
                f"cmu-boot.toml schema=1 valid "
                f"(name={root_kv.get('name', '<unnamed>')!r}, board={root_kv['board']!r})"
            )
            for pkey in PAYLOAD_KEYS:
                if pkey not in root_kv:
                    continue
                prel = root_kv[pkey]
                pfull, _pst, perr = resolve_no_symlink(usb_dir, prel)
                if perr is not None:
                    report.fail(f"cmu-boot.toml `{pkey}` ({prel}): {perr}")
                    continue
                psz, actual_sha = sha256_file(pfull)
                if actual_sha != sha_kv[pkey]:
                    report.fail(
                        f"cmu-boot.toml `{pkey}` ({prel}) SHA-256 mismatch: "
                        f"expected {sha_kv[pkey]}, got {actual_sha}"
                    )
                else:
                    payload_sizes[pkey] = psz
                    if pkey == "dtb":
                        dtb_full_path = pfull
                    report.ok(f"manifest `{pkey}` ({prel}): {psz} B, SHA-256 verified")
                    if pkey == "stage1_bin":
                        verify_mzd1_stage1_file(report, pfull, prel)
                    elif pkey == "stage2_overlay":
                        verify_stage2_overlay_file(report, pfull, prel)
                    elif pkey == "slot_initramfs":
                        verify_slot_initramfs_file(report, pfull, prel, zstd_cmd, allow_missing_zstd)

    sums_path, _sums_st, sums_err = resolve_no_symlink(usb_dir, "SHA256SUMS")
    reported_rootfs_errors = set()
    if sums_err is not None:
        report.fail(f"SHA256SUMS: {sums_err}")
    else:
        try:
            root_sums = parse_sha256sums_file(sums_path, "SHA256SUMS")
        except ValueError as exc:
            report.fail(str(exc))
        else:
            verified_count = 0
            for rel, expected_hex in sorted(root_sums.items()):
                fpath, _fst, ferr = resolve_no_symlink(usb_dir, rel)
                if ferr is not None:
                    report.fail(f"SHA256SUMS entry `{rel}`: {ferr}")
                    continue
                _sz, actual_hex = sha256_file(fpath)
                if actual_hex != expected_hex:
                    report.fail(
                        f"SHA256SUMS mismatch for `{rel}`: "
                        f"expected {expected_hex}, got {actual_hex}"
                    )
                else:
                    verified_count += 1
            if verified_count == len(root_sums):
                report.ok(f"SHA256SUMS: all {verified_count}/{len(root_sums)} entries verified")

            # Cross-check that every declared manifest payload is also covered by SHA256SUMS.
            for pkey in PAYLOAD_KEYS:
                if pkey in root_kv:
                    prel = root_kv[pkey]
                    if prel not in root_sums:
                        report.fail(f"SHA256SUMS missing manifest `{pkey}` entry `{prel}`")
                    elif root_sums[prel] != sha_kv.get(pkey):
                        report.fail(
                            f"SHA256SUMS digest for `{prel}` disagrees with cmu-boot.toml [sha256].{pkey}"
                        )

            # If rootfs.tar (or boot/rootfs.tar) exists on the stick, require SHA256SUMS coverage
            # and cross-check optional `[sha256].rootfs_tar` from `cmu-boot.toml`.
            found_rootfs_rels = []
            for rf_rel in ("rootfs.tar", "boot/rootfs.tar"):
                rf_probe = os.path.join(usb_dir, rf_rel)
                if os.path.lexists(rf_probe):
                    found_rootfs_rels.append(rf_rel)
                    _rfp, _rfst, rferr = resolve_no_symlink(usb_dir, rf_rel)
                    if rferr is not None:
                        report.fail(f"{rf_rel}: {rferr}")
                        reported_rootfs_errors.add(rf_rel)
                    elif rf_rel not in root_sums:
                        report.fail(f"{rf_rel} is present on stick but missing from root SHA256SUMS")
                    elif "rootfs_tar" in sha_kv and root_sums[rf_rel] != sha_kv["rootfs_tar"]:
                        report.fail(
                            f"cmu-boot.toml [sha256].rootfs_tar ({sha_kv['rootfs_tar']}) "
                            f"disagrees with {rf_rel} in SHA256SUMS ({root_sums[rf_rel]})"
                        )
            if "rootfs_tar" in sha_kv and not found_rootfs_rels:
                report.fail(
                    "cmu-boot.toml declares [sha256].rootfs_tar but neither rootfs.tar nor "
                    "boot/rootfs.tar exists on stick"
                )

    return root_kv, payload_sizes, dtb_full_path, reported_rootfs_errors


def check_bench_flags(report, root_kv, dtb_full_path, allow_bench):
    print("\n[2/6] Bench/telnet cmdline flag guard (cmu-boot.toml + raw DTB)")
    toml_cmdline = root_kv.get("cmdline", "")
    toml_bench_hits = find_forbidden_bench_tokens_in_text(toml_cmdline)
    if toml_bench_hits:
        if allow_bench:
            report.warn(f"--allow-bench: permitting cmu-boot.toml cmdline bench token(s): {toml_bench_hits}")
        else:
            report.fail(
                f"cmu-boot.toml cmdline contains forbidden bench/telnet token(s): "
                f"{toml_bench_hits} (repack without bench flags or pass --allow-bench)"
            )
    else:
        report.ok("cmu-boot.toml cmdline: zero bench/telnet tokens")

    if dtb_full_path is not None:
        with open(dtb_full_path, "rb") as fh:
            dtb_bytes = fh.read()
        try:
            dtb_bootargs = parse_fdt_chosen_bootargs(dtb_bytes)
        except ValueError as exc:
            report.fail(f"DTB ({root_kv['dtb']}): {exc}")
        else:
            dtb_hits = []
            if dtb_bootargs:
                for tok in find_forbidden_bench_tokens_in_text(dtb_bootargs):
                    if tok not in dtb_hits:
                        dtb_hits.append(tok)
            for m in FORBIDDEN_BENCH_RAW_RE.finditer(dtb_bytes):
                tok = m.group(1).decode("ascii", errors="replace")
                if tok not in dtb_hits:
                    dtb_hits.append(tok)
            if dtb_hits:
                if allow_bench:
                    report.warn(
                        f"--allow-bench: permitting raw DTB ({root_kv['dtb']}) bench token(s): {dtb_hits}"
                    )
                else:
                    report.fail(
                        f"raw DTB ({root_kv['dtb']}) contains forbidden bench/telnet token(s): "
                        f"{dtb_hits} (rebuild consumer DTB without --bench or pass --allow-bench)"
                    )
            else:
                report.ok(
                    f"raw DTB ({root_kv['dtb']}): valid FDT, zero bench/telnet tokens in /chosen/bootargs or strings"
                )
    else:
        report.fail("DTB bench-flag audit skipped because DTB payload is missing or failed verification")


def check_static_boot_elfs(report, usb_dir):
    print("\n[3/6] Static stripped ARMv7 musl ELF audit (mzd-carrier / option-a2-ffx00)")
    elf_candidates = ("mzd-carrier", "boot/mzd-carrier", "option-a2-ffx00", "boot/option-a2-ffx00")
    checked_static = 0
    for rel in elf_candidates:
        probe = os.path.join(usb_dir, rel)
        if not os.path.lexists(probe):
            continue
        full, _st, err = resolve_no_symlink(usb_dir, rel)
        if err is not None:
            report.fail(f"{rel}: {err}")
            continue
        verify_static_musl_arm_elf(report, full, rel)
        checked_static += 1
    if checked_static == 0:
        report.ok("No mzd-carrier or option-a2-ffx00 binaries present on stick")


def check_bootstrapper(report, usb_dir):
    print("\n[4/6] Stock USB bootstrapper & Kenatia .up trigger audit")
    has_bootstrap_dir = os.path.lexists(os.path.join(usb_dir, "mzd-bootstrap"))
    has_jci_marker = os.path.lexists(os.path.join(usb_dir, "jci-autoupdate"))
    root_up_files = sorted(name for name in os.listdir(usb_dir) if name.endswith(".up"))
    if not (has_bootstrap_dir or has_jci_marker or root_up_files):
        report.ok("No mzd-bootstrap/ directory present on stick (bootstrapper checks N/A)")
        return

    _bdir, _bst, berr = resolve_no_symlink(usb_dir, "mzd-bootstrap", expect_dir=True)
    if berr is not None:
        report.fail(f"mzd-bootstrap: {berr}")
    else:
        _rpath, rst, rerr = resolve_no_symlink(usb_dir, "mzd-bootstrap/run.sh")
        if rerr is not None:
            report.fail(f"mzd-bootstrap/run.sh: {rerr}")
        elif rst.st_size == 0:
            report.fail("mzd-bootstrap/run.sh is empty (0 bytes)")
        else:
            report.ok(f"mzd-bootstrap/run.sh present ({rst.st_size} B)")

        bsums_path, _bsst, bserr = resolve_no_symlink(usb_dir, "mzd-bootstrap/SHA256SUMS")
        if bserr is not None:
            report.fail(f"mzd-bootstrap/SHA256SUMS: {bserr}")
        else:
            try:
                bsums = parse_sha256sums_file(bsums_path, "mzd-bootstrap/SHA256SUMS")
            except ValueError as exc:
                report.fail(str(exc))
            else:
                for req_script in REQUIRED_BOOTSTRAP_FILES:
                    if req_script not in bsums:
                        report.fail(f"mzd-bootstrap/SHA256SUMS missing required entry `{req_script}`")
                unexpected_bs = sorted(set(bsums.keys()) - set(REQUIRED_BOOTSTRAP_FILES))
                if unexpected_bs:
                    report.fail(
                        f"mzd-bootstrap/SHA256SUMS contains unexpected entry/entries "
                        f"(Stock run.sh rejects unknown entries): {unexpected_bs}"
                    )
                b_ok = 0
                for brel, bhex in sorted(bsums.items()):
                    bfull, _bfst, bferr = resolve_no_symlink(usb_dir, f"mzd-bootstrap/{brel}")
                    if bferr is not None:
                        report.fail(f"mzd-bootstrap/{brel}: {bferr}")
                        continue
                    _bsz, bactual = sha256_file(bfull)
                    if bactual != bhex:
                        report.fail(
                            f"mzd-bootstrap/{brel} SHA-256 mismatch: "
                            f"expected {bhex}, got {bactual}"
                        )
                    else:
                        b_ok += 1
                if (
                    b_ok == len(bsums)
                    and not unexpected_bs
                    and all(r in bsums for r in REQUIRED_BOOTSTRAP_FILES)
                ):
                    report.ok(f"mzd-bootstrap/SHA256SUMS: all {b_ok}/{len(bsums)} entries verified")

    _jpath, jst, jerr = resolve_no_symlink(usb_dir, "jci-autoupdate")
    if jerr is not None:
        report.fail(f"jci-autoupdate: {jerr}")
    elif jst.st_size != 0:
        report.fail(f"jci-autoupdate must be a 0-byte marker file (got {jst.st_size} B)")
    else:
        report.ok("jci-autoupdate 0-byte marker verified")

    _upath, ust, uerr = resolve_no_symlink(usb_dir, V74_UP_TRIGGER)
    if uerr is not None:
        report.fail(f"missing exact 178-char Kenatia .up trigger file ({uerr})")
    elif ust.st_size != 0:
        report.fail(f"Kenatia .up trigger must be 0 bytes (got {ust.st_size} B)")
    else:
        report.ok(f"exact {len(V74_UP_TRIGGER)}-char Kenatia .up trigger verified (0 B)")

    stray_ups = [u for u in root_up_files if u != V74_UP_TRIGGER]
    if stray_ups:
        report.fail(f"unexpected stray *.up file(s) at USB root: {stray_ups}")

    if os.path.lexists(os.path.join(usb_dir, "UNINSTALL_MZD_BOOTSTRAP")):
        report.fail("UNINSTALL_MZD_BOOTSTRAP marker found on consumer OS stick")

    if not os.path.lexists(os.path.join(usb_dir, "mzd-carrier")):
        report.fail("mzd-bootstrap/ is present alongside cmu-boot.toml, but root `mzd-carrier` is missing")


def check_cprxd_and_mesa(
    report,
    usb_dir,
    root_kv,
    reported_rootfs_errors,
    zstd_cmd,
    allow_missing_zstd,
    canonical_vault,
    retired_vault,
):
    print("\n[5/6] cprxd BlueZ-DBus & CarPlay EIR UUID inspection")
    cprxd_checked = 0
    total_skipped_zstd_frames = 0

    for rf_rel in ("rootfs.tar", "boot/rootfs.tar"):
        if os.path.lexists(os.path.join(usb_dir, rf_rel)):
            rf_path, _rfst, rferr = resolve_no_symlink(usb_dir, rf_rel)
            if rferr is None:
                cprxd_checked += inspect_rootfs_tar(
                    report, rf_path, rf_rel, canonical_vault, retired_vault
                )
            elif rf_rel not in reported_rootfs_errors:
                report.fail(f"{rf_rel}: {rferr}")
                reported_rootfs_errors.add(rf_rel)

    ir_rels = []
    if "initramfs" in root_kv:
        ir_rels.append(root_kv["initramfs"])
    if "slot_initramfs" in root_kv and root_kv["slot_initramfs"] not in ir_rels:
        ir_rels.append(root_kv["slot_initramfs"])
    for base_sub in ("", "boot"):
        scan_dir = usb_dir if not base_sub else os.path.join(usb_dir, base_sub)
        if os.path.isdir(scan_dir) and not os.path.islink(scan_dir):
            for name in sorted(os.listdir(scan_dir)):
                if name.startswith("guest-initramfs") and ".cpio" in name:
                    rel = name if not base_sub else f"{base_sub}/{name}"
                    if rel not in ir_rels:
                        ir_rels.append(rel)

    for ir_rel in ir_rels:
        ir_path, _irst, irerr = resolve_no_symlink(usb_dir, ir_rel)
        if irerr is not None:
            report.fail(f"initramfs `{ir_rel}`: {irerr}")
            continue
        checked_n, skipped_n = inspect_initramfs_file(
            report,
            ir_path,
            ir_rel,
            zstd_cmd,
            allow_missing_zstd,
            canonical_vault,
            retired_vault,
            is_slot=ir_rel == root_kv.get("slot_initramfs"),
        )
        cprxd_checked += checked_n
        total_skipped_zstd_frames += skipped_n

    if cprxd_checked == 0:
        if total_skipped_zstd_frames > 0:
            report.warn(
                f"No cprxd binary verified, and {total_skipped_zstd_frames} zstd frame(s) "
                f"were not decompressed (install zstd for full cprxd coverage)"
            )
        else:
            report.ok("No cprxd binary present in rootfs.tar or initramfs archives (non-CarPlay OS; N/A)")


def check_payload_caps(report, usb_dir, payload_sizes):
    print("\n[6/6] Payload size caps & Two-Stage /dev/ffx00 contract")
    for base_sub in ("", "boot"):
        scan_dir = usb_dir if not base_sub else os.path.join(usb_dir, base_sub)
        if os.path.isdir(scan_dir) and not os.path.islink(scan_dir):
            for name in sorted(os.listdir(scan_dir)):
                if name.startswith("mzd-boot-") and ".cpio" in name:
                    rel = name if not base_sub else f"{base_sub}/{name}"
                    report.fail(
                        f"retired legacy mzd-boot initramfs file found on stick: `{rel}` "
                        f"(Two-Stage uses stage1_bin + stage2_overlay)"
                    )

    if "stage1_bin" in payload_sizes and "stage2_overlay" in payload_sizes:
        s1_sz = payload_sizes["stage1_bin"]
        ov_sz = payload_sizes["stage2_overlay"]
        report.ok(
            f"Two-Stage #37/#38 active: Stage 1 ({s1_sz} B <= {MZD1_MAX_BYTES} B in /dev/ffx00) + "
            f"Stage 2 overlay ({ov_sz} B <= {MAX_STAGE2_OVERLAY_BYTES} B on 16 MiB p3)"
        )
    elif "kernel" in payload_sizes and "dtb" in payload_sizes:
        k_plus_dtb = payload_sizes["kernel"] + payload_sizes["dtb"]
        ir_bytes = payload_sizes.get("initramfs", 0)
        cap_ok = True
        if k_plus_dtb > MAX_LIVE_KERNEL_BYTES:
            report.fail(
                f"Live-USB zImage+DTB ({k_plus_dtb} B) exceeds Live-USB carrier ceiling "
                f"({MAX_LIVE_KERNEL_BYTES} B = 16 MiB)"
            )
            cap_ok = False
        if ir_bytes > MAX_LIVE_INITRAMFS_BYTES:
            report.fail(
                f"Live-USB initramfs ({ir_bytes} B) exceeds Live-USB carrier ceiling "
                f"({MAX_LIVE_INITRAMFS_BYTES} B = 64 MiB)"
            )
            cap_ok = False
        if cap_ok:
            report.ok(
                f"Live-USB payload caps verified (zImage+DTB = {k_plus_dtb} B <= 16 MiB, "
                f"initramfs = {ir_bytes} B <= 64 MiB)"
            )
    else:
        report.fail("Payload size check skipped because kernel or dtb payload is missing")


def main():
    usb_dir = sys.argv[1]
    allow_bench = sys.argv[2] == "1"
    allow_missing_zstd = sys.argv[3] == "1"
    canonical_vault = sys.argv[4] if len(sys.argv) > 4 else DEFAULT_CANONICAL_CARPLAY_VAULT
    retired_vault = sys.argv[5] if len(sys.argv) > 5 else DEFAULT_RETIRED_CARPLAY_VAULT
    zstd_cmd = find_zstd_cli()
    report = AuditReport()

    # 0. Root directory must exist, be a real directory, and not a symlink.
    try:
        root_st = os.lstat(usb_dir)
    except OSError as exc:
        report.fail(f"cannot access <USB_DIR> {usb_dir!r}: {exc}")
        sys.exit(1)
    if stat.S_ISLNK(root_st.st_mode):
        report.fail(f"<USB_DIR> must not be a symlink: {usb_dir!r}")
        sys.exit(1)
    if not stat.S_ISDIR(root_st.st_mode):
        report.fail(f"<USB_DIR> is not a directory: {usb_dir!r}")
        sys.exit(1)

    root_kv, payload_sizes, dtb_full_path, reported_rootfs_errors = check_manifest_and_sums(
        report, usb_dir, zstd_cmd, allow_missing_zstd
    )
    check_bench_flags(report, root_kv, dtb_full_path, allow_bench)
    check_static_boot_elfs(report, usb_dir)
    check_bootstrapper(report, usb_dir)
    check_cprxd_and_mesa(
        report,
        usb_dir,
        root_kv,
        reported_rootfs_errors,
        zstd_cmd,
        allow_missing_zstd,
        canonical_vault,
        retired_vault,
    )
    check_payload_caps(report, usb_dir, payload_sizes)

    if report.failures:
        print(
            f"\nRESULT: FAIL ({len(report.failures)} failure(s), "
            f"{len(report.warnings)} warning(s), {len(report.passes)} check(s) passed)",
            file=sys.stderr,
        )
        sys.exit(1)

    print(
        f"\nCore stick checks passed ({len(report.passes)} check(s) passed, "
        f"{len(report.warnings)} warning(s))."
    )
    sys.exit(0)


if __name__ == "__main__":
    main()
