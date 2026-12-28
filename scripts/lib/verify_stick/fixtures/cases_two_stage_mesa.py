# SPDX-License-Identifier: GPL-3.0-or-later
"""Two-Stage (MZD1 + Stage 2 overlay + slot_initramfs) and Mesa shader-cache test fixtures."""

import gzip
import os

from verify_stick.fixtures.builders import (
    attach_two_stage_files,
    build_arm32_elf,
    build_newc_cpio,
    build_synthetic_mzd1,
    encode_lz4_legacy_literal_block,
    write_stick,
)


def generate_two_stage_and_mesa_fixtures(root):
    # 32: Two-Stage (#37 + #38) stage1_bin (MZD1) + stage2_overlay + slot_initramfs fixtures
    good_s1 = build_synthetic_mzd1(2, 0, 0, abi_ver=2)
    bad_s1_abi1 = build_synthetic_mzd1(1, 0, 0, abi_ver=1)
    bad_s1_crc = bytearray(good_s1)
    bad_s1_crc[0x210] ^= 0xFF
    bad_s1_crc = bytes(bad_s1_crc)

    good_s2_static_elf = build_arm32_elf(trailing_payload=b"mzd-boot\x00")
    bad_s2_glibc_elf = build_arm32_elf(
        pt_interp=True, dt_needed=("libc.so.6",), trailing_payload=b"mzd-boot\x00"
    )
    good_s2_ov = gzip.compress(
        build_newc_cpio([
            ("mzd-boot", 0o100755, good_s2_static_elf),
            ("bin/mzd-carrier", 0o100755, good_s2_static_elf),
        ]),
        mtime=0,
    )
    bad_s2_ov_glibc = gzip.compress(
        build_newc_cpio([("mzd-boot", 0o100755, bad_s2_glibc_elf)]),
        mtime=0,
    )
    bad_s2_ov_no_bin = gzip.compress(
        build_newc_cpio([("etc/readme", 0o100644, b"no mzd-boot here\n")]),
        mtime=0,
    )

    good_slot_ir_entries = [
        ("init", 0o100755, b"#!/bin/sh\nexit 0\n"),
        ("etc/mzd/slot-marker", 0o100644, b"ok\n"),
        ("lib/firmware/ti-connectivity/wl1271-nvs.bin", 0o100644, b"NVS_BLOB"),
        ("lib/firmware/ti-connectivity/wl128x-nvs.bin", 0o120777, b"wl1271-nvs.bin"),
        ("lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin", 0o100644, b"WL128X_FW"),
        ("lib/firmware/ti-connectivity/TI128x_INIT.bts", 0o100644, b"BTS_BLOB"),
        ("lib/firmware/ti-connectivity/TIInit_10.6.15.bts", 0o120777, b"TI128x_INIT.bts"),
        ("lib/firmware/vpu_fw_imx6q.bin", 0o100644, b"VPU_FW_BLOB"),
        ("lib/firmware/v4l-coda960-imx6q.bin", 0o120777, b"vpu_fw_imx6q.bin"),
        ("lib/firmware/regulatory.db", 0o100644, b"REGDB_BLOB"),
    ]
    good_slot_ir = gzip.compress(build_newc_cpio(good_slot_ir_entries), mtime=0)

    def slot_ir_without(drop_path):
        return gzip.compress(
            build_newc_cpio([e for e in good_slot_ir_entries if e[0] != drop_path]),
            mtime=0,
        )

    bad_slot_ir_dangling_nvs = gzip.compress(
        build_newc_cpio([
            e for e in good_slot_ir_entries if e[0] != "lib/firmware/ti-connectivity/wl1271-nvs.bin"
        ]),
        mtime=0,
    )

    for slug, s1, s2, slot_ir, kwargs in [
        ("valid-two-stage", good_s1, good_s2_ov, good_slot_ir, {}),
        ("bad-two-stage-mzd1-crc", bad_s1_crc, good_s2_ov, None, {}),
        ("bad-two-stage-mzd1-abi1", bad_s1_abi1, good_s2_ov, None, {}),
        ("bad-two-stage-unpaired", good_s1, good_s2_ov, None, {"omit_stage2_in_toml": True}),
        ("bad-two-stage-glibc-mzd-boot", good_s1, bad_s2_ov_glibc, None, {}),
        ("bad-two-stage-missing-mzd-boot", good_s1, bad_s2_ov_no_bin, None, {}),
        ("bad-two-stage-missing-sums", good_s1, good_s2_ov, None, {"omit_sums_entry": True}),
        ("bad-two-stage-xz-slot-ir", good_s1, good_s2_ov, b"\xfd7zXZ\x00" + b"\x00" * 32, {}),
    ]:
        d = os.path.join(root, slug)
        write_stick(d)
        attach_two_stage_files(d, s1, s2, slot_ir_bytes=slot_ir, **kwargs)

    good_slot_ir_lz4_entries = [
        ("init", 0o100755, good_s2_static_elf),
        ("lib/firmware/imx/sdma/sdma-imx6q.bin", 0o100644, b"SDMA_BLOB"),
        ("lib/firmware/ti-connectivity/wl1271-nvs.bin", 0o100644, b"NVS_BLOB"),
        ("lib/firmware/ti-connectivity/wl128x-nvs.bin", 0o120777, b"wl1271-nvs.bin"),
        ("lib/firmware/ti-connectivity/TI128x_INIT.bts", 0o100644, b"BTS_BLOB"),
        ("lib/firmware/ti-connectivity/TIInit_10.6.15.bts", 0o120777, b"TI128x_INIT.bts"),
        ("lib/firmware/vpu_fw_imx6q.bin", 0o100644, b"VPU_FW_BLOB"),
        ("lib/firmware/v4l-coda960-imx6q.bin", 0o120777, b"vpu_fw_imx6q.bin"),
        ("lib/firmware/regulatory.db", 0o100644, b"REGDB_BLOB"),
    ]
    good_slot_ir_lz4 = encode_lz4_legacy_literal_block(build_newc_cpio(good_slot_ir_lz4_entries))
    bad_slot_ir_lz4_glibc_init = encode_lz4_legacy_literal_block(
        build_newc_cpio([
            ("init", 0o100755, bad_s2_glibc_elf) if e[0] == "init" else e
            for e in good_slot_ir_lz4_entries
        ])
    )
    bad_slot_ir_lz4_no_bts = encode_lz4_legacy_literal_block(
        build_newc_cpio([
            e
            for e in good_slot_ir_lz4_entries
            if e[0] != "lib/firmware/ti-connectivity/TIInit_10.6.15.bts"
        ])
    )
    bad_slot_ir_lz4_empty_init = encode_lz4_legacy_literal_block(
        build_newc_cpio([
            ("init", 0o100755, b"") if e[0] == "init" else e for e in good_slot_ir_lz4_entries
        ])
    )
    bad_slot_ir_lz4_missing_init = encode_lz4_legacy_literal_block(
        build_newc_cpio([e for e in good_slot_ir_lz4_entries if e[0] != "init"])
    )

    for slug, ir_bytes in [
        ("valid-two-stage-lz4-static-init", good_slot_ir_lz4),
        ("bad-two-stage-lz4-glibc-init", bad_slot_ir_lz4_glibc_init),
        ("bad-two-stage-lz4-no-bts", bad_slot_ir_lz4_no_bts),
        ("bad-two-stage-lz4-empty-init", bad_slot_ir_lz4_empty_init),
        ("bad-two-stage-lz4-missing-init", bad_slot_ir_lz4_missing_init),
        ("bad-two-stage-slot-no-wl-nvs", slot_ir_without("lib/firmware/ti-connectivity/wl128x-nvs.bin")),
        ("bad-two-stage-slot-no-bts", slot_ir_without("lib/firmware/ti-connectivity/TIInit_10.6.15.bts")),
        ("bad-two-stage-slot-no-vpu", slot_ir_without("lib/firmware/v4l-coda960-imx6q.bin")),
        ("bad-two-stage-slot-no-regdb", slot_ir_without("lib/firmware/regulatory.db")),
        ("bad-two-stage-slot-dangling-nvs", bad_slot_ir_dangling_nvs),
    ]:
        d = os.path.join(root, slug)
        write_stick(d)
        attach_two_stage_files(d, good_s1, good_s2_ov, slot_ir_bytes=ir_bytes)

    # 33: Fail-loud Mesa shader-cache contract fixtures (etnaviv_dri.so / libgallium-*.so)
    good_mesa24_prof = (
        b"profile=bookworm\n"
        b"mesa_ver=24.0.9\n"
        b"layout=dri-megadriver\n"
        b"opengl=false\n"
        b"xmlconfig=disabled\n"
        b"shader_cache=enabled\n"
    )
    good_mesa25_prof = (
        b"profile=trixie\n"
        b"mesa_ver=25.0.0\n"
        b"layout=direct-gallium\n"
        b"shader_cache=enabled\n"
    )
    bad_mesa_disabled_prof = (
        b"profile=bookworm\n"
        b"mesa_ver=24.0.9\n"
        b"shader_cache=disabled\n"
    )
    bad_mesa22_prof = (
        b"profile=bookworm\n"
        b"mesa_ver=22.3.6\n"
        b"shader_cache=enabled\n"
    )
    etna_so = "usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so"
    gallium_so = "usr/lib/arm-linux-gnueabihf/libgallium-25.0.0.so"

    write_stick(
        os.path.join(root, "valid-mesa24-shader-cache"),
        extra_tar_entries=[
            (etna_so, b"FAKE_ETNAVIV_SO"),
            ("usr/share/mzd/mesa-profile.txt", good_mesa24_prof),
        ],
        extra_ir_entries=[
            (etna_so, 0o100755, b"FAKE_ETNAVIV_SO"),
            ("usr/share/mzd/mesa-profile.txt", 0o100644, good_mesa24_prof),
        ],
    )
    write_stick(
        os.path.join(root, "valid-mesa25-gallium-shader-cache"),
        extra_tar_entries=[
            (gallium_so, b"FAKE_GALLIUM_SO"),
            ("usr/share/greenlight/mesa-profile.txt", good_mesa25_prof),
        ],
        extra_ir_entries=[
            (gallium_so, 0o100755, b"FAKE_GALLIUM_SO"),
            ("usr/share/greenlight/mesa-profile.txt", 0o100644, good_mesa25_prof),
        ],
    )
    write_stick(
        os.path.join(root, "bad-mesa-missing-profile-tar"),
        extra_tar_entries=[(etna_so, b"FAKE_ETNAVIV_SO")],
    )
    write_stick(
        os.path.join(root, "bad-mesa-missing-profile-ir"),
        extra_ir_entries=[(etna_so, 0o100755, b"FAKE_ETNAVIV_SO")],
    )
    write_stick(
        os.path.join(root, "bad-mesa-disabled-cache"),
        extra_tar_entries=[
            (etna_so, b"FAKE_ETNAVIV_SO"),
            ("usr/share/mzd/mesa-profile.txt", bad_mesa_disabled_prof),
        ],
    )
    write_stick(
        os.path.join(root, "bad-mesa-stale-22-3-6"),
        extra_tar_entries=[
            (etna_so, b"FAKE_ETNAVIV_SO"),
            ("usr/share/mzd/mesa-profile.txt", bad_mesa22_prof),
        ],
    )
    write_stick(
        os.path.join(root, "bad-mesa-symlink-profile"),
        extra_tar_entries=[
            (etna_so, b"FAKE_ETNAVIV_SO"),
            ("etc/fake-mesa.txt", good_mesa24_prof),
        ],
        extra_tar_symlinks=[
            ("usr/share/mzd/mesa-profile.txt", "../../etc/fake-mesa.txt"),
        ],
    )
