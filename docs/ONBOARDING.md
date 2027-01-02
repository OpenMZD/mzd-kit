# Onboarding, Zero-Brick Safety & 0-Byte-Diff Reversibility

> **Start here if you're coming in cold.** No serial cables, no soldering, and no kernel builds required. This guide explains how `mzd-kit` keeps your Gen-1 Mazda unbrickable in plain English, walks through the **four real-world stories** (Try → Install → Something Broke → Switch or Restore Factory), and lists the exact storage footprint so you know which bytes change and which never can.
>
> *Just looking for the day-to-day bootloader controls (`Hold Back`, `★` default, first-time install tips, or `Restore Factory`)? Jump straight to the standalone **[`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)**.*

```text
Story 1 · Try                       ──►  Boot from a regular USB stick (zero internal installs)
Story 2 · Install (~3.15 s boot)    ──►  Two-Stage p3 (RO Stage 2) + p4 single OS slot; Stock kept intact
Story 3 · Something Broke?          ──►  Hold Back while booting (or 3-strike trial -> Stage 2 / Stock)
Story 4 · Switch or Restore Factory ──►  ~10–25 s atomic OS swap, or 0-byte-diff Restore Factory (zero laptop)
```

---

## First: Does My Car Work?

`mzd-kit` works on **Gen-1 Mazda Connect** head units: the upright freestanding **7″ (`800×480`) screen** sitting on top of the dash with the center-console Commander knob:

- **Mazda3** (2014–2018: primary real-car verified platform)
- **Mazda6** (2016–2021) · **CX-3** (2016–2021) · **CX-5** (2016–2020) · **CX-9** (2016–2020)
- **MX-5 Miata** (2016–2023) · **Mazda2 / Scion iA / Toyota Yaris iA** (2016–2020)
- **Not supported:** Newer Gen-2 widescreen `8.8″ / 10.25″` systems (2019+ Mazda3, CX-30, CX-50, 2021+ CX-5/CX-9, 2024+ MX-5).
- **Zero-serial factory firmware support:** Bone-stock **v74 (`74.00.324A` / `74.00.333A`)** (and `70.00.367A`) across NA, EU, and 4A ADR via the zero-serial USB bootstrapper. Before loading `oc_kexec_jump.ko`, `mzd-bootstrap` verifies Stock `3.0.35` kernel compatibility and the read-only `mtd0..mtd3` SPI-NOR allowlist — older `v55`/`v59`/early `v70` head units are refused cleanly with **0 writes** and prompted to update Mazda Connect to v74 (`74.00.324A` / `74.00.333A`) first.

---

## Why Your Car Can't Be Bricked (Plain English)

Your Mazda's dashboard computer does not keep everything in one fragile file. Its storage is split across separate physical chips and kernel-locked regions:

1. **Mazda's permanent factory bootloader chip** *(like a PC's motherboard BIOS; technical ref: 8 MiB SPI-NOR `mtd0..mtd8`)*:
   - Starts the hardware every time you turn the key.
   - **`mzd-kit` NEVER writes a single byte here.** The Linux kernel disables the chip's hardware controller and compiles out all write drivers, and automated safety gates block any flash-write tools anywhere in the repo.
2. **One-time processor factory fuses** *(technical ref: i.MX6Q OCOTP eFuses)*:
   - Permanent silicon settings programmed at the factory.
   - **`mzd-kit` NEVER touches them**: the hardware interface is permanently disabled.
3. **Your factory car settings & pairings** *(internal eMMC `mmcblk0p2`, `572 MiB`)*:
   - Holds your vehicle configuration, Bluetooth pairings, and licenses.
   - **0 bytes changed forever**: enforced kernel-read-only in every mode, alongside whole-disk `mmcblk0` MBR, `mmcblk0boot0`, and `mmcblk0rpmb`.
4. **Mazda Connect's voice/media partition (`mmcblk0p1`) & Two-Stage partitions (`p3` RO Stage 2 + `p4` OS):**
   - **Trying** from USB never touches internal eMMC at all.
   - **First-time Install** runs upfront read-only Storage Guards (`>= 11.0 V`), the canonical SPI-NOR `mtd0..mtd3` allowlist preflight, and a read-only `relrs` dry-run shrink check before changing a single byte on the car; shrinks only unused slack inside `p1` **in place via Copy-on-Write (`relrs`)** while enforcing each region's `74.x` floor (`NA >= 920 MiB`, `4A >= 1,980 MiB`, `EU/unknown >= 2,415 MiB` read from Stock `/jci/version.ini`, conservatively defaulting to `2,415 MiB`) — keeping your USB stick strictly **read-only** with **zero USB scratch space**; and carves two `4 MiB`-aligned partitions: a fixed **`16 MiB` kernel-RO `mmcblk0p3`** (Pure-Stock-`3.0.35` Stage 2 rescue + your car's own Stock backups) and **`mmcblk0p4`** (`512–1,968 MiB` depending on region) holding your single installed OS (`p4:/mzd-boot/os/`) + atomic-update staging headroom + `persist/`. **Always run `Restore Factory` before applying any official Mazda `.up` firmware update** (see [`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md) if an `.up` was applied while installed). During normal driving, `p1`, `p2`, `p3`, the MBR, and `p4:/mzd-boot/os/rootfs` are all **read-only (`ro`)**.
5. **Mazda Connect's factory system image** *(internal flash partition `/dev/ffx00`, dynamically probed; `21.8 MiB` on `74.00.324A`)*:
   - Factory **Mazda Connect** only uses the low sectors (`1..=7,788` on NA/EU `74.00.324A`, `1..=7,790` on 4A ADR `74.00.333A`, `~4.0 MiB`), leaving `~17.8 MiB` of unused empty space.
   - **Tiny bare-metal Stage 1 `mzd-boot` (`~77 KiB`) lives alone in that unused tail** (`1.85–2.06 s` flash!) and only ever runs standalone at boot (never inside a running OS) while factory **Mazda Connect** stays 0 bytes changed and SHA-256 verified before and after every write. Updating Stage 1 uses a **3-step Stock-first rule** (flipping Sector 0 back to factory **Mazda Connect** first before writing), and normal OS updates don't touch `/dev/ffx00` or `p1` at all!

### What This Boundary Means Above the Bootloader
`mzd-kit` locks down the unbrickable hardware boundary at boot, and gives you **full Linux root freedom everywhere above it** (no sandbox, no `[permissions]` wall, no stripped capabilities). Even if a custom OS crashes on startup, disables `mzdd`, or runs `rm -rf /`, Mazda's permanent factory bootloader chip, factory **Mazda Connect**, and your factory car settings remain completely intact.

---

## Story 1: Try from USB (Zero Internal Install)

Want to test an OS on your laptop first, or try it in your car without installing anything internally?

### Optional Step 0: Test on Your Laptop (`mzd-vm`)
If you're building or customizing an OS, you never need spare dashboard hardware or Linux kernel builds:

```bash
# Run the starter OS inside the native 800x480 graphical simulator
# (macOS Cocoa, Linux Wayland-only, or Windows: zero X11)
cargo run --release --bin mzd-vm -- run --gui -- cargo run --bin hello-cmu

# Run headless automated checks + live interlock verification
cargo run --release --bin mzd-vm -- run -- /bin/sh -c \
  'cargo run --release --quiet --bin mzd-check -- live --test-sim-interlocks'
```

- Browse [`docs/CAPABILITIES.md`](CAPABILITIES.md) for everything the car exposes in plain English.
- See [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md) for ARMv7 cross-compiling, regional `mmcblk0p4` size budgets, optional `install_tips`, and `mzd-display` (plain Linux DRM/KMS + GBM/EGL/GLES2 works directly; `mzd-display` is a tiny optional helper).

### Boot in Your Car from a Regular FAT32 USB Stick
Zero writes to Mazda's permanent factory bootloader chip, factory **Mazda Connect** (including `/jci/scripts/`), or internal eMMC:

1. **Pack a single-file `.mzd` bundle and universal `-usb.zip` (`< 1 s`, zero kernel compile)** using the matching `mzd-kit-base-<VERSION>.tar.zst` from GitHub Releases (see [`docs/VERSIONING.md`](VERSIONING.md)):
   ```bash
   cargo run --release --bin mzd-pack -- lock \
     --base mzd-kit-base-<VERSION>.tar.zst --kit-version <VERSION> \
     --profile fastboot-emmc-boot1 --out mzd-kit.lock

   cargo run --release --bin mzd-pack -- pack \
     --guest mzd-guest.toml --lock mzd-kit.lock --base mzd-kit-base-<VERSION>.tar.zst \
     --out dist/my-os.mzd

   cargo run --release --bin mzd-pack -- verify --bundle dist/my-os.mzd
   cargo run --release --bin mzd-boot -- verify-bundle --bundle dist/my-os.mzd

   # Stage a universal FAT32 USB stick (works on bone-stock Mazda Connect AND installed cars):
   cargo run --release --bin mzd-pack -- extract-bootstrap \
     --base mzd-kit-base-<VERSION>.tar.zst --out dist/mzd-bootstrap
   cargo run --release --bin mzd-bootstrap -- stage-usb \
     --bin dist/mzd-bootstrap --bundle dist/my-os.mzd --out dist/my-os-usb.zip
   ```
2. **Unzip `dist/my-os-usb.zip` directly to the top level of a FAT32 USB drive (`>= 256 MiB` free):** Keep the small trigger files intact and do **not** unzip the `.mzd` file inside. *(Cars that already have `mzd-boot` installed can also copy just `my-os.mzd` onto any FAT32 USB stick.)*
3. **Plug into your Mazda while parked and drive:**
   - **On a bone-stock car (`74.00.324A` / `74.00.333A` / `70.00.367A`):** A native Mazda prompt opens (`Cancel` · **`Try Once`** · `Install`) with **0 Stock rootfs writes**. Pick **`Try Once`** to boot straight from USB into RAM in `~12 s` with zero internal writes.
   - **If you already have a system installed:** Plugging in a verified USB drive while parked opens a calm 1-screen Commander-only popup (**`<Name> on USB`** → `Cancel` · **`Try Once`** · `Install`). Pick **`Try Once`** to test live without touching your installed slot. *(Reverse gear, starting to drive, turning off the car, or unplugging the USB drive dismisses the popup in `<= 15 ms`.)*
   - **Want drive logs?** Drop an empty 0-byte `MZD_DRIVE_DIAG` file on the USB stick to save zero-secret logs under `mzd-drive-logs/latest/`.
   - **Done trying?** Unplug the USB stick and restart: you're right back to 100% unmodified **Mazda Connect** (or your installed system) with **0 bytes ever changed**.

---

## Story 2: Install for Daily Driving (`~3.15 s` Live-Proven Cold Boot)

**Try** from USB is for kicking the tires. **Install** is the real daily-driver setup: tiny bare-metal Stage 1 **`mzd-boot`** (`~77 KiB`, `MZB1 v2`) lives alone in unused boot flash (`/dev/ffx00`), Stage 2 rescue + Stock backups live on kernel-RO `16 MiB` `mmcblk0p3`, and your system lives in `p4:/mzd-boot/os/`; cold-booting in **`~3.15 seconds`** (live-proven with zero `boot1` writes `mzb_w = 0` and Mesa `24.0.9` tmpfs shader cache) with **no USB stick permanently occupying your console**.

### How to Install (Zero Serial Cables)
1. **Put a verified `.mzd` OS bundle on a single FAT32 USB stick** (downloaded from a release or packed with `mzd-pack`, or unzipped from a universal `-usb.zip` built with `mzd-bootstrap stage-usb --bundle`). Your USB stick stays **read-only** throughout install — zero temporary backup or extra scratch space is required. In `manifest.toml`, `name` and short `version` (`<= 24` ASCII chars) are both optional (`mzd-boot` formats `<Name> <Version>`, or falls back cleanly to `<unnamed>`).
2. **Plug the USB stick into your Mazda while parked (`>= 11.0 V`):**
   - **From Mazda Connect or a running custom system (safe default `GUEST_CAP_BOOT_UI = 0`):** A calm 1-screen popup appears (**`<Name> on USB`** → `Cancel` · `Try Once` · **`Install`**). Choosing **`Install`** reboots cleanly straight into standalone Stage 2 `mzd-boot`'s confirmation screen (OS title + optional muted `Current → New` line + **`Exit`/`Cancel`** · **`Install`**; pressing **`Exit`** triggers an instant `WDOG1` reset straight back to your default system).
   - **Or directly from the `Hold Back` `mzd-boot` menu:** Plug the USB stick in live, choose **`Install <Name>`**, and confirm **`Install`**.
3. **Wait for the calm progress screen to complete:**
   - **First-time Install** runs all upfront read-only Storage Guards (`>= 11.0 V`), the `mtd0..mtd3` allowlist preflight, and a read-only `relrs` dry-run shrink check before writing a single byte, then shrinks `p1` in place via Copy-on-Write (`relrs`) and creates `p3` + `p4` once alongside Mazda Connect in **`~1 min`** (measured **`53.4 s`** on HW11 NA `74.00.324A`; projected `~1 min` on 4A/EU, with live `%` progress and optional OS-sourced `install_tips`). Just leave the car on and keep the USB stick plugged in until `Install Complete`.
   - **All future updates & switches** take only **`~10–25 seconds`** via power-cut-safe atomic `os.next → os` swap on `mmcblk0p4` with **0 Mazda `p1` / NAND writes** (plus only **`~2 s`** when updating Stage 1 itself via the 3-step Stock-first overwrite)!
   - Installing or updating automatically sets the **`★` default** to your newly installed system. When **`Install Complete`** appears, it restarts automatically after `3 s` (or immediately on Commander **`OK`**) straight into your new system!

---

## Story 3: Something Crashed or the Screen Went Black: What Do I Do?

You never need a laptop or serial cable to get your dashboard back. Remember **one universal shortcut**:

> ### One Universal Shortcut: **Hold `Back` while booting**
> Hold the Commander **`Back`** button while the car starts up, or trigger Mazda's built-in **10-second `Back + Nav + Mute` hard reset** and hold **`Back`** as the screen restarts.

That opens standalone, minimalist monochrome **`mzd-boot`** (full guide: [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md)):

- **`0 ms` overhead on normal boot:** If you aren't holding `Back`, `mzd-boot` never opens the display; your default system starts immediately.
- **100% ghost-touch immune + day/night brightness:** Strictly **Commander knob only** (`Rotate · OK · ★ Default · Back`), automatically dimmed for night driving. Press the physical **`★` (Favorites)** button (`0x00a9`) on **`Boot <Name>`** or **`Boot Mazda Connect`** to switch which system boots by default.
- **Automatic 3-strike trial & Recovery (`MZB1 v2`):** Every newly installed or updated build boots under active 3-strike trial protection (`trial_pending = 1`). If it fails to confirm healthy 3 times, Stage 1 automatically opens Stage 2 Recovery (**`<Name> couldn't start. Booting Mazda Connect in 12 s.`**) with **`Boot Mazda Connect`**, **`Retry <Name>`**, and **`Restore Factory`**.
- **Unbreakable from inside your custom system:** Because `mzd-boot` only ever runs standalone at boot, `p4:/mzd-boot/os/rootfs` mounts **read-only (`ro`)** during driving, and `p1`/`p2`/`p3`/MBR are unconditionally kernel-locked read-only forever (Patch `0010`), even a runaway system that crashes or runs `rm -rf /` cannot break **`Hold Back`** recovery off `p3`. *(Dropping a 0-byte `boot-stock` file on any FAT32 thumb drive also jumps straight to **Mazda Connect** headlessly.)*
- **Power-cut safety (`relrs` Copy-on-Write atomic commit):** During first-time Install or **Restore Factory**, `relrs` writes relocated extents and rebuilt metadata strictly into unused free blocks before flipping RelFS Block 0 atomically, and every checkpoint (pre-Block-0, post-Block-0, post-MBR) is idempotent on retry. Restarting and re-running Install or **Restore Factory** picks up cleanly, and an official Mazda `.up` firmware USB remains an ultimate nuclear fallback.

> **Honest boundary note (Design Principle #7):** The `Hold Back` menu, 3-strike trial fallback, and `boot-stock` escape belong to standalone `mzd-boot` shipped in `mzd-kit-base` / `mzd-pack` bundles, so every custom OS gets unbreakable recovery automatically. If a kernel hacker manually bypasses `mzd-boot` and flashes a raw custom kernel directly into `/dev/ffx00`, Mazda's permanent factory bootloader chip and factory **Mazda Connect** kernel sectors still remain untouched, though that custom kernel owns its own boot menu or serial recovery.

---

## Story 4: Switch, or Sell the Car (0-Byte-Diff Restore Factory)

> **Never use Restore Factory just to update or switch: just plug in the new USB drive. It swaps cleanly in seconds without touching Mazda's storage.**

### Updating or Switching: `~10–25 s`
You do **not** need to run **Restore Factory** first:
1. Put the new `.mzd` release on a FAT32 USB stick and plug it in while parked (choosing **`Install`** on the 1-screen popup reboots cleanly in `~2 s` straight to `mzd-boot`'s confirm screen) or live inside the **`Hold Back`** `mzd-boot` menu. *(Upgrading an existing `v0.5.2` / `rc11` car to single-file `.mzd`? **Hold `Back` → `Boot Mazda Connect`** (~10 s), plug in a standard `-usb.zip` stick, and tap **`Install`** (~20 s) — updates Stage 1, `p3` Stage 2, and `p4` OS while preserving `p1`, `p2`, and `persist/` with zero uninstall!)*
2. Confirm **`Install`** on the confirmation screen (showing **`Current → New`**, **`Cancel`** focused by default).
3. It stages cleanly into `p4:/mzd-boot/os.next/`, SHA-256 verifies, performs a power-cut-safe 2-rename atomic swap (`os → os.prev`, `os.next → os`) in **`~10–25 seconds`** with **0 Mazda `p1` / NAND writes** (`/dev/ffx00` skipped whenever Stage 1's hash already matches, or `~2 s` via the 3-step Stock-first overwrite when updating Stage 1; `★` default updates automatically), then restarts automatically after `3 s` (or immediately on **`OK`**).

### Selling the Car / Returning to 100% Bone-Stock (**Restore Factory**, Zero USB / Zero Laptop Needed)

#### If You Installed a System
1. **No USB stick or laptop required:** Everything needed to return to 100% bone-stock is already stored inside your car (`p3:/mzd-boot/factory/` and mirrored `MZF1` on `mmcblk0boot1`).
2. **Hold `Back` while booting**: or choose **`Boot Options…`** / **`Restore Factory`** from Settings (which reboots cleanly in `~2 s` straight to Stage 2 `mzd-boot`; pressing **`Exit`** / **`Cancel`** returns straight back to your default system via instant `WDOG1` reset).
3. Select **`Restore Factory`** → on **`Restore Factory?`** (`Removes <Name> <Ver> and mzd-boot.`, `No USB required · ~40 sec`, **`Cancel`** focused by default), confirm **`Restore Factory`** (requires `>= 11.0 V`).
4. Wait **`~40 seconds`** while **`Restoring Factory`** displays live progress (**`Do not turn off the car.`**).
5. **There is no "empty `mzd-boot`" half-state.** In strict power-cut-safe order (`INV-05`), `mzd-boot`:
   1. Loads your verified factory MBR + factory `/dev/ffx00` Sector 0 (preserving live newer `FactoryStock` if an official `.up` was applied) into RAM, dry-run verifies Stock hash + `p1` clean via `relrs`, and unmounts `p3`/`p4`.
   2. Atomically restores `/dev/ffx00` Sector 0 **ONLY first** (`< 5 ms`, no-op if already `FactoryStock`), so the car already boots native **Mazda Connect** directly off `/dev/ffx00` independent of `p3`/`p4`.
   3. Restores the exact `512 B` factory `mmcblk0` MBR (`p1` expanded back to factory sector count, `p3`/`p4` removed, `p2` untouched) and syncs the kernel partition table.
   4. Grows `mmcblk0p1` in place via Copy-on-Write (`relrs`) back to its exact factory size and verifies strict `1:1` volume-to-partition integrity.
   5. Refills `/dev/ffx00` tail past the live Stock window to `0xFE`, and scrubs `mmcblk0boot1` back to its exact recorded factory fill (`0x00`/`0xFF`, `PARTITION_ACCESS = 0`).
6. **`Restore Complete`** appears and restarts automatically after `3 s` straight into **100% bone-stock Mazda Connect (0 bytes different across every chip and partition).**

#### If You Only Ever Used "Try Once" from USB
Unplug your USB stick and restart: `mzd-bootstrap` never modifies `/jci/scripts/stage_1.sh`, `/dev/ffx00`, or internal eMMC, so **0 bytes** were ever changed and there is nothing to uninstall.

---

## Technical Reference: Exact Storage Footprint & CI Proof

Every storage chip and partition on a Gen-1 Mazda Connect CMU, compared side by side:

| Car Storage Area *(Technical Ref)* | Size | Try (from USB) | Install (Two-Stage `mzd-boot` + `p3`/`p4`) | After Restore Factory |
| --- | ---: | --- | --- | --- |
| **Mazda's permanent factory bootloader chip** *(SPI-NOR `mtd0..mtd8`, IBS/IBC)* | `8 MiB` | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Processor factory fuses** *(OCOTP eFuses)* | Silicon | **0 bytes changed** | **0 bytes changed** | Never touched |
| **Factory car settings & pairings** *(`mmcblk0p2` `/tmp/mnt/data_persist`)* | `572 MiB` | **0 bytes changed** | **0 bytes changed** *(kernel hard-RO forever)* | Never touched |
| **Factory eMMC hardware boot0 & RPMB** *(`mmcblk0boot0`, `rpmb`)* | `1 MiB+` | **0 bytes changed** | **0 bytes changed** *(permanently off-limits)* | Never touched |
| **Internal eMMC partition table** *(`mmcblk0` MBR)* | `512 B` | **0 bytes changed** | **Reversible `p1` shrink + `p3`/`p4` entries** *(kernel hard-RO at runtime; exact factory `512 B` MBR saved)* | Byte-exact factory `512 B` MBR restored |
| **Factory Mazda Connect voice/media** *(`mmcblk0p1` `/tmp/mnt/resources`)* | `3,180 MiB` *(factory)* | **0 bytes changed** | **Unused slack reclaimed once in place via `relrs` CoW above regional `74.x` floor (`NA >= 920` / `4A >= 1,980` / `EU >= 2,415 MiB`); strict `1:1` volume check & kernel hard-RO** *(run `Restore Factory` before official Mazda `.up` updates)* | Grown back in place to exact factory size & verified |
| **Stage 2 rescue & factory store** *(`mmcblk0p3`, `ext4`)* | `16 MiB` *(fixed)* | **Not created** | **Pure-Stock-`3.0.35` Stage 2 + car's own Stock backups** *(unconditionally kernel-locked RO forever)* | Removed completely (`p1` expanded back) |
| **Dedicated Custom OS partition** *(`mmcblk0p4`, `ext4`)* | `512–1,968 MiB` *(by region)* | **Not created** | **Single OS slot (`os/`) + atomic `os.next/` headroom + `persist/`** *(rootfs mounted `ro`; Patch `0010` LBA fence)* | Removed completely (`p1` expanded back) |
| **Unused eMMC auxiliary slot** *(`mmcblk0boot1`: untouched by Stock)* | `1–4 MiB` | **0 bytes changed** | **Atomic `MZB1 v2` (`mzb_w = 0` steady-state) + mirrored `MZF1` factory anchor** | Scrubbed to exact recorded factory fill (`0x00`/`0xFF`), `PARTITION_ACCESS = 0` |
| **Factory Mazda Connect kernel & initrd** *(NAND `/dev/ffx00` Stock `TOOB` window)* | `~4.0 MiB` | **0 bytes changed** | **0 bytes changed** *(dynamically probed & SHA-256 verified before & after)* | Never touched |
| **Boot pointer & empty flash tail** *(NAND `/dev/ffx00` Sector 0 + dynamic tail)* | `512 B` + `~17.8 MiB` | **0 bytes changed** | **Tiny `~77 KiB` Stage 1 `mzd-boot` ONLY (`1.85–2.06 s` flash; 3-step Stock-first updates)** | Sector 0 restored **first** (`< 5 ms`, or live newer Stock Sector 0 preserved); tail wiped back to exact `0xFE` fill after `p1` grow |
| **Mazda Connect startup script** *(`/dev/ffx01p1` `/jci/scripts/`)* | RelFS | **0 bytes changed** *(zero-mutation USB bootstrapper)* | **0 bytes changed** | Never touched |

### Automated Offline & Real-Silicon Proof
Two-Stage `relrs` in-place CoW Install, power-cut idempotency, and Zero-USB `Restore Factory` are verified on every commit against real loopback RelFS v2.7.1 images by the `mzd-boot-layout`, `mzd-carrier`, and `mzd-option-a2-ffx00` Rust test suites (`cargo test --workspace`). Full end-to-end Stage 2 `relrs` Install (`53.4 s` / `0.336 s` shrink), Zero-USB `Restore Factory` (`37.1 s` / `0.287 s` grow, 0-byte-diff across 9/9 `mtd0..mtd8`, full `21.85 MiB` `/dev/ffx00`, MBR, `boot0`, `boot1`, Stock `fsck.relfs -V:3` PASS, 1,184/1,184 files 0 diffs), `~3.15 s` cold boot, `0010` kernel RO fence, and `1.85 s` Stage 1 NAND flash are proven on real **2016 Mazda3 (`74.00.324A` NA, `HW11`)** silicon. See [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md).

---

## Related Guides

- [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md): Deep engineering reference covering atomic cutover, 4 Storage Guards, Patch `0010` / Stage 1 locks, verified hardware matrix, and DPS-150 bench proofs
- [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md): Standalone, system-agnostic user guide for `Hold Back`, `★` default, live USB hotplug, Zero-USB `Restore Factory`, and `relrs` CoW power-cut safety
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md): Developer quickstart, `mzd-vm` simulator & scripting DSL, regional `mmcblk0p4` budgets, optional `install_tips`, `GUEST_CAP_BOOT_UI` opt-out, optional `mzd-display`, ARMv7 cross-compile, and `mzd-pack` reference
- [`docs/CAPABILITIES.md`](CAPABILITIES.md): Plain-English capability catalog with honest verification tiers
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md): Protecting the soldered eMMC, Mesa `24.0.9` tmpfs shader cache, regional `mmcblk0p4` space budgets, `410 ms` ACC-OFF rail drop, `1970` clock/TLS traps, and safety opt-outs
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md): Lean, strictly OS-agnostic `.mzd` OS bundle, `manifest.toml`, and revert contract
- [`boot/docs/architecture.md`](../boot/docs/architecture.md) & [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md): Low-level hardware invariants (`INV-01`..`INV-08`) and factory bootloader allowlist hashes
- [`AGENTS.md`](../AGENTS.md): Non-negotiable zero-brick hardware invariants and the 7 Design Principles
