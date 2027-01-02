> **Shared OpenMZD Charter:** Read [OpenMZD/docs/AGENTS.md](https://github.com/OpenMZD/docs/blob/main/AGENTS.md) (`../openmzd-docs/AGENTS.md` locally) for cross-repo rules (fail-loud, event-driven state machines, 100% Rust tooling + standard crates, Two-Stage storage budget, `WL1285Q` 2.4 GHz-only, clean-room GPL-3.0, team/cold-review/bench workflow). Building a custom OS? Start with [`docs/BUILD_AN_OS.md`](docs/BUILD_AN_OS.md).

# mzd-kit: Engineering & Safety Invariants (`AGENTS.md`)

All contributors and automated tools working in `mzd-kit` **must** obey every rule below and in the shared OpenMZD charter without exception.

## 1. Zero-Brick Hardware Invariants (Non-Negotiable)

1. **SPI-NOR (`mtd0..mtd8`, `ecspi1`, `spidev0.0`) Is Permanently Off-Limits for Writes:** Never open any `/dev/mtd*`, `/dev/mtdblock*`, or `/dev/spidev0*` device for writing (`O_RDWR`, `O_WRONLY`), and never invoke `flash_erase`, `flashcp`, `nandwrite`, or `mtd_debug`. Read-only SHA-256 preflight of `mtd0..mtd3` is permitted strictly to verify the multi-region bootloader allowlist before touching `/dev/ffx00` or `/dev/mmcblk0`.
2. **OCOTP eFuses Are Permanently Off-Limits:** Never enable or write to `ocotp` / `/sys/bus/nvmem` / eFuse registers.
3. **`mmcblk0p2` (`/tmp/mnt/data_persist`) Is Immutable:** Never move, resize, reformat, or alter the start sector, length, or MBR type of `mmcblk0p2`. When shrinking `mmcblk0p1` (`resources`), `mmcblk0p3` (`ext4`) must be carved strictly from sectors previously owned by `mmcblk0p1`.
4. **Atomic NAND Stage-0 Commit & 100% Factory Revert:** Any modification to `/dev/ffx00` must preserve Stock's kernel/cmdline/initrd sectors intact, verify every written payload sector before flipping Sector 0 last, and retain verified factory Sector 0 + factory MBR backups for bit-exact uninstall.
5. **Renesas VIP Watchdog Keepalive During Flash Operations:** Any PID-1 helper exceeding ~5 s must maintain the Renesas VIP MCU SPI heartbeat (`/dev/spidev1.0`, `0x0030`) and `DO_WDI` handling so the MCU never resets the CPU mid-write.
6. **eMMC Hardware Partitions (`boot0` / `boot1` / `rpmb`):** Never write to `mmcblk0boot0` or `mmcblk0rpmb`. Whenever `mmcblk0boot1` is accessed, restore `EXT_CSD[179] PARTITION_ACCESS = 0` before jumping back to Stock Linux `3.0.35`.
7. **FMVSS 111 Backup Camera Default, Zero-Interference Opt-Out & Direct Display:** Reverse (`GPIO43` / VIP Reverse) takeover is on by default (`boot/` kexec defers on Reverse; optional `mzdd` handles takeover when `CAP_REVERSE_RENDER = 0`). When a Guest explicitly opts out (`CAP_REVERSE_RENDER = 1`), `mzdd` grants full control with zero interference even if the Guest crashes or disconnects (while continuing to publish `REVERSE_ACTIVE`, `EvtReverse`, `0x004b` camera keep-warm, and `camera.sock` frames). Guests render directly via DRM/GBM/GLES2 (`imx-drm` + `etnaviv`) with zero Wayland double-compositing. Power users may disable `mzdd` and drive hardware through the `libmzd` boundary (`mzd-hal-mazda-gen1` / `mzdd-core`).

## 2. Layer-1 Architecture & Crate Rules

- **7 Design Principles ([`docs/NORTH_STAR.md`](docs/NORTH_STAR.md)):** Absorb Mazda quirks below `/run/mzd/*`; report observations and leave policy to Guests; safe by default with true zero-interference opt-outs; unbrickable at boot/USB with full Linux root freedom above it (no Guest sandbox, `[permissions]` wall, or capability stripping); keep `mzd-vm` dumb (passes `/run/mzd/*` conformance with no hardware-normalization logic); mark what is proven; document footguns. Convenience policies belong in optional SDK helpers, never `mzdd`.
- **License headers:** Every `.rs` file and on-CMU target `.sh` file in `boot/`, `bsp/`, `mzdd/`, `sdk/`, and `xtask/` must carry `SPDX-License-Identifier: GPL-3.0-or-later` in lines 1-3.
- **Minimal-dependency crate locks:**
  - `boot/crates/mzd-boot-layout` and `boot/crates/mzd-boot-cli` must remain `#![forbid(unsafe_code)]` using only minimal pure-Rust standard crates (zero Layer-1/Layer-2 dependencies or framework bloat).
  - Layer-1 ARMv7 crates (`mzd-protocol`, `mzdd-core`, `mzd-hal-mazda-gen1`, `mzdd`, `mzdctl`) remain strictly `libc`-only with zero `serde`/`serde_json` or framework bloat.
- **Fail-loud Layer-1 checklist:** Honest `CmdAck` (never `AckStatus::Ok` on failed dispatch), loud fallible bus opens/ioctls/termios (`spidev`, `ttymxc`, `i2c`, BlueZ D-Bus, ALSA, DRM, GPIO), `CLOCK_MONOTONIC` only for safety timers, and zero silent hardware drops.

## 3. Mandatory Verification Gate

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo xtask docs --check
```

## 4. Consumer Stick & Live-Silicon RC Gate

- **Canonical `cprxd` builds:** Never use ad-hoc `cargo build --release` for release/bench `cprxd` (omits `bluez-dbus,arm-neon`); always build via `cargo xtask build-armhf` in `OpenMZD/cprxd`.
- **Consumer stick pre-flight:** Always require `mzd-pack verify --strict-consumer --bundle <FILE.mzd>` exit `0` (verifies `.mzd` `manifest.toml` schema v2 `[files]` SHA-256s, zero `mzd.bench=1`/telnet flags in manifest and DTB, Two-Stage `MZD1 <= 256 KiB` / `boot/recovery.cpio.* <= 12 MiB` and `os/zImage+board.dtb <= 16 MiB` / `os/initramfs <= 64 MiB` caps, zero retired `mzd_boot_initramfs`).
- **Zero-manual-command live-silicon RC assertions:** Cold-boot auto-popup on Stock `74.00.324A` (`Try Once` / `Install` / `Cancel`); `MFI_READY` + `--self-test-mfi` `PASS`; BlueZ-DBus `BOOT_STAGE stage=bluez_profiles_ready` with `UUID: ec884348-cd41-40a2-9727-575d50bf1fd3`, matching `Alias`, and working `Discoverable`/`Pairable` toggles; `0` ongoing `imx-uart` LVDS RX overrun/framing floods; `Exit Try Mode` reboots cleanly to Stock; `3/3` consecutive warm-kexec boots into `mzd-boot` with zero HDCP RGB snow.
