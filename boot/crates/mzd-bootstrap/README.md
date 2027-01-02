# `mzd-bootstrap`

Zero-Stock-rootfs-mutation USB bootstrapper, native Stock Opera `Dialog3Ctrl` prompt server, and universal FAT32 USB / `-usb.zip` stager (`mzd-bootstrap`) for **Gen-1 Mazda Connect** (`OpenMZD/mzd-kit`).

- On host (`stage-usb`): bundles a verified `.mzd` OS archive, static ARMv7 `mzd-bootstrap`, Stock `tweaks.sh` trampoline, `jci-autoupdate` trigger, `INSTALL.txt`, and optional `MZD_DRIVE_DIAG` (`--diag`) into a FAT32 folder or deterministic `-usb.zip`.
- On car (`usb-entry` / `oem-prompt`): runs strictly from RAM/USB without mutating Stock `/jci` or `/dev/mtd*`, offering Try Once from USB or Direct Stage 2 Two-Stage installation.
- Licensed under **GPL-3.0-or-later** (Kenatia zero-serial trigger mechanism attributed under MIT in `assets/MIT-Kenatia.txt`). See [`OpenMZD/mzd-kit`](https://github.com/OpenMZD/mzd-kit) for full documentation.
