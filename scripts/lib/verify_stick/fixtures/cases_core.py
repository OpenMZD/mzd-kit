# SPDX-License-Identifier: GPL-3.0-or-later
"""Core consumer-stick, CarPlay, static-ELF, bootstrapper, zstd, and manifest test fixtures."""

import gzip
import os
import shutil
import subprocess

from verify_stick.fixtures.builders import (
    EIR_UUID,
    STAGE_MARKER,
    V74_UP_TRIGGER,
    build_arm32_elf,
    build_newc_cpio,
    build_raw_zstd_frame,
    rewrite_toml_and_sums,
    sha256_bytes,
    write_stick,
)


def _update_initramfs_entry(stick_dir, old_rel, new_rel, new_bytes):
    new_sha = sha256_bytes(new_bytes)
    toml_p = os.path.join(stick_dir, "cmu-boot.toml")
    in_sha = False
    fixed_toml = []
    with open(toml_p, "r", encoding="utf-8") as fh:
        for ln in fh.read().splitlines():
            if ln.strip() == "[sha256]":
                in_sha = True
            elif ln.strip().startswith("["):
                in_sha = False
            if not in_sha and old_rel != new_rel and ln.startswith("initramfs = "):
                fixed_toml.append(f'initramfs = "{new_rel}"')
            elif in_sha and ln.startswith("initramfs = "):
                fixed_toml.append(f'initramfs = "{new_sha}"')
            else:
                fixed_toml.append(ln)
    new_toml = ("\n".join(fixed_toml) + "\n").encode("utf-8")
    with open(toml_p, "wb") as fh:
        fh.write(new_toml)
    sums_p = os.path.join(stick_dir, "SHA256SUMS")
    with open(sums_p, "r", encoding="utf-8") as fh:
        slines = fh.read().splitlines()
    fixed_sums = []
    for ln in slines:
        if ln.endswith(f"  {old_rel}"):
            fixed_sums.append(f"{new_sha}  {new_rel}")
        elif ln.endswith("  cmu-boot.toml"):
            fixed_sums.append(f"{sha256_bytes(new_toml)}  cmu-boot.toml")
        else:
            fixed_sums.append(ln)
    with open(sums_p, "w", encoding="utf-8") as fh:
        fh.write("\n".join(fixed_sums) + "\n")


def _write_synth_zstd_stick(dst, overlay_entries):
    write_stick(
        dst,
        include_bootstrap=False,
        carrier_elf=None,
        option_a2_elf=None,
        omit_rootfs_tar=True,
        omit_cprxd=True,
    )
    inner = build_newc_cpio([("init", 0o100755, b"#!/bin/sh\n")])
    zframe = build_raw_zstd_frame(inner)
    pad = (4 - (len(zframe) % 4)) % 4
    ir_bytes = (
        zframe + (b"\x00" * pad) + build_newc_cpio(overlay_entries) if overlay_entries else zframe
    )
    old_ir = os.path.join(dst, "boot", "guest-initramfs.cpio.gz")
    if os.path.exists(old_ir):
        os.remove(old_ir)
    new_rel = "boot/guest-initramfs.cpio.zst"
    with open(os.path.join(dst, new_rel), "wb") as fh:
        fh.write(ir_bytes)
    _update_initramfs_entry(dst, "boot/guest-initramfs.cpio.gz", new_rel, ir_bytes)


def generate_core_fixtures(root, repo_dir):
    # 1. Baseline valid consumer stick
    write_stick(os.path.join(root, "valid-consumer"))

    # 2. Valid non-CarPlay 3rd-party OS stick (no cprxd, no bootstrapper)
    write_stick(
        os.path.join(root, "valid-non-carplay"),
        include_bootstrap=False,
        carrier_elf=None,
        option_a2_elf=None,
        omit_cprxd=True,
    )

    # 3..5. Bench/telnet flag leaks in DTB & cmu-boot.toml
    write_stick(
        os.path.join(root, "bad-dtb-bench"),
        dtb_bootargs="console=ttymxc1,115200 mzd.bench=1 rootwait",
    )
    write_stick(
        os.path.join(root, "bad-toml-bench"),
        toml_cmdline="greenlight.direct_ibc=1 mzd.bench=1",
    )
    write_stick(
        os.path.join(root, "bad-dtb-telnet"),
        dtb_bootargs="console=ttymxc1,115200 greenlight.telnet=1",
    )

    # 6..9. Lobotomized cprxd binaries in rootfs.tar and guest-initramfs
    bad_cprxd_no_uuid = build_arm32_elf(
        pt_interp=True,
        dt_needed=("libdbus-1.so.3", "libc.so.6"),
        trailing_payload=b"\x00" + STAGE_MARKER + b"\x00",
    )
    write_stick(os.path.join(root, "bad-cprxd-no-uuid"), cprxd_tar=bad_cprxd_no_uuid)

    bad_cprxd_no_stage = build_arm32_elf(
        pt_interp=True,
        dt_needed=("libdbus-1.so.3", "libc.so.6"),
        trailing_payload=b"\x00" + EIR_UUID + b"\x00",
    )
    write_stick(os.path.join(root, "bad-cprxd-no-stage"), cprxd_tar=bad_cprxd_no_stage)

    bad_cprxd_no_dbus = build_arm32_elf(
        pt_interp=True,
        dt_needed=("libc.so.6",),
        trailing_payload=b"\x00libdbus-1.so.3\x00" + EIR_UUID + b"\x00" + STAGE_MARKER + b"\x00",
    )
    write_stick(os.path.join(root, "bad-cprxd-no-dbus"), cprxd_tar=bad_cprxd_no_dbus)
    write_stick(os.path.join(root, "bad-cprxd-initramfs"), cprxd_ir=bad_cprxd_no_uuid)

    # 10..14. Unstripped / dynamic / __atomic_*_8 static boot ELF violations
    unstripped_symtab = build_arm32_elf(
        extra_sections=[(".symtab", 2, b"\x00" * 16)],
        trailing_payload=b"mzd-a2\x00",
    )
    write_stick(os.path.join(root, "bad-a2-symtab"), option_a2_elf=unstripped_symtab)

    unstripped_debug = build_arm32_elf(
        extra_sections=[(".debug_info", 1, b"\x00" * 16)],
        trailing_payload=b"mzd-a2\x00",
    )
    write_stick(os.path.join(root, "bad-a2-debug"), option_a2_elf=unstripped_debug)

    dyn_carrier_interp = build_arm32_elf(pt_interp=True, trailing_payload=b"carrier\x00")
    write_stick(os.path.join(root, "bad-carrier-interp"), carrier_elf=dyn_carrier_interp)

    dyn_carrier_needed = build_arm32_elf(dt_needed=("libc.so.6",), trailing_payload=b"carrier\x00")
    write_stick(os.path.join(root, "bad-carrier-needed"), carrier_elf=dyn_carrier_needed)

    atomic8_a2 = build_arm32_elf(trailing_payload=b"\x00__atomic_load_8\x00")
    write_stick(os.path.join(root, "bad-a2-atomic8"), option_a2_elf=atomic8_a2)

    # 15..17. SHA256SUMS mismatch, missing rootfs.tar digest, symlinked boot/zImage
    bad_sums = os.path.join(root, "bad-sha256sums")
    write_stick(bad_sums)
    with open(os.path.join(bad_sums, "SHA256SUMS"), "r", encoding="utf-8") as fh:
        lines = fh.read().splitlines()
    tampered = [
        ("0" * 64 + "  rootfs.tar") if ln.endswith("  rootfs.tar") else ln for ln in lines
    ]
    with open(os.path.join(bad_sums, "SHA256SUMS"), "w", encoding="utf-8") as fh:
        fh.write("\n".join(tampered) + "\n")

    missing_rf_sum = os.path.join(root, "bad-missing-rootfs-sum")
    write_stick(missing_rf_sum)
    with open(os.path.join(missing_rf_sum, "SHA256SUMS"), "r", encoding="utf-8") as fh:
        kept = [ln for ln in fh.read().splitlines() if not ln.endswith("  rootfs.tar")]
    with open(os.path.join(missing_rf_sum, "SHA256SUMS"), "w", encoding="utf-8") as fh:
        fh.write("\n".join(kept) + "\n")

    bad_sym = os.path.join(root, "bad-symlink")
    write_stick(bad_sym)
    os.remove(os.path.join(bad_sym, "boot", "zImage"))
    os.symlink("/etc/hosts", os.path.join(bad_sym, "boot", "zImage"))

    # 18..21. Bootstrapper / Kenatia .up / UNINSTALL_MZD_BOOTSTRAP checks
    bad_no_up = os.path.join(root, "bad-missing-up")
    write_stick(bad_no_up)
    os.remove(os.path.join(bad_no_up, V74_UP_TRIGGER))

    bad_stray_up = os.path.join(root, "bad-stray-up")
    write_stick(bad_stray_up)
    with open(os.path.join(bad_stray_up, "extra.up"), "wb"):
        pass

    bad_bs_sha = os.path.join(root, "bad-bootstrap-sha")
    write_stick(bad_bs_sha)
    with open(os.path.join(bad_bs_sha, "mzd-bootstrap", "mzd-oem-prompt.sh"), "ab") as fh:
        fh.write(b"# tampered\n")

    bad_uninst_marker = os.path.join(root, "bad-uninstall-marker")
    write_stick(bad_uninst_marker)
    with open(os.path.join(bad_uninst_marker, "UNINSTALL_MZD_BOOTSTRAP"), "wb"):
        pass

    # 22..23. Retired legacy mzd_boot_initramfs key and stray file
    bad_retired_key = os.path.join(root, "bad-retired-mzd-boot-ir-key")
    write_stick(bad_retired_key)
    rewrite_toml_and_sums(
        bad_retired_key,
        lambda t: t.replace(
            'initramfs = "boot/guest-initramfs.cpio.gz"\n',
            'initramfs = "boot/guest-initramfs.cpio.gz"\nmzd_boot_initramfs = "boot/mzd-boot-initramfs.cpio.gz"\n',
            1,
        ),
    )

    bad_stray_mb_ir = os.path.join(root, "bad-stray-mzd-boot-ir-file")
    write_stick(bad_stray_mb_ir)
    with open(os.path.join(bad_stray_mb_ir, "boot", "mzd-boot-initramfs.cpio.zst"), "wb") as fh:
        fh.write(b"stale-8mb-legacy-initramfs")

    # 24-synth: RFC 8878 raw zstd fixtures
    _write_synth_zstd_stick(os.path.join(root, "synth-zstd-only"), [])
    _write_synth_zstd_stick(
        os.path.join(root, "synth-zstd-bad-overlay"),
        [("usr/bin/cprxd", 0o100755, bad_cprxd_no_uuid)],
    )

    # 28: Truncated gzip member
    bad_trunc_gz = os.path.join(root, "bad-trunc-gzip")
    write_stick(bad_trunc_gz, omit_rootfs_tar=True, omit_cprxd=True)
    trunc_cpio = build_newc_cpio([("init", 0o100755, b"#!/bin/sh\n")])
    trunc_gz = gzip.compress(trunc_cpio)[:-4]
    with open(os.path.join(bad_trunc_gz, "boot", "guest-initramfs.cpio.gz"), "wb") as fh:
        fh.write(trunc_gz)
    _update_initramfs_entry(
        bad_trunc_gz, "boot/guest-initramfs.cpio.gz", "boot/guest-initramfs.cpio.gz", trunc_gz
    )

    # 29: Symlinked rootfs.tar when SHA256SUMS is missing
    bad_sym_rf_nosums = os.path.join(root, "bad-symlink-rootfs-nosums")
    write_stick(bad_sym_rf_nosums)
    os.remove(os.path.join(bad_sym_rf_nosums, "SHA256SUMS"))
    os.remove(os.path.join(bad_sym_rf_nosums, "rootfs.tar"))
    os.symlink("/etc/hosts", os.path.join(bad_sym_rf_nosums, "rootfs.tar"))

    # 30: cprxd.sh service hook vault + CPRX_NAME + fail-loudly fixtures
    real_cprxd_hook_path = os.path.join(
        repo_dir, "bsp", "mazda-gen1", "layers", "cprxd", "etc", "mzd", "services.d", "cprxd.sh"
    )
    with open(real_cprxd_hook_path, "rb") as fh:
        real_cprxd_hook_bytes = fh.read()

    write_stick(
        os.path.join(root, "valid-with-cprxd-hook"),
        cprxd_hook_tar=real_cprxd_hook_bytes,
        cprxd_hook_ir=real_cprxd_hook_bytes,
    )

    stale_unpersisted_hook = (
        b"#!/bin/sh\n"
        b"mkdir -p /run/cprxd /var/lib/mzd/cprxd\n"
        b"STATE_DIR=/var/lib/mzd/cprxd\n"
        b'export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"\n'
        b'export CPRX_NAME="Mazda Greenlight"\n'
    )
    write_stick(
        os.path.join(root, "bad-cprxd-hook-unpersisted-tar"),
        cprxd_hook_tar=stale_unpersisted_hook,
        cprxd_hook_ir=real_cprxd_hook_bytes,
    )
    write_stick(
        os.path.join(root, "bad-cprxd-hook-unpersisted-ir"),
        cprxd_hook_tar=real_cprxd_hook_bytes,
        cprxd_hook_ir=stale_unpersisted_hook,
    )

    no_name_hook = (
        b"#!/bin/sh\n"
        b"STATE_DIR=/var/lib/greenlight/carplay\n"
        b'export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"\n'
    )
    write_stick(
        os.path.join(root, "bad-cprxd-hook-no-name"),
        cprxd_hook_tar=no_name_hook,
        cprxd_hook_ir=real_cprxd_hook_bytes,
    )

    silent_exit0_hook = (
        b"#!/bin/sh\n"
        b"if [ -x /usr/bin/cprxd ]; then CPRXD_BIN=/usr/bin/cprxd\n"
        b"else\n"
        b"    exit 0\n"
        b"fi\n"
        b"STATE_DIR=/var/lib/greenlight/carplay\n"
        b'export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"\n'
        b'export CPRX_NAME="Mazda Greenlight"\n'
    )
    write_stick(
        os.path.join(root, "bad-cprxd-hook-silent-exit0"),
        cprxd_hook_tar=silent_exit0_hook,
        cprxd_hook_ir=real_cprxd_hook_bytes,
    )

    # 31: mzd-pack identity fields (`id` + `[sha256].rootfs_tar`)
    valid_id_stick = os.path.join(root, "valid-with-id-and-rootfs-sha")
    write_stick(valid_id_stick)
    with open(os.path.join(valid_id_stick, "rootfs.tar"), "rb") as fh:
        rf_actual_sha = sha256_bytes(fh.read())
    rewrite_toml_and_sums(
        valid_id_stick,
        lambda t: t.replace("schema = 1\n", 'schema = 1\nid = "greenlight"\n', 1).replace(
            "[safety]\n",
            f'rootfs_tar = "{rf_actual_sha}"\n\n[safety]\n',
            1,
        ),
    )

    bad_id_stick = os.path.join(root, "bad-manifest-id")
    write_stick(bad_id_stick)
    rewrite_toml_and_sums(
        bad_id_stick,
        lambda t: t.replace("schema = 1\n", 'schema = 1\nid = "Bad ID"\n', 1),
    )

    bad_rf_sha_stick = os.path.join(root, "bad-manifest-rootfs-sha")
    write_stick(bad_rf_sha_stick)
    rewrite_toml_and_sums(
        bad_rf_sha_stick,
        lambda t: t.replace("schema = 1\n", 'schema = 1\nid = "greenlight"\n', 1).replace(
            "[safety]\n",
            f'rootfs_tar = "{"0" * 64}"\n\n[safety]\n',
            1,
        ),
    )

    dup_rf_sha_stick = os.path.join(root, "bad-manifest-dup-rootfs-sha")
    write_stick(dup_rf_sha_stick)
    rewrite_toml_and_sums(
        dup_rf_sha_stick,
        lambda t: t.replace(
            "[safety]\n",
            f'rootfs_tar = "{rf_actual_sha}"\nrootfs_tar_sha256 = "{rf_actual_sha}"\n\n[safety]\n',
            1,
        ),
    )

    # 24-cli: Optional zstd CLI multi-member concatenated initramfs
    zbin = shutil.which("zstd")
    if zbin is not None:
        write_stick(os.path.join(root, "valid-zstd-concat"), ir_use_zstd_concat=True)
        write_stick(
            os.path.join(root, "bad-zstd-concat-cprxd"),
            ir_use_zstd_concat=True,
            cprxd_ir=bad_cprxd_no_uuid,
        )
        bad_zstd_inner = os.path.join(root, "bad-zstd-inner-cprxd")
        write_stick(bad_zstd_inner, ir_use_zstd_concat=True, omit_rootfs_tar=True)
        inner_cpio = build_newc_cpio([("usr/bin/cprxd", 0o100755, bad_cprxd_no_dbus)])
        zframe = subprocess.run(
            [zbin, "-q", "-c"], input=inner_cpio, capture_output=True, check=True
        ).stdout
        ir_path = os.path.join(bad_zstd_inner, "boot", "guest-initramfs.cpio.zst")
        with open(ir_path, "wb") as fh:
            fh.write(zframe)
        _update_initramfs_entry(
            bad_zstd_inner,
            "boot/guest-initramfs.cpio.zst",
            "boot/guest-initramfs.cpio.zst",
            zframe,
        )

    # 34: Optional OS-sourced boot/install-tips.txt listed in root SHA256SUMS
    valid_tips = os.path.join(root, "valid-install-tips")
    shutil.copytree(os.path.join(root, "valid-consumer"), valid_tips)
    tips_bytes = (
        b"Dual-boot anytime: hold Back at boot, or switch in Settings.\n"
        b"Restore to stock removes everything like it was never there.\n"
    )
    with open(os.path.join(valid_tips, "boot", "install-tips.txt"), "wb") as fh:
        fh.write(tips_bytes)
    with open(os.path.join(valid_tips, "SHA256SUMS"), "ab") as fh:
        fh.write(f"{sha256_bytes(tips_bytes)}  boot/install-tips.txt\n".encode("ascii"))

    bad_tips = os.path.join(root, "bad-tampered-install-tips")
    shutil.copytree(valid_tips, bad_tips)
    with open(os.path.join(bad_tips, "boot", "install-tips.txt"), "wb") as fh:
        fh.write(b"Tampered tip content.\n")
