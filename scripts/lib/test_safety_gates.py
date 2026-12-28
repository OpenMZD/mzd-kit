#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline regression tests for scripts/lib/safety_gates/* and fail-closed loader."""

from __future__ import annotations

import gzip
import os
import shutil
import subprocess
import sys
import tempfile
import unittest

LIB_DIR = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.abspath(os.path.join(LIB_DIR, "..", ".."))
if LIB_DIR not in sys.path:
    sys.path.insert(0, LIB_DIR)

from safety_gates import cargo_lock, pid1_audit, seam_contract, zimage_initrd  # noqa: E402


def write_text(path: str, content: str) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        fh.write(content)


def make_cpio_trailer() -> bytes:
    return b"070701" + b"0" * 104 + b"TRAILER!!!\x00" + b"\x00" * 64


class Pid1AuditTests(unittest.TestCase):
    def test_lifetime_bypass_case_a_catches_prod_mtd(self) -> None:
        src = (
            "#[cfg(test)]\n"
            "fn helper<'a>() { let x: &'a str = \"ok\" }\n"
            "fn prod_erases_spi_nor() {\n"
            "    let _ = \"/dev/mtd0\";\n"
            "}\n"
        )
        with tempfile.TemporaryDirectory() as td:
            write_text(os.path.join(td, "mod.rs"), src)
            rc, lines = pid1_audit.audit_pid1_helper(td)
            self.assertEqual(rc, 1)
            self.assertTrue(any("mod.rs:4:" in ln and "/dev/mtd0" in ln for ln in lines), lines)

    def test_lifetime_bypass_case_b_catches_prod_mtd_after_test_close(self) -> None:
        src = (
            "#[cfg(test)]\n"
            "fn helper() {\n"
            "    let a: &'static str = \"a\"; } fn prod_erases_spi_nor<'a>() {\n"
            "    let _ = \"/dev/mtd0\";\n"
            "}\n"
        )
        with tempfile.TemporaryDirectory() as td:
            write_text(os.path.join(td, "mod.rs"), src)
            rc, lines = pid1_audit.audit_pid1_helper(td)
            self.assertEqual(rc, 1)
            self.assertTrue(any("mod.rs:4:" in ln and "/dev/mtd0" in ln for ln in lines), lines)

    def test_char_literals_and_test_only_paths_do_not_false_positive_or_bypass(self) -> None:
        src = (
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    fn t() {\n"
            "        let _ = ('}', '{', '\\'', '\\x7d', '\\u{7d}');\n"
            "        let _ = \"/dev/spidev0.0\";\n"
            "    }\n"
            "}\n"
            "pub fn vip_only() -> &'static str { \"/dev/spidev1.0\" }\n"
        )
        with tempfile.TemporaryDirectory() as td:
            write_text(os.path.join(td, "vip.rs"), src)
            rc, lines = pid1_audit.audit_pid1_helper(td)
            self.assertEqual((rc, lines), (0, ["OK:1"]))

    def test_prod_spidev0_detected_and_empty_dir_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            rc_empty, lines_empty = pid1_audit.audit_pid1_helper(td)
            self.assertEqual((rc_empty, lines_empty), (1, ["MISSING_FILES"]))
            write_text(os.path.join(td, "bad.rs"), 'pub fn f() { let _ = "/dev/spidev0.0"; }\n')
            rc_bad, lines_bad = pid1_audit.audit_pid1_helper(td)
            self.assertEqual(rc_bad, 1)
            self.assertTrue(any("bad.rs:1:" in ln for ln in lines_bad), lines_bad)


class CargoLockAuditTests(unittest.TestCase):
    def _minimal_lock(self, extra_boot_dep: str = "", extra_l1_dep: str = "") -> str:
        blocks = [
            '[[package]]\nname = "mzd-boot-layout"\ndependencies = [%s]\n' % extra_boot_dep,
            '[[package]]\nname = "mzd-boot-kexec"\ndependencies = ["mzd-boot-layout"]\n',
            '[[package]]\nname = "mzd-boot-menu"\ndependencies = ["mzd-boot-layout"]\n',
            '[[package]]\nname = "mzd-boot-cli"\ndependencies = ["mzd-boot-layout", "mzd-boot-kexec", "mzd-boot-menu"]\n',
            '[[package]]\nname = "mzd-carrier"\ndependencies = ["mzd-boot-layout"]\n',
            '[[package]]\nname = "mzd-option-a2-ffx00"\ndependencies = ["mzd-boot-layout"]\n',
            '[[package]]\nname = "mzd-protocol"\ndependencies = [%s]\n' % extra_l1_dep,
            '[[package]]\nname = "mzdd-core"\ndependencies = ["mzd-protocol"]\n',
            '[[package]]\nname = "mzd-hal-mazda-gen1"\ndependencies = ["mzd-protocol"]\n',
            '[[package]]\nname = "mzdd"\ndependencies = ["mzdd-core", "mzd-hal-mazda-gen1"]\n',
            '[[package]]\nname = "mzdctl"\ndependencies = ["mzd-protocol"]\n',
            '[[package]]\nname = "helper-dep"\ndependencies = ["serde_json"]\n',
            '[[package]]\nname = "serde_json"\n',
        ]
        return "\n".join(blocks)

    def test_clean_boot_and_layer1_closures_pass(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            lock = os.path.join(td, "Cargo.lock")
            write_text(lock, self._minimal_lock())
            self.assertEqual(cargo_lock.audit_boot_closure(lock), (0, "OK:6"))
            self.assertEqual(cargo_lock.audit_layer1_zero_serde(lock), (0, "OK:5"))

    def test_transitive_bans_caught_for_boot_and_layer1(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            lock_boot = os.path.join(td, "boot.lock")
            write_text(lock_boot, self._minimal_lock(extra_boot_dep='"helper-dep"'))
            rc, msg = cargo_lock.audit_boot_closure(lock_boot)
            self.assertEqual(rc, 1)
            self.assertIn("banned(serde_json)", msg)
            self.assertIn("external_deps(helper-dep,serde_json)", msg)

            lock_l1 = os.path.join(td, "l1.lock")
            write_text(lock_l1, self._minimal_lock(extra_l1_dep='"helper-dep"'))
            rc2, msg2 = cargo_lock.audit_layer1_zero_serde(lock_l1)
            self.assertEqual(rc2, 1)
            self.assertIn("mzd-protocol:serde_json", msg2)
            self.assertIn("mzdd:serde_json", msg2)

    def test_missing_crate_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            lock = os.path.join(td, "empty.lock")
            write_text(lock, '[[package]]\nname = "other"\n')
            rc, msg = cargo_lock.audit_layer1_zero_serde(lock)
            self.assertEqual(rc, 1)
            self.assertIn("mzd-protocol:missing_from_cargo_lock", msg)


class SeamContractTests(unittest.TestCase):
    def test_parse_exported_cprx_handles_posix_forms_and_ignores_locals(self) -> None:
        script = (
            "# export CPRX_COMMENTED=1\n"
            'CPRX_ROOT="/mnt/root"\n'
            'STATE_DIR="${CPRX_ROOT}/var/lib/greenlight/carplay"\n'
            "export CPRX_INLINE=1\n"
            "CPRX_TWO_STEP=2; export CPRX_TWO_STEP\n"
            "export -p CPRX_BARE\n"
            "export A=$(echo 1) CPRX_MULTI=3\n"
            "if true; then\n"
            "  CPRX_PREFIX=1 exec /usr/bin/cprxd\n"
            "fi\n"
            "(export CPRX_SUBSHELL=1)\n"
            'echo "export CPRX_QUOTED=1"\n'
        )
        found = seam_contract.parse_exported_cprx(script)
        self.assertEqual(
            found,
            {"CPRX_INLINE", "CPRX_TWO_STEP", "CPRX_BARE", "CPRX_MULTI", "CPRX_PREFIX", "CPRX_SUBSHELL"},
        )

    def test_real_repo_seam_contract_passes_and_missing_root_fails(self) -> None:
        rc, lines = seam_contract.audit_seam_contract(REPO_ROOT)
        self.assertEqual(rc, 0, lines)
        self.assertEqual(len(lines), 1)
        self.assertTrue(lines[0].startswith("SEAM_OK:"), lines)

        with tempfile.TemporaryDirectory() as td:
            rc_bad, lines_bad = seam_contract.audit_seam_contract(td)
            self.assertEqual(rc_bad, 1)
            self.assertTrue(any(ln.startswith("SEAM_ERR:") for ln in lines_bad), lines_bad)


class ZimageInitrdTests(unittest.TestCase):
    def test_single_vs_double_compressed_zimage(self) -> None:
        cpio = make_cpio_trailer()
        with tempfile.TemporaryDirectory() as td:
            good_z = os.path.join(td, "good.zimg")
            with open(good_z, "wb") as fh:
                fh.write(b"\x00" * 32 + gzip.compress(b"KERNEL" * 20 + cpio))
            rc, msg = zimage_initrd.audit_zimage(good_z)
            self.assertEqual(rc, 0, msg)
            self.assertTrue(msg.startswith("OK:piggy=gzip@32,") and "raw_cpio=True" in msg, msg)

            bad_z = os.path.join(td, "bad.zimg")
            with open(bad_z, "wb") as fh:
                fh.write(b"\x00" * 16 + gzip.compress(b"KERNEL" * 20 + gzip.compress(cpio)))
            rc2, msg2 = zimage_initrd.audit_zimage(bad_z)
            self.assertEqual(rc2, 2, msg2)
            self.assertTrue(msg2.startswith("DOUBLE_COMPRESSED:piggy=gzip@16,nested_initramfs=gzip@"), msg2)

    def test_initrd_validation_and_split_toob_cap(self) -> None:
        cpio = make_cpio_trailer()
        with tempfile.TemporaryDirectory() as td:
            good_ird = os.path.join(td, "good.cpio.gz")
            with open(good_ird, "wb") as fh:
                fh.write(gzip.compress(cpio))
            rc, msg = zimage_initrd.audit_initrd(good_ird)
            self.assertEqual(rc, 0, msg)
            self.assertTrue(msg.startswith("OK:initrd=gzip,"), msg)

            bad_ird = os.path.join(td, "bad.cpio.gz")
            with open(bad_ird, "wb") as fh:
                fh.write(gzip.compress(b"NOT_CPIO" * 32))
            self.assertEqual(zimage_initrd.audit_initrd(bad_ird), (2, "ERR:initrd_payload_not_newc_cpio"))

            oversized_z = os.path.join(td, "oversized.zimg")
            with open(oversized_z, "wb") as fh:
                fh.truncate(zimage_initrd.SPLIT_TOOB_SAFE_IBC_CAP + 1)
            rc_cap, msg_cap = zimage_initrd.audit_initrd(good_ird, oversized_z)
            self.assertEqual(rc_cap, 3, msg_cap)
            self.assertTrue(msg_cap.startswith("ERR:split_toob_exceeds_safe_ibc_cap("), msg_cap)

    @unittest.skipUnless(shutil.which("zstd"), "zstd CLI not installed")
    def test_zstd_initrd_valid_and_misaligned_trailer(self) -> None:
        cpio = make_cpio_trailer()
        zstd_frame = subprocess.run(["zstd", "-c"], input=cpio, capture_output=True, check=True).stdout
        with tempfile.TemporaryDirectory() as td:
            pad = (-len(zstd_frame)) & 3
            good_zst = os.path.join(td, "good.cpio.zst")
            with open(good_zst, "wb") as fh:
                fh.write(zstd_frame + (b"\x00" * pad) + cpio)
            rc, msg = zimage_initrd.audit_initrd(good_zst)
            self.assertEqual(rc, 0, msg)
            self.assertTrue(msg.startswith("OK:initrd=zstd+raw_cpio,"), msg)

            bad_zst = os.path.join(td, "bad.cpio.zst")
            with open(bad_zst, "wb") as fh:
                fh.write(zstd_frame + b"\x00\x00\x00\x00" + b"BAD_TRAILER" * 16)
            rc_bad, msg_bad = zimage_initrd.audit_initrd(bad_zst)
            self.assertEqual(rc_bad, 2, msg_bad)
            self.assertTrue(msg_bad.startswith("ERR:invalid_trailer_at_"), msg_bad)


class SafetyLoaderGuardTests(unittest.TestCase):
    def test_sourced_modules_reject_direct_execution(self) -> None:
        for mod in ("repo_hygiene.sh", "bsp_dts_kconfig.sh", "source_audits.sh", "layer_and_seam.sh"):
            path = os.path.join(REPO_ROOT, "scripts", "lib", "safety_gates", mod)
            proc = subprocess.run(["bash", path], capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 1, (mod, proc.stdout, proc.stderr))
            self.assertIn("must be sourced", proc.stderr, mod)

    def _stage_copy(self, td: str) -> tuple[str, str]:
        scripts_dir = os.path.join(td, "scripts")
        gates_dir = os.path.join(scripts_dir, "lib", "safety_gates")
        os.makedirs(gates_dir, exist_ok=True)
        entry = os.path.join(scripts_dir, "check-safety-invariants.sh")
        shutil.copy2(os.path.join(REPO_ROOT, "scripts", "check-safety-invariants.sh"), entry)
        src_gates = os.path.join(REPO_ROOT, "scripts", "lib", "safety_gates")
        for fname in os.listdir(src_gates):
            shutil.copy2(os.path.join(src_gates, fname), os.path.join(gates_dir, fname))
        return entry, gates_dir

    def test_preflight_rejects_missing_symlinked_and_unregistered_entries(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            entry, gates_dir = self._stage_copy(td)

            # 1. Missing .sh module
            target_sh = os.path.join(gates_dir, "source_audits.sh")
            os.remove(target_sh)
            proc = subprocess.run([entry, "--root", REPO_ROOT, "--skip-cargo"], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 1)
            self.assertIn("missing safety module", proc.stderr)

            # 2. Symlinked .sh module
            os.symlink(os.path.join(REPO_ROOT, "scripts", "lib", "safety_gates", "source_audits.sh"), target_sh)
            proc = subprocess.run([entry, "--root", REPO_ROOT, "--skip-cargo"], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 1)
            self.assertIn("must not be a symlink", proc.stderr)
            os.remove(target_sh)
            shutil.copy2(os.path.join(REPO_ROOT, "scripts", "lib", "safety_gates", "source_audits.sh"), target_sh)

            # 3. Symlinked .py module
            target_py = os.path.join(gates_dir, "seam_contract.py")
            os.remove(target_py)
            os.symlink(os.path.join(REPO_ROOT, "scripts", "lib", "safety_gates", "seam_contract.py"), target_py)
            proc = subprocess.run([entry, "--root", REPO_ROOT, "--skip-cargo"], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 1)
            self.assertIn("must not be a symlink", proc.stderr)
            os.remove(target_py)
            shutil.copy2(os.path.join(REPO_ROOT, "scripts", "lib", "safety_gates", "seam_contract.py"), target_py)

            # 4. Unexpected / unregistered entries (regular file, dotfile, subdir, broken symlink)
            for label, create_fn in (
                ("rogue.sh", lambda p: write_text(p, "#!/usr/bin/env bash\n")),
                (".hidden", lambda p: write_text(p, "x\n")),
                ("extra_dir", lambda p: os.makedirs(p)),
                ("broken.sh", lambda p: os.symlink("/nonexistent/target", p)),
            ):
                rogue = os.path.join(gates_dir, label)
                create_fn(rogue)
                proc = subprocess.run([entry, "--root", REPO_ROOT, "--skip-cargo"], capture_output=True, text=True)
                self.assertEqual(proc.returncode, 1, (label, proc.stdout, proc.stderr))
                self.assertIn("unexpected/unregistered entry", proc.stderr, label)
                if os.path.isdir(rogue) and not os.path.islink(rogue):
                    os.rmdir(rogue)
                else:
                    os.remove(rogue)

            # 5. Symlinked safety_gates directory
            real_gates = gates_dir + "_real"
            os.rename(gates_dir, real_gates)
            os.symlink(real_gates, gates_dir)
            proc = subprocess.run([entry, "--root", REPO_ROOT, "--skip-cargo"], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 1)
            self.assertIn("directory must not be a symlink", proc.stderr)

    def test_empty_root_runs_all_20_gates_and_prints_summary_without_early_abort(self) -> None:
        entry = os.path.join(REPO_ROOT, "scripts", "check-safety-invariants.sh")
        with tempfile.TemporaryDirectory() as empty_root:
            proc = subprocess.run(
                ["bash", entry, "--root", empty_root, "--skip-cargo"],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 1)
            self.assertNotIn("unbound variable", proc.stderr.lower())
            self.assertIn("[20/20]", proc.stdout)
            self.assertIn("SAFETY GATE FAILED:", proc.stderr)


if __name__ == "__main__":
    unittest.main()
