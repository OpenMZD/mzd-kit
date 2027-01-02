# `mzd-boot` User Guide (Install, Switch, Recover & Restore Factory)

> **99% of daily drivers only ever see `mzd-boot` as a calm progress screen.** Once installed, your car boots straight into your system in **`~3.15 s`** (live-proven cold boot with zero `boot1` writes and Mesa `24.0.9` tmpfs shader cache!) with zero bootloader splash or extra taps. This short, system-agnostic guide covers the occasional moment you want to install, update, switch, rescue a crash, or **Restore Factory** back to 100% bone-stock **Mazda Connect**. *(Greenlight or any custom system built on `mzd-kit` can link directly to this page.)*

---

## 1. Clean Bootloader Separation & The One Shortcut

`mzd-boot` **only ever runs standalone at boot** from its own protected boot space (`/dev/ffx00`), never inside a running system:

- **From a running system (Mazda Connect or a custom system):** Pressing **`Install`** on the 1-screen parked USB popup (or pressing **`Boot Options…`** / **`Restore Factory`** inside Settings) reboots cleanly (`~2 s`) straight into Stage 2 `mzd-boot`'s confirmation screen. Pressing **`Exit`** / **`Cancel`** blanks the screen and triggers an instant hardware **`WDOG1`** reset straight back to your default system with nothing changed.
- **At any power-on (even if your screen is black or frozen):**

> ### **Hold `Back` while booting**
> Hold the center-console Commander **`Back`** button as the car turns on, or hold **`Back + Nav + Mute`** for 10 seconds to trigger Mazda's built-in hard reset, then hold **`Back`** as the screen restarts.

That opens the minimalist monochrome **`mzd-boot`** menu:

- **`0 ms` overhead on normal drives:** If you aren't holding `Back`, `mzd-boot` never even opens the display; your default system starts immediately.
- **100% ghost-touch immune:** Strictly **Commander knob only** (`Rotate · OK · Back`). Touchscreen input does not exist in `mzd-boot`, so even a cracked or phantom-touching Gen-1 screen can never mis-click an option.
- **Automatic day/night brightness:** Reads your car's headlights and dashboard dimmer automatically (wakes calmly around ~45%, brightens to ~80% in daylight, and dims softly to ~18–30% at night).
- **Automatic 3-strike trial & crash-loop safety net (`MZB1 v2`):** Every newly installed or updated system runs under active 3-strike protection (`trial_pending = 1`). Once healthy, daily boots run with **0 `boot1` writes (`mzb_w = 0`)**. If a newly installed system fails to start 3 times in a row, Stage 1 opens Stage 2 Recovery automatically (`"<Name> couldn't start. Booting Mazda Connect in 12 s."`) and boots preserved **Mazda Connect** if you don't touch the knob, or turn the knob to pause and pick **`Boot Mazda Connect`**, **`Retry <Name>`**, or **`Restore Factory`**.
- **Upfront 4 Storage-Gracefulness Guards (`>= 11.0 V`):** Before touching USB or internal storage, Stage 2 runs strictly read-only checks on `mmcblk0boot1`, `/dev/ffx00`, the eMMC partition table (`classify_cmu_storage()`), `p1` headroom, and calibrated battery voltage (`>= 11.0 V`). Any unrecognized storage layout displays a calm refusal screen (`Code: CMU-*`) with instant **`[ Exit ]`** and **0 bytes changed**.

---

## 2. Setting Your Default System (`★` Favorites Button)

Inside the `mzd-boot` menu, you can choose whether the car normally boots your custom system or factory **Mazda Connect**:

1. Rotate the Commander knob to highlight **`Boot <Name>`** or **`Boot Mazda Connect`**.
2. Press the physical **`★` (Favorites)** button on the center console *(footer hint: `Rotate · OK · ★ Default · Back`)*.
3. A crisp **`★`** icon moves onto your chosen system, and it now boots automatically every time you start the car.

- **Automatic default on install/update:** Installing or updating always moves **`★`** default to the newly installed system so your next startup lands right in it.

---

## 3. Try, Install, Update & Switch (Live USB Hotplug)

Plug a verified FAT32 USB drive in while parked inside your running system, or live right inside the `Hold Back` menu:

- **While parked in your running system:** A 1-screen Commander-only popup appears (**`<Name> on USB`** → **`Cancel`** · **`Try Once`** · **`Install`**; `Cancel` is focused by default). Shifting into Reverse, starting to drive, turning off ACC, or unplugging the USB drive dismisses it in `<= 15 ms`. Choosing **`Install`** reboots cleanly (`~2 s`) straight into `mzd-boot`'s confirmation screen.
- **Inside the `Hold Back` menu:** Plugging in a USB drive adds an **`OS Bundle`** section live (**`Try <Name> Once`** and **`Install <Name>`** / **`Upgrade <Name>`**, or **`OS Bundles`** → **`Try Once from USB`** / **`Install OS Bundle`** when multiple `.mzd` bundles are present) while keeping **`Boot <Name>`**, **`Boot Mazda Connect`**, and **`Restore Factory`** visible.
- **Unified minimalist confirmation screen:** Selecting **`Install`** shows the OS title (e.g., **`Greenlight  2.0.0`**, falling back cleanly to **`Install`** if unnamed), a single muted **`Current → New`** line on upgrades, and **`Exit`/`Cancel`** · **`Install`** (`Exit`/`Cancel` focused by default). During a full first-time install, OS authors may optionally supply up to 8 short printable-ASCII rotating tips via `install_tips` in `manifest.toml` (omitted on quick updates and Restore to Stock).
- **Clean completion & auto-restart:** **`Install Complete`** / **`Update Complete`** automatically restarts into your newly installed system after `3 s` (or immediately on Commander **`OK`** — no USB-removal lock required because Stage 1 boots straight off `p4`). Zero-USB **`Restore Complete`** likewise restarts automatically after `3 s` into bone-stock Mazda Connect (prompting USB unplug first only if an installer USB drive was attached during restore).

> **Tip: Updating or switching?**
> **Never use Restore Factory just to update or switch: just plug in the new USB drive. It swaps cleanly in seconds without touching Mazda's storage.**

### Measured Real-Car Timings (`2016 Mazda3`, `74.00.324A` NA `877 MiB` `p1`)

| Action | Measured Real-Car Time | What Happens Underneath |
| --- | --- | --- |
| **Cold boot** *(steady-state `mzb_w = 0`)* | **`~3.15 s`** *(live-proven with Mesa `24.0.9` tmpfs shader cache)* | Bare-metal Stage 1 (`~77 KiB`) boots `p4:/mzd-boot/os/` directly (`mzd_boot.target=os`) with **0 `boot1` writes** and **0 eMMC shader writes on Boot #2+**. |
| **Try from USB** | `~12 s` boot | Boots straight from USB into RAM: **0 bytes written** to internal storage. Unplug USB and restart to return to normal. |
| **First-time Install** *(creates `p3` RO + `p4` once)* | **`~1 min`** *(measured **`53.4 s`** on HW11 NA `74.00.324A`, `0.336 s` `relrs` shrink; projected `~1 min` on 4A/EU; read-only FAT32 USB stick `>= 256 MiB` free, zero scratch writes)* | Runs upfront read-only Storage Guards (`>= 11.0 V`) + SPI-NOR `mtd0..mtd3` allowlist preflight + read-only `relrs` dry-run shrink check, shrinks only unused `p1` slack **in place via Copy-on-Write (`relrs`)** above the regional `74.x` floor (`NA >= 920` / `4A >= 1,980` / `EU >= 2,415 MiB`), commits the 4-part MBR (`16 MiB` RO `p3` + `p4:/mzd-boot/os/`), verifies strict `1:1` `p1` volume integrity, populates `p3` + `p4`, and flashes `~77 KiB` Stage 1 in **`~2 s`**. **Factory car settings (`p2`) and Mazda's permanent factory bootloader chip are never touched.** |
| **Update or Switch** *(already installed)* | **`~10–25 s`** *(plus **`~2 s`** only when updating Stage 1 itself)* | Stages cleanly into `p4:/mzd-boot/os.next/`, SHA-256 verifies, performs a power-cut-safe 2-rename atomic swap (`os → os.prev`, `os.next → os`), and arms 3-strike trial in `MZB1 v2`; **0 Mazda `p1` / NAND writes**. |
| **Restore Factory** *(back to 100% bone-stock)* | **`~40 s`** *(measured **`37.1 s`** on HW11 NA `74.00.324A`, `0.287 s` `relrs` grow; **Zero USB required!**)* | Loads verified factory MBR + factory Sector 0 (or preserves live newer Stock Sector 0 if an official `.up` was applied) into RAM, restores `/dev/ffx00` Sector 0 **ONLY first** (`< 5 ms` atomic commit, so IBC immediately boots Stock independent of `p3`/`p4`), restores exact factory 2-part MBR, grows `p1` in place via Copy-on-Write (`relrs`) back to exact factory size + strict `1:1` verify, then scrubs `/dev/ffx00` tail & `boot1` (`EXT_CSD[179] = 0`) → **0 bytes different** from factory. |

> **Power-cut safety note:** Both first-time Install (`~1 min`) and Zero-USB Restore Factory (`~40 s`) finish well before Mazda's ~25-minute ACC auto-shutoff — just keep the car powered on while **`Do not turn off the car.`** is shown. *(Even if power ever does cut out, see [Section 5](#5-why-a-power-cut-still-cant-brick-your-car) — `relrs` CoW commits atomically and every checkpoint is idempotent.)*

---

## 4. Restore Factory (100% Bone-Stock, Zero USB & Zero Laptop Needed)

> [!IMPORTANT]
> **Always run `Restore Factory` BEFORE applying any official Mazda `.up` firmware update** (and never use `Restore Factory` just to update or switch custom systems — plug in the new USB drive instead). If an official `.up` was already applied while `mzd-boot` was installed, see [`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md#4-recovery-path-c-official-stock-mazda-connect-up-firmware-recovery-ultimate-fallback) for automatic post-`.up` self-repair and safe `Restore Factory`.

Use **Restore Factory** only when selling the car or returning completely to 100% bone-stock **Mazda Connect** (**0 bytes different** across every chip and partition: **no USB stick, laptop, special software, or serial cable needed**):

1. **Open `mzd-boot`:** **Hold `Back` while booting** — or choose **`Boot Options…`** / **`Restore Factory`** from Settings (which reboots cleanly in `~2 s` straight to Stage 2 `mzd-boot`; pressing **`Exit`** / **`Cancel`** performs an instant `WDOG1` reset straight back to your default system).
2. Select **`Restore Factory`** to open **`Restore Factory?`** (`Removes <Name> <Ver> and mzd-boot.`, `No USB required · ~40 sec`, with **`Cancel`** focused by default).
3. Confirm **`Restore Factory`** (requires `>= 11.0 V`) and keep the car on for **`~40 seconds`** while **`Restoring Factory`** displays live progress (**`Do not turn off the car.`**).
4. **What happens automatically in strict power-cut-safe order (`INV-05`):**
   1. Loads your verified `512 B` factory MBR (`p3:/mzd-boot/factory/mbr-factory.bin` or deterministic fallback reconstruction) and factory `/dev/ffx00` Sector 0 (or preserves live newer Stock Sector 0 if an official `.up` was applied) into RAM, dry-run verifies Stock hash + `p1` clean via `relrs`, and unmounts `p3`/`p4`.
   2. Atomically restores `/dev/ffx00` Sector 0 **ONLY first** (`< 5 ms`, no-op if already `FactoryStock`), so the car already boots native **Mazda Connect** directly off `/dev/ffx00` independent of `p3`/`p4`.
   3. Restores the exact `512 B` factory 2-partition MBR (`p1` expanded to factory sector count, `p3`/`p4` removed, `p2` untouched) and syncs the kernel partition table.
   4. Grows `mmcblk0p1` in place via Copy-on-Write (`relrs`) back to exact factory size and verifies strict `1:1` volume-to-partition integrity.
   5. Clears unused flash tail space past the live Stock window back to exact `0xFE` bytes, and scrubs `mmcblk0boot1` back to its exact recorded factory fill (`0x00` or `0xFF`, `PARTITION_ACCESS = 0`).
5. **`Restore Complete`** appears and restarts straight into **100% bone-stock Mazda Connect** (`3 s` auto-restart when Zero-USB, or unplug USB first and press **`OK`** if an installer USB stick was attached), with no leftover "empty bootloader" half-state and **0 bytes different** across every chip and partition.

---

## 5. Why a Power Cut Still Can't Brick Your Car

Every millisecond of first-time Install (`~1 min`), atomic single-slot OS Update/Switch (`~10–25 s`), and Zero-USB Restore Factory (`~40 s`) is designed to survive a sudden battery disconnect or ACC shutoff:

1. **Read-only preflight & Copy-on-Write atomic RelFS resize (`relrs`):** Before modifying a single byte on internal storage, `mzd-boot` passes all 4 read-only Storage Guards (`>= 11.0 V`), verifies the SPI-NOR allowlist, and runs a read-only `relrs` dry-run shrink check. During in-place shrink or grow, `relrs` writes all relocated data extents and rebuilt B-tree/metaroot blocks strictly into unused free blocks and flushes eMMC **before** atomically committing Block 0 — with **zero writes to your USB stick**.
2. **Power-cut-safe `INV-05` commit ordering & idempotent checkpoints (no fragile USB recovery journal):** Every step after Block 0 commit (Install: 4-part MBR → `p3`/`p4` → Stage 1 Sector 0 flip **last**; Restore Factory: `/dev/ffx00` Sector 0 revert **first** → 2-part factory MBR → `relrs` grow → tail & `boot1` scrub) is self-describing and idempotent. If power drops mid-Install or mid-Restore, Mazda Connect boots cleanly right away; plugging in any `.mzd` USB stick lets you finish Install or press **`Back`** → **`Restore Factory`** from the exact checkpoint.
3. **3-step Stock-first Stage 1 update rule (`1.85–2.06 s`):** When an update includes a different Stage 1 `mzd-stage1.bin`:
   - If your car already has the exact same Stage 1 SHA-256, internal boot flash (`/dev/ffx00`) is **skipped completely** (zero flash wear).
   - Otherwise, `mzd-boot` **(1)** flips Sector 0 back to factory **Mazda Connect** first (~1 ms), **(2)** writes and `BLKFLSBUF`-verifies the `~77 KiB` Stage 1 binary into unused tail space, and **(3)** flips Sector 0 to the new Stage 1 last (~1 ms): **`1.85–2.06 s` total** on real hardware. Even a power cut mid-flash lands straight in unmodified factory **Mazda Connect**!
4. **Unbreakable even from a broken custom system:** During daily driving, your installed rootfs (`p4:/mzd-boot/os/rootfs`) is mounted **read-only (`ro`)**, and Mazda's factory settings (`p2`), voice/media (`p1`), Stage 2 rescue (`p3`), and partition table (MBR) are unconditionally kernel-locked read-only forever (Patch `0010`). Even if a buggy system crashes or runs `rm -rf /`, holding **`Back`** while booting still opens standalone Stage 2 `mzd-boot` off `p3` cleanly.
5. **Ultimate nuclear fallback:** Because **Mazda's permanent factory bootloader chip** *(tech ref: SPI-NOR `mtd0..mtd8`)* and factory **Mazda Connect** kernel sectors are never overwritten, an official Mazda `.up` firmware update USB stick still restores factory **Mazda Connect** completely. See the step-by-step **[`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md)** guide for the full stage-by-stage power-cut matrix and all three recovery paths (idempotent retry, `Hold Back` → Zero-USB `Restore Factory`, and official `.up` recovery).

---

## Related Guides

- [`docs/SAFETY_AND_RELIABILITY.md`](SAFETY_AND_RELIABILITY.md): Deep engineering reference covering atomic 3-step `/dev/ffx00` cutover (`1.85 s` Stage 1), Linux `7.3.7` `0010` + Stage 1 write fences, honest verified hardware matrix, and DPS-150 bench power-cut receipts
- [`docs/FACTORY_RECOVERY.md`](FACTORY_RECOVERY.md): Stage-by-stage power-cut safety matrix, idempotent retry, `Hold Back` → Zero-USB `Restore Factory`, and official Mazda `.up` firmware recovery
- [`docs/ONBOARDING.md`](ONBOARDING.md): The 4 real-world stories, supported Gen-1 Mazda models, and complete storage footprint table
- [`docs/BUILD_AN_OS.md`](BUILD_AN_OS.md): Building & packing your own custom OS, regional `mmcblk0p4` space budgets, optional `install_tips`, and `GUEST_CAP_BOOT_UI` opt-out
- [`docs/HARDWARE_GUIDANCE.md`](HARDWARE_GUIDANCE.md): Protecting the soldered eMMC, Mesa `24.0.9` tmpfs shader cache, regional `mmcblk0p4` limits, and hardware stewardship
- [`boot/docs/os-bundle-contract.md`](../boot/docs/os-bundle-contract.md): Technical `.mzd` `manifest.toml` and `os/meta.toml` schema contract
