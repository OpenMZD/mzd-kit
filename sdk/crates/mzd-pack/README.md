# `mzd-pack`

Zero-kernel-compile, sub-second Guest & composable sidecar overlay packer for **Gen-1 Mazda Connect** ([`OpenMZD/mzd-kit`](https://github.com/OpenMZD/mzd-kit)).

Combines a cryptographically pinned `mzd-kit-base-<ver>.tar.zst` (verified against `mzd-kit.lock`) with a compiled ARMv7 Guest binary, optional `[[layers]]` sidecars (such as [`OpenMZD/cprxd`](https://github.com/OpenMZD/cprxd)), and assets declared in `mzd-guest.toml`, producing verified single-file `.mzd` OS bundles (compatible with USB Try Once, Two-Stage `p3`/`p4` Install, and OTA updates) in under a second via its built-in `zstd` crate (no host `zstd` CLI required).

## Install

```bash
cargo install mzd-pack mzd-bootstrap
# Or install directly from a local mzd-kit checkout:
cargo install --path sdk/crates/mzd-pack
cargo install --path boot/crates/mzd-bootstrap
```

## Quickstart

```bash
# 1. Pin mzd-kit-base (and any [[layers]] sidecar tarballs) in mzd-kit.lock
mzd-pack lock --base mzd-kit-base-0.6.0.tar.zst --kit-version 0.6.0 \
  --profile fastboot-emmc-boot1 --out mzd-kit.lock
# When using [[layers]] (e.g. cprxd v0.4.9+), pass --layer <id>=<PATH> to BOTH `lock` and `pack`:
# mzd-pack lock --base mzd-kit-base-0.6.0.tar.zst --kit-version 0.6.0 \
#   --layer cprxd=cprxd-layer-0.4.9.tar.zst --out mzd-kit.lock
# (Prebuilt `cprxd-sim-macos-arm64` and `cprxd-sim-linux-x86_64` host binaries are also published on
# OpenMZD/cprxd Releases for instant local `--sim` Wireless CarPlay testing alongside `mzd-vm`.)

# 2. Pack your ARMv7 Guest binary into a single-file `.mzd` OS bundle (< 1 s)
mzd-pack pack --guest mzd-guest.toml --lock mzd-kit.lock \
  --base mzd-kit-base-0.6.0.tar.zst \
  --binary target/armv7-unknown-linux-gnueabihf/release/<your-guest> \
  --out dist/<your-guest>.mzd

# 3. Verify the `.mzd` bundle
mzd-pack verify --bundle dist/<your-guest>.mzd

# 4. (Optional) Build a universal FAT32 `-usb.zip` (first-time Stock install, Try Once, and upgrades)
#    dist/mzd-bootstrap is the extracted static ARMv7 car binary passed via --bin (not executed on your host);
#    the host `mzd-bootstrap` CLI installed above runs `stage-usb` to assemble `-usb.zip`.
mzd-pack extract-bootstrap --base mzd-kit-base-0.6.0.tar.zst --out dist/mzd-bootstrap
mzd-bootstrap stage-usb --bin dist/mzd-bootstrap --bundle dist/<your-guest>.mzd --out dist/<your-guest>-usb.zip
```

## Safety & Versioning

- `#![forbid(unsafe_code)]`, built on maintained standard crates (`clap`, `serde`, `serde_json`, `toml`, `tar`, `zip`, `flate2`, `zstd`, `lz4_flex`, `goblin`, `sha2`, `crc32fast`, `walkdir`, `thiserror`) alongside `mzd-boot-layout`, `mzd-boot-kexec`, and `mzd-option-a2-ffx00`.
- Rejects symlinks, path traversal, non-ARM32 ELFs, protected Layer-1 overwrites, and `p4` / IBC size-ceiling overflows fail-closed.
- Emits `MZD_COMPAT_WARN` diagnostics when `mzd-kit.lock`, `mzd-kit-base` `manifest.json`, and Guest Cargo SDK crates drift out of the [`PROTOCOL_V1` compatibility matrix](../../../docs/VERSIONING.md).

Licensed under **GPL-3.0-or-later**. See [`docs/BUILD_AN_OS.md`](../../../docs/BUILD_AN_OS.md) to get started.
