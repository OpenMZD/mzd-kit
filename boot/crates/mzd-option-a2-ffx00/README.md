# `option-a2-ffx00`: Isolated Fail-Closed Two-Stage `/dev/ffx00` & eMMC Installer (#37/#38/#46)

> **ISOLATION NOTICE (AGENTS.md Zero-Brick Hardware Locks):**
> While built and audited as part of the `mzd-kit` Cargo workspace, this tool is **strictly isolated**
> from default runtime Linux images, DTS/Kconfig locks (`ecspi1`/`gpmi`/`usdhc3`/`ocotp` stay permanently
> disabled in Linux 7), and SD-card packaging scripts. **SPI NOR (`mtd0..8`) and `ocotp` are unconditionally rejected.**

## Purpose

Implements the fail-closed Two-Stage `mzd-boot` installer, verifier, and 1-command factory
revert engine across Stock Mazda Connect's `/dev/ffx00` FlashFX kernel partition (probed
dynamically via `BLKGETSIZE64`, `44,744` sectors = `22,908,928` bytes on `74.00.324A`) while
leaving Stock 3.0.35 sectors `1..=7,788` **100% untouched**:

| Sector Range (`74.00.324A`) | Count | Role |
|---|---|---|
| `0` | 1 | Atomic 512 B `TOOB` pointer (Stage B only: single `pwrite` after full Stage A verify) |
| `1 ..= 7,788` | 7,788 | Stock 3.0.35 (`zImage` + `cmdline` + `initrd` + 5-sector tail): **READ-ONLY, NEVER WRITTEN** |
| `7,789 ..= 8,191` | 403 | Factory `0xfe` guard band (4 MiB alignment boundary) |
| `8,192` | 1 | Mandatory 1-sector `type=2` NUL-terminated cmdline (defeats IBC `0x00915890 -> 0x00918928` `strlen(NULL)` bug) |
| `8,193 ..= 8,207` | 15 | 16-sector (8 KiB) alignment pad |
| `8,208 ..` | `~155..512` (`<= 256 KiB`) | Tiny bare-metal Stage 1 SPL (`mzd-stage1.bin`, `MZD1_MAX_BYTES = 256 KiB`, `~77..82 KiB` actual; `16`-sector aligned) |
| `.. 44,679` | unused (`0xfe`) | Unused FlashFX tail (OS kernels and initramfs are **never** written to `/dev/ffx00`) |
| `44,680 ..= 44,743` | 64 | Mandatory tail headroom (defeats IBC `0x00912af8` `mov r5, #1` bulk-read off-by-one bug across `spp in {1,2,4,8,16}`) |

Two-Stage OS payloads live on internal eMMC (or FAT32 Live-USB), not `/dev/ffx00`:
- Dedicated 16 MiB kernel-RO eMMC `p3`: `stage2-overlay.cpio.gz` (`~1.1 MiB`, `<= 12 MiB` cap) + Stock factory backup.
- Dedicated `~700+ MiB` eMMC `p4` (and FAT32 Live-USB): OS `zImage+DTB` (`<= 16 MiB` cap), OS `initramfs` (`<= 64 MiB` cap), and installed OS rootfs.

## Mandatory Safety Gates Before Any Live Device Write

1. Verified factory `MZF1` anchor in `mmcblk0boot1` + Stock `1..=7,788` SHA-256 verification before and after every write.
2. Live bench software undo proof (`mzd-carrier kexec-stock` reaching Stock 3.0.35 + `/dev/ffx00` readback).
3. Independent Reviewer audit (`0` P0/P1) and explicit per-flash confirmation.

## Offline Build & Test (Zero Flash Writes)

```bash
cargo test --offline -p mzd-option-a2-ffx00
cargo clippy --offline -p mzd-option-a2-ffx00 --all-targets -- -D warnings
```
