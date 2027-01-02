# `mzd-boot-kexec`

ARMv7 kexec handoff library, Flattened Device Tree (FDT) `/chosen` patcher, SHA-256 verifier, single-file `.mzd` OS bundle (`manifest.toml` schema v2) parser/verifier, and read-only preflight verifier for **Gen-1 Mazda Connect** (`OpenMZD/mzd-kit`).

- Shared by `mzd-boot` (on-car dual-boot chainloader) and `mzd-pack` (host Live-USB & Two-Stage guest packer) for 1:1 fail-closed manifest verification.
- Zero SPI-NOR, raw NAND, or OCOTP eFuse write primitives.
- Licensed under **GPL-3.0-or-later**. See [`OpenMZD/mzd-kit`](https://github.com/OpenMZD/mzd-kit) for full documentation.
