# `mzd-carrier`

Zero-brick Stock Linux `3.0.35` OS-agnostic carrier chainloader (`mzd-carrier`) and library for **Gen-1 Mazda Connect** (`OpenMZD/mzd-kit`).

- Verifies single-file `.mzd` OS bundles (`manifest.toml` schema v2), stages `GLK2` physical-RAM kexec payloads, quiesces Stock services/LVDS, and boots any ARMv7 Linux kernel + DTB + initramfs with zero SPI-NOR or OCOTP writes.
- Also provides `kexec-stock`, `bt-addr`, and Stock `3.0.35` Stage 2 flash-helper support shared with `mzd-bootstrap`.
- Built as a static ARMv7-A musl binary (`armv7-unknown-linux-musleabihf`).
- Licensed under **GPL-3.0-or-later**. See [`OpenMZD/mzd-kit`](https://github.com/OpenMZD/mzd-kit) for full documentation.
