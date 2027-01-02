# `mzd-boot-layout`

Pure safe Rust (`#![forbid(unsafe_code)]`) dynamic eMMC RelFS shrink, Two-Stage single-slot `p3`/`p4` + `MZB1 v2` planner, multi-region factory bootloader SHA-256 allowlist, and bit-exact factory revert verifier for **Gen-1 Mazda Connect** (`OpenMZD/mzd-kit`).

- Enforces strict immutability of Stock `mmcblk0p2` (`/tmp/mnt/data_persist`) and minimum RelFS safety margins.
- Zero SPI-NOR, raw NAND, or OCOTP eFuse write primitives.
- Licensed under **GPL-3.0-or-later**. See [`OpenMZD/mzd-kit`](https://github.com/OpenMZD/mzd-kit) for architecture and safety invariants.
