# Power-Cut Safety & Factory Recovery Guide

> **Short version:** Even a sudden battery disconnect or ACC power loss during a first-time Install, Update, or Restore Factory **cannot brick your Gen-1 Mazda**. Mazda's permanent factory bootloader chip (`SPI-NOR mtd0..mtd8`), factory processor fuses, factory car settings (`mmcblk0p2`), and factory **Mazda Connect** kernel sectors are never overwritten, and every recovery path below works **without a serial cable or soldering**.

---

## 1. What Happens If Power Cuts Out? (Stage-by-Stage Matrix)

First-time **Install** (`~1 min`, read-only USB) and **Restore Factory** (`~40 s`, zero USB required) resize `mmcblk0p1` **in place via Copy-on-Write (`relrs`)**: all relocated file extents and rebuilt RelFS B-tree/metaroot blocks are written exclusively into unused free blocks and flushed to eMMC **before** flipping RelFS Block 0 atomically. Every subsequent step (MBR update, `p3`/`p4` ext4 staging, Stage 1 Sector 0 flip) is verified and idempotent on retry — with **zero temporary USB backup files** and zero risk of dirty FAT32 journals:

| When Power Drops | What Changed on the Car | What Happens on Next Boot | How to Recover |
| --- | --- | --- | --- |
| **Install Stage 0: Preflight & CoW Tail Relocation** (`0%`–`~44%`, before RelFS Block 0 commit) | Live RelFS Block 0, active B-tree, MBR, `/dev/ffx00`, and `p2` are **100% unmodified bone-stock** (only unused free blocks inside `p1` received CoW copies). | Boots straight into normal bone-stock **Mazda Connect**. | Re-insert the install USB drive while parked and select **`Install`** again (or do nothing to stay bone-stock). |
| **Install Stage 1 / 2: Post-Block-0 Shrink, Post-4-Part MBR, or `p3`/`p4` Write** (`~45%`–`~92%`) | `mmcblk0p1` was atomically shrunk via CoW (or 4-part MBR committed), while **factory `/dev/ffx00` Sector 0 still points to unmodified Mazda Connect** and factory `p2` settings are untouched. | Boots into factory **Mazda Connect**. | Plug the install USB drive in while parked and select **`Install`** — preflight detects the already-shrunk `p1` (or 4-part MBR) and finishes idempotently from that checkpoint. |
| **Install Stage 3: Stage 1 `mzd-boot` Flash** (`~92%`–`100%`) | `mzd-boot` writes & `BLKFLSBUF`-verifies tiny `~77 KiB` Stage 1 (`1.85–2.06 s`) into unused `/dev/ffx00` tail sectors, and flips Sector 0 *last* (`~1 ms` FlashFX CoW commit). | Before the final flip: boots unmodified factory **Mazda Connect**. After the final flip: boots verified Stage 1 directly into `p4:/mzd-boot/os/` (under 3-strike trial protection). | If back in **Mazda Connect**, plug the install USB drive in and press **`Install`** to finish the final step. |
| **Restore Factory (`~40 s`, Zero USB, `INV-05`): Sector 0 First → MBR Expand → CoW Grow → Tail & `boot1` Scrub** | Atomically restores `/dev/ffx00` Sector 0 **ONLY first** (`< 5 ms`, no-op if already `FactoryStock`), then restores factory 2-part MBR, grows `p1` in place via CoW (`relrs`) + strict `1:1` verify, and finally scrubs `/dev/ffx00` tail + `boot1` (`EXT_CSD[179] = 0`). | From Step 1 onward, IBC **always boots native Stock Mazda Connect** directly off `/dev/ffx00` + `/dev/ffx01p1` independent of `p3`/`p4` (never stranding Stage 1 on a 2-part MBR!). | If interrupted before completion, plug in any `.mzd` USB stick in Mazda Connect → press **`Back`** on `Confirm Install` → choose **`Restore Factory`** to finish expanding `p1` & scrubbing tail/`boot1` idempotently. |
| **Single-Slot Update / OS Switch** (`~10–25 s` atomic `os.next → os` swap) | New OS is staged in `p4:/mzd-boot/os.next/` while live `p4:/mzd-boot/os/` stays untouched, then swapped via 2 atomic renames (`os → os.prev`, `os.next → os`); `p1`, `p2`, `p3`, and `/dev/ffx00` are untouched. | Before swap: boots previous working OS untouched. Mid-swap: `recover_interrupted_os_swap()` promotes complete `os.next` forward or restores intact `os.prev`. If the new OS fails 3 trial boots, Stage 1 drops automatically to Stage 2 Recovery (12 s auto-boot to **Mazda Connect**). | Plug the USB drive in while parked and select **`Install`** again. |
| **Daily Driving (Hard Battery Disconnect Mid-Session)** | Your installed OS rootfs (`p4:/mzd-boot/os/rootfs`) is mounted strictly **read-only (`ro`)**, `p1`/`p2`/`p3`/MBR are kernel-locked read-only forever (Patch `0010`), steady-state boots perform **0 `boot1` writes (`mzb_w = 0`)**, and Mesa `24.0.9` shader caches run in RW `/tmp` tmpfs (**0 eMMC shader writes on Boot #2+**). Only `p4:/mzd-boot/persist/` (Bluetooth/CarPlay pairings, Wi-Fi key, audio/display prefs) writes to journaling `ext4` (`commit=1` + atomic fsync/rename). | `ext4` replays its journal cleanly on the next boot. `/` cannot corrupt, and verified pairings & settings survive intact. | Nothing needed: just drive normally. |

---

## 2. Recovery Path A: Idempotent Retry After an Interrupted Install or Restore

Because `relrs` commits RelFS shrink/grow via Copy-on-Write Block 0 flip and every MBR/`p3`/`p4` checkpoint is self-describing on internal storage (with **zero temporary USB backup files**):

1. **Keep the car parked with healthy power:** Start the engine (recommended) or ensure ACC is on with calibrated battery voltage **`>= 11.0 V`** (`MIN_SAFE_BATTERY_MV`). Keep the shifter out of Reverse.
2. **If a first-time `Install` was interrupted:**
   - The car boots cleanly into **Mazda Connect** (because `/dev/ffx00` Sector 0 is flipped *last*).
   - Re-insert your read-only install USB stick while parked and select **`Install`** again (or press **`Back`** on `Confirm Install` to open the Main Menu and choose **`Restore Factory`** instead).
   - Preflight detects whether `p1` is already shrunk or the 4-part MBR is already committed, verifies `p1` cleanly via `relrs`, and finishes the remaining steps idempotently.
   - **`Install Complete`** auto-restarts into your new system after `3 s` (or immediately on Commander **`OK`**).
3. **If a `Restore Factory` was interrupted:**
   - Because `/dev/ffx00` Sector 0 is reverted **ONLY first** (`< 5 ms`, before deleting `p3`/`p4` from the MBR), the car boots cleanly into native **Mazda Connect** at every step after Step 1!
   - To finish any remaining `p1` grow or tail/`boot1` scrub, plug in any `.mzd` USB stick while parked in Mazda Connect, press **`Back`** on `Confirm Install` to open the Main Menu, and select **`Restore Factory`** again — preflight detects the already-reverted Sector 0 / factory MBR and finishes the remaining steps idempotently.

---

## 3. Recovery Path B: Hold `Back` → `mzd-boot` → `Restore Factory`

Use this path if `mzd-boot` is installed and you want to rescue a crashing/black-screen custom system, boot **Mazda Connect**, or return the car to **100% bone-stock (0 bytes different)** without a laptop:

1. **Open standalone `mzd-boot`:**
   - **Hold the center-console Commander `Back` button** as the car turns on.
   - If the screen is currently frozen or stuck black, first hold **`Back + Nav + Mute`** together for **10 seconds** to trigger Mazda's hardware reset, then immediately **hold `Back`** as the screen restarts.
   - *(Automatic safety net: if an installed system fails to start 3 times in a row within 30 seconds, `mzd-boot` opens its Recovery screen automatically and falls back to **Mazda Connect** after 12 seconds.)*
2. **Quickly boot Mazda Connect (no USB required):**
   - Rotate the Commander knob to **`Boot Mazda Connect`** and press **`OK`**.
   - *(Optional: press the physical **`★` (Favorites)** button on **`Boot Mazda Connect`** to make factory Mazda Connect your permanent default.)*
   - *(Emergency USB escape hatch: dropping an empty 0-byte file named `boot-stock` in the root of any FAT32 USB stick also forces a direct boot into **Mazda Connect** on startup.)*
3. **Or return to 100% bone-stock (`Restore Factory`, Zero USB required, `~40 s`, 0 bytes different):**
   - Select **`Restore Factory`** → confirm **`Restore Factory`** (**no USB drive or SD card needed!**).
   - Wait **`~40 seconds`** while `mzd-boot` restores `/dev/ffx00` Sector 0 first (`< 5 ms`), restores the exact factory 2-part MBR, grows `p1` in place via CoW (`relrs`) back to exact factory size, verifies `1:1` volume integrity, and scrubs `/dev/ffx00` tail + `boot1` (`EXT_CSD[179] = 0`).
   - The car restarts straight into 100% bone-stock **Mazda Connect** (`3 s` auto-restart when Zero-USB, or after unplugging USB if one was attached).

> **Reminder:** Never use **Restore Factory** just to update or switch custom systems; plug in the new USB drive and choose **`Install`** instead (`~10–25 s` atomic single-slot swap with 0 Mazda `p1` writes). See [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md).

---

## 4. Recovery Path C: Official Stock Mazda Connect `.up` Firmware Recovery (Ultimate Fallback)

> [!IMPORTANT]
> **Always run `Restore Factory` BEFORE applying any official Mazda `.up` firmware update.** Restoring factory layout first gives Mazda's updater the full original `mmcblk0p1` partition table and clean `/dev/ffx00` before it rewrites Mazda Connect.
>
> **What if an official `.up` was applied while `mzd-boot` was still installed?** An official `.up` overwrites `/dev/ffx00` Sector 0 with the newer Mazda Connect kernel while leaving `p3`/`p4` intact (so `Hold Back` no longer fires until Stage 1 is restored). `mzd-boot` handles that post-`.up` state cleanly via live `/dev/ffx00` Sector 0 checks:
> - **To reinstall/update:** Plug in a full `.mzd` USB stick (containing `boot/loader.bin`) in Mazda Connect and confirm **`Install`**. Stage 2 verifies `mtd0..mtd3`, refreshes `p3:/mzd-boot/factory/*` and `MZF1` on `boot1` from the newer live `/dev/ffx00` (preserving `boot1_factory_fill` and restoring `EXT_CSD[179] = 0`), re-flashes Stage 1, and updates `p4` in `~20 s`. Pressing **`Back`** on that Confirm screen opens the Main Menu so **`Restore Factory`** is never hidden.
> - **To return to 100% bone-stock:** Select **`Restore Factory`** from that Main Menu. Because live `/dev/ffx00` Sector 0 is already valid newer `FactoryStock`, `Restore Factory` preserves live Sector 0 untouched (never overwriting it with stale pre-`.up` backups), scrubs only orphaned Stage 1 bytes past the live Stock window, restores the factory MBR + full `p1`, and scrubs `boot1`.

You will **only** ever need this path if internal eMMC or RelFS metadata suffered physical media corruption or unexpected external modification outside normal power-cut recovery (Path A / Path B).

### Why Official `.up` Recovery Always Works
Because `mzd-kit` **never overwrites**:
- Mazda's permanent factory bootloader chip (`SPI-NOR mtd0..mtd8`),
- Factory **Mazda Connect** kernel/initrd sectors (`/dev/ffx00` protected Stock `TOOB` window, dynamically probed: `1..=7,788` on NA/EU `74.00.324A`, `1..=7,790` on 4A ADR `74.00.333A`), or
- Factory car configuration & licenses (`mmcblk0p2`),

your head unit can still boot factory **Mazda Connect** and run Mazda's built-in official firmware updater to cleanly rebuild `mmcblk0p1` and `/dev/ffx00`.

### Step-by-Step Official `.up` Reinstall

> [!CAUTION]
> **Match your vehicle's exact region (`NA`, `EU`, `4A`, or `JP`)!** Never install an `.up` firmware package from a different region. Follow Mazda's official Technical Service Bulletin (TSB) procedure for your firmware release and verify file checksums before inserting the USB drive.

1. **Obtain the official Mazda Connect `.up` firmware package** for your exact region from your Mazda dealer or official service distribution:
   - **Firmware `70.00.335C+` and `74.x` (e.g., `74.00.324A`):** single official `*_update.up` package.
   - **Older `v55`–`70.00.100A` firmware:** paired official `*_failsafe.up` and `*_reinstall.up` packages.
2. **Prepare a clean FAT32 USB drive:**
   - Use a reliable `<= 32 GB` USB flash drive formatted **FAT32 (MBR)**.
   - Copy the official `.up` file(s) directly into the **root directory** of the USB drive (no subfolders, no other `.up` files).
   - Unplug all other USB devices and remove the Mazda Navigation SD card from the dash slot.
3. **Boot into factory Mazda Connect:**
   - Turn the car to **ACC** (or start the engine in Park). Keep battery power stable throughout: if using ACC without the engine running, **press the brake pedal (or clutch) every 15 minutes** so Mazda's ~25-minute ACC auto-shutoff never triggers during the update.
   - If `mzd-boot` is currently installed, **hold `Back` while booting** and select **`Boot Mazda Connect`** first.
4. **Plug the `.up` USB drive into a center-console USB port** and wait `~10–15 s` for Mazda Connect to mount it.
5. **Open Mazda's Diagnostic Test Screen:**
   - Press and hold **`Music + Favorites + Mute`** simultaneously for **2–5 seconds** until the on-screen diagnostic keypad opens.
   - *(On older firmware builds where standard Settings update is accessible, you can alternatively use **Settings → System → About → Firmware Update** if available.)*
6. **Launch the official firmware reinstall:**
   - Enter test code **`99`** and tap **`Enter`**.
   - Tap **`Search`** to detect the `.up` file(s) on your USB drive.
   - Select the package and confirm:
     - **Single-file `70.00.335C+` / `74.x` (`*_update.up`):** Run the update package once (~35–45 minutes; the CMU reboots automatically during installation; **do not turn off the car or unplug the USB drive**).
     - **Two-file `v55`–`70.00.100A`:** Install **`*_failsafe.up`** first, then repeat steps 5–6 to install **`*_reinstall.up`**.
7. **Complete and restart:**
   - Wait until Mazda's updater explicitly displays **Update Successful**.
   - Turn the ignition completely **OFF**, unplug the USB drive, wait ~30 seconds for full shutdown, and restart into 100% factory **Mazda Connect**.

---

## 5. Diagnostic Files on Your USB Drive

If an install or recovery stopped with an error screen and you want to inspect why on a computer, look for these plain-text files on the USB drive (they contain zero passwords, keys, or personal data):

- **`mzd-bootstrap-install.log`**: Timestamped log from Mazda Connect's USB prompt and staging steps.
- **`mzd-drive-logs/latest/`** *(created only when an empty `MZD_DRIVE_DIAG` file is present on the USB drive)*: Kernel `dmesg`, `mzd-boot`, and `mzdd` boot diagnostics.

---

## Related Guides

- [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md): Brick-risk engineering, atomic 3-step `/dev/ffx00` cutover, kernel `0010` + Stage 1 U-Boot write fences, honest verified hardware matrix & empirical DPS-150 power-cut testing receipts
- [`docs/MZD_BOOT_GUIDE.md`](MZD_BOOT_GUIDE.md): Day-to-day `mzd-boot` controls (`Hold Back`, `★` default, live USB hotplug, `~10–25 s` atomic OS swaps, and `Restore Factory`)
- [`docs/ONBOARDING.md`](ONBOARDING.md): Plain-English zero-brick overview, supported Gen-1 Mazda models, and full storage map
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md): Protecting the soldered eMMC, regional `mmcblk0p4` space limits, and power-rail safety
- [`boot/docs/safety-invariants.md`](../boot/docs/safety-invariants.md): Engineering safety invariants and automated zero-brick verification gates
