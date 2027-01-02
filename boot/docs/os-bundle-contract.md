# `mzd-boot` OS-Agnostic Bundle & Revert Contract

`mzd-boot` is a lean, strictly **OS-agnostic** Layer-0 bootloader for Gen-1 Mazda Connect (`i.MX6Q` CMU150). It boots **any** ARMv7 Linux `zImage` + Device Tree Blob (`.dtb`) + optional `initramfs`: whether the target OS runs `mzdd`, links `libmzd` directly, uses a custom init/userspace, or boots a minimal recovery shell.

---

## 1. Strict Layer-0 Decoupling Invariant

`boot/` has **zero** compile-time, runtime, or operational dependency on `mzdd`, `libmzd`, `mzd-protocol`, `mzd-pack`, Wayland, or any specific guest OS:

- `mzd-boot-layout`, `mzd-boot-kexec`, `mzd-boot-menu`, and `mzd-boot-cli` (`mzd-boot`) carry **zero external crate dependencies** and enforce `#![forbid(unsafe_code)]` across all planning, `MZB1 v2`, `os/meta.toml`, storage classification (`classify_cmu_storage`), SHA-256, manifest, FDT, TOOB, zImage, proportional Inter UI renderer, and PNG validation modules.
- `mzd-carrier` (Stock Linux 3.0.35 static musl carrier) and `mzd-option-a2-ffx00` (atomic `/dev/ffx00` Stage 1 + Pure-Stock-`3.0.35` Stage 2 orchestrator) depend only on `libc` and never touch `/run/mzd/*` or any Layer-1/Layer-2 daemon.
- `mzd-bootstrap` + `boot/usb-bootstrapper/tweaks.sh` (6-line POSIX `/bin/sh` trampoline) know only the single-file `.mzd` OS bundle boundary and invoke `mzd_carrier` in-process (zero Stock rootfs writes).

This boundary is mechanically enforced by `scripts/check-safety-invariants.sh` (`[12/20]`).

---

## 2. Single-File `.mzd` OS Bundle Contract (`manifest.toml`, Schema v2)

Any OS image can boot in **Mode A (Try Once from USB, zero internal flash writes)** or install into **Mode B (Permanent Single-Slot `p4:/mzd-boot/os/`)** by placing a single standard ZIP `.mzd` OS bundle archive at the root of a FAT32 USB drive (or uploading it via Companion OTA). Every `.mzd` contains `README.txt`, `manifest.toml` (`schema = 2` with `[files]` SHA-256 map and optional inline `install_tips`), `os/{zImage,board.dtb,initramfs.cpio.*}`, and optional `boot/{loader.bin,recovery.cpio.*,early-init.cpio.*,kexec.ko}`:

```toml
schema = 2
id = "my-custom-os"                      # optional stable machine id ([a-z0-9][a-z0-9_-]{0,47})
name = "My Custom CMU Linux"             # optional (falls back to "<unnamed>" when omitted/blank)
version = "0.5.0"                        # optional short ASCII <= 24 chars (formats as "<Name> <Version>")
board = "mazda-gen1-imx6q"
# cmdline = "console=ttymxc1,115200 ..." # optional extra kernel bootargs
# install_tips = ["Hold Back on startup for Boot Menu."]  # optional 0..=8 printable-ASCII lines (<= 72 B each)

[files]
"os/zImage" = "<64-hex>"
"os/board.dtb" = "<64-hex>"
"os/initramfs.cpio.zst" = "<64-hex>"     # unified zero-gap multi-frame zstd CPIO (optional for live-only)
"boot/loader.bin" = "<64-hex>"           # optional bare-metal Bootloader (MZD1 abi_ver >= 2; paired with recovery)
"boot/recovery.cpio.gz" = "<64-hex>"     # optional Pure-Stock-3.0.35 Boot Menu / Recovery (paired with loader.bin)
"boot/early-init.cpio.lz4" = "<64-hex>"  # optional Stage 1 early-init initramfs
"boot/kexec.ko" = "<64-hex>"             # optional Stock 3.0.35 kexec jump module

[safety]
max_unsettled_boots = 2                  # bounded 1..=10; decremented atomically before kexec
defer_on_reverse = true                  # FMVSS 111: exit 13 without kexec while Reverse GPIO is active
escape_hatch = "hold-back"               # "hold-back" (Commander Back key / escape flag) or "none"
```

### Optional OS-Sourced First-Time Install Tips (`install_tips`)

To keep `mzd-boot` strictly OS-agnostic, an OS packager (`mzd-pack` via `install_tips = [...]` in `mzd-guest.toml`) may optionally embed up to `8` short printable-ASCII lines (`<= 72` bytes each) directly in `manifest.toml`:

- Displayed **strictly during full first-time installs** (omitted on quick updates and Restore to Stock).
- Omitted or empty `install_tips` cleanly displays zero tips (OS-agnostic default).

### Offline & On-Device Validation

Any `.mzd` OS bundle can be validated read-only (zero flash writes, rejects symlinks, unlisted ZIP entries, and retired keys, verifies SHA-256, `MZD1 abi_ver >= 2`, ARMv7 `zImage` header, and FDT v17 structure) with:

```bash
mzd-boot verify-bundle --bundle /path/to/my-os.mzd [--json]
```

And checked against all release-readiness gates (including static musl ELF ABI and zero bench/telnet tokens in both `manifest.toml` and raw DTB) via:

```bash
mzd-pack verify --strict-consumer --bundle /path/to/my-os.mzd
```

### Runtime Live-USB Boot, Settle & Escape Semantics

1. **Pre-Boot Anti-Bootloop Decrement:** Before `kexec`, `mzd-carrier` atomically decrements `remaining_attempts` in `cmu-boot.state` (`status=unsettled`) and `fsync`s the file and directory.
2. **OS-Agnostic Healthy Settle:** Once the booted OS confirms its own critical health criteria (display scanout, Renesas VIP heartbeat, hardware `DO_WDI` watchdog), it invokes:
   ```sh
   mzd-carrier settle --boot-dir <MNT>
   ```
   This atomically resets `status=settled` and restores `remaining_attempts = max_unsettled_boots`. `mzd-boot` does **not** require `mzdd` or `/run/mzd/healthy`: the OS decides what constitutes healthy.
3. **Automatic Fall-Through to Stock:** If `remaining_attempts == 0`, SHA-256 fails, or the USB/SD drive is removed, `mzd-carrier` exits cleanly (`10..15`) and Stock Mazda Connect boots untouched.
4. **FMVSS 111 Reverse Deferral (`exit 13`):** When `defer_on_reverse = true` and Reverse gear is engaged, `mzd-carrier` / `mzd-boot live-usb-boot` exits `13` **without** burning a boot attempt; `mzd-bootstrap-hook.sh` yields immediately to Stock's backup camera and auto-retries once Reverse stays clear for 2 consecutive reads.
5. **Headless Escape Hatches:**
   - Pull the Live USB/SD drive -> immediate 100% Stock Mazda Connect boot.
   - Hold Commander **Back** (`escape_hatch = "hold-back"`) or touch `/tmp/mzd-escape-hatch` -> skips kexec for the current boot without burning an attempt.
   - Drop a regular 0-byte `skip-once` or `boot-stock` file on the USB root -> one-shot skip / immediate Stock handoff.

---

## 3. Installed Single-Slot Contract (`p4:/mzd-boot/os/` + `MZB1 v2`)

For **Mode B (Two-Stage Daily-Driver Install)**, the installed OS lives in a single canonical directory on `mmcblk0p4` while all mutable boot-control state lives exclusively in `MZB1 v2` on `mmcblk0boot1` (`boot-state.toml` and dual A/B `slots/{a,b}` directories are retired):

```text
mmcblk0p4:/mzd-boot/
├── os/
│   ├── boot/            # zImage, board.dtb, initramfs.cpio.{zst,gz}, optional cmdline
│   ├── rootfs/          # Installed OS rootfs (mounted RO + switch_root by slot-init)
│   └── meta.toml        # Immutable OS identity (schema = 1, id, name, version, rootfs_tar_sha256)
└── persist/             # Persistent OS data (settings, pairings, shader cache)
```

### Atomic Single-Slot Updates & `MZB1 v2` State Machine

1. **Power-Cut-Safe Atomic Swap (`os.next → os`):** Updates stage completely into `p4:/mzd-boot/os.next/` (requiring `<= 192 MiB` OS size for EU worldwide compatibility so `os/` and `os.next/` coexist during staging), verify SHA-256, and commit via `rename(os → os.prev)` + `rename(os.next → os)` + `fsync(mzd-boot)` + delete `os.prev`. On any interrupted cut, `recover_interrupted_os_swap()` finishes promotion or restores intact `os.prev`.
2. **Dual-Sector `MZB1 v2` (`mmcblk0boot1` sectors `1` & `5`, `schema_ver = 2`, `STAGE1_ABI_VERSION = 2`):**
   - **Zero-write steady-state boots (`mzb_w = 0`):** Once settled (`trial_pending == 0`, `boot_attempts == 0`, `next_action == NONE`), Stage 1 boots `p4:/mzd-boot/os/boot/` (`mzd_boot.target=os`) with **zero `boot1` writes**.
   - **3-strike trial & fallback:** Fresh installs/updates arm `trial_pending = 1` (up to `max_attempts = 3`). Healthy OS startup settles `MZB1 v2` via `mzd-boot mzb1 settle` (sole settle authority). Exhausting 3 strikes routes automatically to Stage 2 Recovery on kernel-RO `p3` (`MZB1_RC_STRIKE_EXHAUSTED`, 12 s auto-boot to preserved Stock Mazda Connect).
   - **Legacy `MZB1 v1` fail-closed route:** Stage 1 v2 recognizes CRC-valid `schema_ver == 1` blocks with zero `boot1` writes and routes straight to Stage 2 on `p3` for seamless in-place `v1 → v2` migration.

---

## 4. OS-Independent 0-Byte-Diff Factory Revert Contract

Reverting a Mazda Connect Gen-1 head unit to **100% bit-exact factory stock (0 bytes different across every flash chip)** MUST NEVER depend on the loaded third-party OS still booting or running `mzdd`, and MUST NOT bloat resident `mzd-boot`:

| Mode | Footprint Touched | Trigger (Zero Guest-OS Dependence) | Atomic 0-Byte-Diff Restoration |
| --- | --- | --- | --- |
| **Mode A (Live USB + `mzd-bootstrap`)** | `/jci/scripts/stage_1.sh` isolated marker block + `/jci/scripts/mzd-bootstrap-hook.sh` + `.mzd-boot-orig` backup (zero raw flash / eMMC partition writes) | Pull USB/SD (immediate Stock boot), then insert FAT32 Uninstall USB (`build-usb-bootstrapper.sh --uninstall-mode` -> 0-byte `UNINSTALL_MZD_BOOTSTRAP`; legacy `UNINSTALL_GREENLIGHT_BOOTSTRAP` also honored) or run `mzd-bootstrap.sh uninstall` | Strips `# BEGIN MZD-BOOT BOOTSTRAP` (and any legacy `# BEGIN GREENLIGHT BOOTSTRAP` / `# BEGIN GREENLIGHT CARRIER HOOK` blocks), removes hook + backup files, and restores `/jci/scripts/stage_1.sh` **0 bytes different** from factory backup (preserving co-resident Open Connect / AIO edits if present). |
| **Mode B (Two-Stage `mzd-boot` + 4-Part `p3`/`p4`)** | `/dev/ffx00` Sector 0 + dynamic unused tail (`~77 KiB` Stage 1), `mmcblk0boot1` (`MZB1 v2` + `MZF1`), `mmcblk0p1` shrunk slack + `p3` (`16 MiB` RO Stage 2) + `p4` (`512–1,968 MiB` OS sandbox); `p2`, SPI-NOR, `OCOTP`, `/dev/ffx01`, and Stock `/dev/ffx00` kernel window **0 bytes changed** | **Hold `Back` while booting** (or Settings `Boot Options…` / `Restore Factory` → instant Stage 2 on kernel-RO `p3`) + plug in any ordinary `>= 3 GB` FAT32 USB drive or writable SD card (calibrated VIP `>= 11.0 V`) | Backs up shrunk `p1` to `MZD_RECOVERY/` + `sync(2)+fsync(blkdev)`, restores factory `/dev/ffx00` Sector 0 **first** (car boots bone-stock immediately), refills `/dev/ffx00` tail to `0xFE`, restores exact `512 B` factory MBR (`p1` expanded & verified via Stock `mkfs.relfs`/`fsck.relfs`, `p3`/`p4` removed, `p2` untouched), scrubs `mmcblk0boot1` to recorded factory fill (`PARTITION_ACCESS=0`), and enforces USB removal before `Restart` → **`BONE_STOCK_FLASH_EXACT_MATCH=3/3`** (**0 bytes different** across every chip). |

---

## 5. Mandatory Hardware Safety Rules for Every Guest OS

Regardless of userspace stack, every guest OS booted by `mzd-boot` MUST preserve the Mazda Gen-1 zero-brick contract:

- Keep SPI-NOR (`ecspi1` / `mtd0..mtd8`), raw NAND (`gpmi` / `ffx*`), and OCOTP eFuses permanently disabled / read-only in kernel config and DTS (`13` mandatory Kconfig lock-offs).
- Leave `mmcblk0` MBR, `mmcblk0p1`, `mmcblk0p2` (`/tmp/mnt/data_persist`), `mmcblk0p3` (16 MiB Stage 2), `mmcblk0boot0`, and `mmcblk0rpmb` unconditionally kernel-locked read-only (`0010` Patch `MAZDA_P4_PARTNO = 4`).
- Service the Renesas VIP MCU SPI heartbeat (`/dev/spidev1.0`, `0x0030`) and hardware watchdog `DO_WDI` (`gpio-84`) before their hardware reset ceilings (`~20 s` / `~4.7 s`).
- Scope persistent writes exclusively to removable Live-USB media (Mode A) or `mmcblk0p4:/mzd-boot/persist/` / `mmcblk0boot1` (`MZB1 v2` settle only, `mzb_w = 0` steady-state) with `PARTITION_ACCESS = 0` restore before any Stock kexec handoff (Mode B).
