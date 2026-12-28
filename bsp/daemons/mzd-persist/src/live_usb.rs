// SPDX-License-Identifier: GPL-3.0-or-later
//! On-Demand ACC-OFF-Safe FAT32 Live-USB Persistence (`LiveUsbStore`).
//!
//! Enables a plain 1-partition FAT32 Live USB stick ("Live CD" try-it-out mode, zero
//! repartitioning required) to persist Wi-Fi PSK, BlueZ pairings, CarPlay/HomeKit keys,
//! and user settings across ignition cycles without EVER leaving FAT32 mounted read-write:
//!
//! 1. **Zero-Brick Hardware Guards:**
//!    - Under [`LiveUsbPolicy::HardwareLiveUsbOnly`], ONLY verified removable `/dev/sd*` USB
//!      block devices (`classify_device(..., "vfat", &sys) == SafeRemovable`) containing BOTH
//!      regular non-symlink boot markers (`cmu-boot.toml` AND `mzd-carrier`, or legacy
//!      `greenlight-boot`) are accepted.
//!    - Internal NOR (`ecspi1`), NAND (`gpmi`/`mtd*`/`ubi*`/`ffx*`), eMMC (`usdhc3`/`mmcblk*`/
//!      `boot0`/`boot1`/`rpmb`), and eFuses (`ocotp`) are strictly rejected fail-closed.
//!    - Writes are strictly confined to `<usb>/greenlight-data/` and `<usb>/mzd-vault.bin`;
//!      `zImage`, `boot/`, `mzd-carrier`, `cmu-boot.toml`, and user media files are NEVER touched.
//! 2. **99.99% Unmounted (ACC-OFF `+0.41 s` Power-Cut Safe):**
//!    - Every read or coalesced write burst executes under a shared cross-process kernel
//!      `flock(2)` lock (`/run/mzd-init/usb-fat32.lock`) coordinated across `/init`,
//!      `mzd-persist`, `mzdd`, `settle-boot.sh`, and `drive-diag.sh`.
//!    - Mounts (`ro` for boot restore; `rw,sync,noatime,nosuid,nodev,noexec,fmask=0177,dmask=0077`)
//!      at dedicated mountpoint `/mnt/liveusb`, performs atomic `.tmp -> fsync -> rename` updates,
//!      runs `syncfs`, remounts RO, and unconditionally unmounts via an RAII Drop guard so the
//!      FAT32 dirty bit is cleared after every save.
//! 3. **Pure-Rust `GLV1` Stage-1 RAM Vault Refresh:**
//!    - Keeps `<usb>/mzd-vault.bin` (`<8 KiB` `GLV1` binary format byte-identical to
//!      `mzd-carrier vault-pack`) synchronized on every burst so Stock 3.0.35 stages keys
//!      straight into `0x37ff2000` at `T = 0` on the next ignition cycle.
//!    - Guards against accidental empty-boot clobber while allowing explicit pairing shrink
//!      (`allow_vault_shrink = true`) on **Forget** / **Clear All Pairings** so forgotten iPhones
//!      never resurrect on reboot.

mod glv1;
mod glv1_refresh;
mod lock;
mod read_ops;
mod shader;
#[cfg(test)]
mod tests;
mod write_ops;

pub use lock::{
    UsbFat32Lock, read_live_usb_device_file, validate_live_usb_device_path, verify_live_usb_markers,
};

use crate::integrity::{IntegrityError, open_dir_nofollow};
use crate::manager::LoadStatus;
use crate::schema::{CarPlayPairingRegistry, UserSettings};
use crate::shader_archive::{GLM1_HEADER_LEN, GLM1_MAX_PAYLOAD_CAP, ShaderCacheOutcome};
use crate::storage::{
    DeviceSafety, StorageError, StoragePlatform, base_block_device, classify_device,
};
use crate::vault::{VaultBinding, VaultError, VaultKind, VaultRestoreOutcome, VaultSyncOutcome};
use lock::{LiveUsbMountGuard, ensure_mount_point_dir};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Runtime file written by `/init` with the verified removable FAT32 Live-USB device (e.g. `/dev/sda1`).
pub const DEFAULT_LIVE_USB_DEV_FILE: &str = "/run/mzd-init/live-usb-dev";

/// Dedicated transient mountpoint for on-demand FAT32 Live-USB persistence bursts.
pub const DEFAULT_LIVE_USB_MOUNT: &str = "/mnt/liveusb";

/// Shared cross-process `flock(2)` file serializing ALL mounts/unmounts of the FAT32 Live-USB.
pub const DEFAULT_USB_FAT32_LOCK_FILE: &str = "/run/mzd-init/usb-fat32.lock";

/// Secondary Live-USB boot marker required alongside `cmu-boot.toml` (fail-closed against user media).
pub const LIVE_USB_BOOT_BIN_MARKER: &str = "mzd-carrier";

/// Legacy secondary Live-USB boot marker accepted read-only for pre-migration media.
pub const LEGACY_LIVE_USB_BOOT_BIN_MARKER: &str = "greenlight-boot";

/// Filename of the pre-packed `<8 KiB` `GLV1` Stage-1 RAM vault cache at the FAT32 root.
pub const LIVE_USB_VAULT_CACHE_FILENAME: &str = "mzd-vault.bin";

/// Legacy Stage-1 RAM vault cache filename accepted read-only for pre-migration media.
pub const LEGACY_LIVE_USB_VAULT_CACHE_FILENAME: &str = "greenlight-vault.bin";

/// Plain-text Wi-Fi PSK mirror inside `<usb>/greenlight-data/`.
pub const LIVE_USB_WIFI_PSK_FILENAME: &str = "wifi_psk";

/// Plain-text POSIX timezone mirror inside `<usb>/greenlight-data/`.
pub const LIVE_USB_TIMEZONE_FILENAME: &str = "timezone";

/// Plain-text most-recently-paired iPhone Bluetooth MAC mirror inside `<usb>/greenlight-data/`.
pub const LIVE_USB_LAST_BT_MAC_FILENAME: &str = "last_paired_iphone_mac";

/// Bounded `GLM1` Mesa 24.0.9 `etnaviv` warm shader cache archive inside `<usb>/greenlight-data/`.
pub const LIVE_USB_SHADER_CACHE_FILENAME: &str = "mesa-shader-cache.glm1";

/// Maximum permitted on-disk size of `<usb>/greenlight-data/mesa-shader-cache.glm1` (`512 KiB + 32 B`).
pub const LIVE_USB_SHADER_CACHE_MAX_FILE_BYTES: u64 =
    (GLM1_HEADER_LEN + GLM1_MAX_PAYLOAD_CAP) as u64;

/// Default lock acquisition timeout for normal runtime/boot operations.
pub const DEFAULT_USB_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounded lock acquisition timeout during Mazda Gen-1's `0.41 s` ACC-OFF power-cut window.
pub const ACC_OFF_USB_LOCK_TIMEOUT: Duration = Duration::from_millis(180);

/// Wire format constants matching `boot/crates/mzd-carrier/src/vault.rs` (`GLV1`, 8 KiB max).
pub const GLV1_MAGIC: [u8; 4] = *b"GLV1";
pub const GLV1_VERSION: u16 = 1;
pub const GLV1_HEADER_LEN: usize = 16;
pub const GLV1_MAX_HANDOFF_BYTES: usize = 8 * 1024;
pub const GLV1_MAX_PAYLOAD_BYTES: usize = GLV1_MAX_HANDOFF_BYTES - GLV1_HEADER_LEN;
pub const GLV1_MAX_ENTRIES: usize = 128;
pub const GLV1_MAX_PATH_LEN: usize = 192;

/// Policy governing how [`LiveUsbStore`] accesses the FAT32 Live-USB root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveUsbPolicy {
    /// Production CMU mode: strictly validates removable `/dev/sd*` via `StoragePlatform`
    /// (`SafeRemovable`), mounts transient RO/RW at `mount_point`, verifies mount boundary and
    /// Live-USB markers (`cmu-boot.toml` + `mzd-carrier`), and unconditionally unmounts.
    HardwareLiveUsbOnly,
    /// Unit / integration test mode: operates directly on an explicitly supplied mock FAT32 root
    /// directory while STILL acquiring `UsbFat32Lock`, verifying Live-USB markers (`cmu-boot.toml`
    /// + `mzd-carrier`), and preserving all zero-clobber & atomic write invariants.
    ExplicitRootDir,
}

/// Errors produced by [`LiveUsbStore`] and [`UsbFat32Lock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveUsbError {
    ForbiddenDevice(String),
    MissingBootMarkers(String),
    LockTimeout { path: PathBuf, timeout_ms: u64 },
    SymlinkRejected(PathBuf),
    Storage(StorageError),
    Integrity(IntegrityError),
    Vault(VaultError),
    Validation(String),
    Io { path: PathBuf, source: String },
}

impl fmt::Display for LiveUsbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenDevice(s) => write!(f, "forbidden/non-removable live-USB device: {s}"),
            Self::MissingBootMarkers(s) => write!(f, "live-USB boot markers missing/invalid: {s}"),
            Self::LockTimeout { path, timeout_ms } => write!(
                f,
                "timed out after {timeout_ms} ms waiting for shared FAT32 lock {}",
                path.display()
            ),
            Self::SymlinkRejected(p) => write!(f, "symlink rejected at {}", p.display()),
            Self::Storage(e) => write!(f, "{e}"),
            Self::Integrity(e) => write!(f, "{e}"),
            Self::Vault(e) => write!(f, "{e}"),
            Self::Validation(s) => write!(f, "validation error: {s}"),
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for LiveUsbError {}

impl From<StorageError> for LiveUsbError {
    fn from(e: StorageError) -> Self {
        Self::Storage(e)
    }
}

impl From<IntegrityError> for LiveUsbError {
    fn from(e: IntegrityError) -> Self {
        Self::Integrity(e)
    }
}

impl From<VaultError> for LiveUsbError {
    fn from(e: VaultError) -> Self {
        Self::Vault(e)
    }
}

/// Outcome of refreshing `<usb>/mzd-vault.bin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveUsbVaultCacheOutcome {
    Written { bytes: usize, entries: usize },
    Unchanged { bytes: usize, entries: usize },
    Removed,
    SkippedEmpty,
    RefusedClobber,
}

/// State loaded from a read-only burst of `<usb>/greenlight-data/`.
#[derive(Debug, Clone)]
pub struct LiveUsbLoadedState {
    pub settings: UserSettings,
    pub settings_gen: u64,
    pub settings_status: LoadStatus,
    pub pairings: CarPlayPairingRegistry,
    pub pairings_gen: u64,
    pub pairings_status: LoadStatus,
    pub wifi_psk: Option<String>,
    pub timezone: Option<String>,
    pub last_bt_mac: Option<String>,
    pub has_vault_cache: bool,
}

/// Summary returned by [`LiveUsbStore::restore_runtime_ro`].
#[derive(Debug, Clone)]
pub struct LiveUsbRestoreSummary {
    pub vault_outcomes: Vec<VaultRestoreOutcome>,
    pub wifi_psk_restored: bool,
    pub timezone_restored: Option<String>,
    pub last_bt_mac_restored: Option<String>,
    pub used_vault_cache_fallback: bool,
    pub shader_cache: ShaderCacheOutcome,
}

/// Coalesced set of mutations executed in a SINGLE on-demand FAT32 mount -> write -> syncfs -> umount burst.
#[derive(Debug, Clone)]
pub struct LiveUsbBurstRequest {
    pub settings: Option<(UserSettings, u64)>,
    pub pairings: Option<(CarPlayPairingRegistry, u64)>,
    pub ensure_wifi_psk: bool,
    pub vaults_to_clear: Vec<VaultKind>,
    pub vaults_to_sync: Vec<VaultBinding>,
    /// Optional `(shader_dir, mesa_build_id)` to persist into `<usb>/greenlight-data/mesa-shader-cache.glm1`
    /// (bounded to `512 KiB`, skipped with zero FAT32 wear when intact & unchanged).
    pub shader_cache: Option<(PathBuf, String)>,
    /// Set `true` on explicit **Forget** / **Clear All Pairings** so `mzd-vault.bin`
    /// cleanly shrinks/drops removed keys while accidental empty boots remain protected.
    pub allow_vault_shrink: bool,
    pub lock_timeout: Duration,
}

impl Default for LiveUsbBurstRequest {
    fn default() -> Self {
        Self {
            settings: None,
            pairings: None,
            ensure_wifi_psk: false,
            vaults_to_clear: Vec::new(),
            vaults_to_sync: Vec::new(),
            shader_cache: None,
            allow_vault_shrink: false,
            lock_timeout: DEFAULT_USB_LOCK_TIMEOUT,
        }
    }
}

/// Result of a single [`LiveUsbStore::commit_burst_rw`] cycle.
#[derive(Debug, Clone)]
pub struct LiveUsbBurstOutcome {
    pub settings_gen: Option<u64>,
    pub pairings_gen: Option<u64>,
    pub wifi_psk: Option<String>,
    pub wifi_psk_generated: bool,
    pub cleared_vaults: Vec<VaultKind>,
    pub synced_vaults: Vec<VaultSyncOutcome>,
    pub vault_cache: LiveUsbVaultCacheOutcome,
    pub shader_cache: ShaderCacheOutcome,
}

/// On-demand FAT32 Live-USB persistence coordinator.
///
/// Never holds a FAT32 mount open between calls: every operation acquires [`UsbFat32Lock`],
/// verifies removable device safety + Live-USB boot markers, mounts briefly, executes strictly
/// under `<usb>/greenlight-data/` and `<usb>/mzd-vault.bin`, flushes, and unmounts on Drop.
#[derive(Debug, Clone)]
pub struct LiveUsbStore {
    target: PathBuf,
    mount_point: PathBuf,
    lock_file: PathBuf,
    policy: LiveUsbPolicy,
}

impl LiveUsbStore {
    /// Construct a validated handle for a Live-USB persistence target (performs ZERO mount/disk I/O).
    ///
    /// - Under [`LiveUsbPolicy::HardwareLiveUsbOnly`]: `target` MUST be a canonical `/dev/sd*` node.
    /// - Under [`LiveUsbPolicy::ExplicitRootDir`]: `target` is the mock FAT32 root directory.
    pub fn open(
        target: impl Into<PathBuf>,
        mount_point: impl Into<PathBuf>,
        lock_file: impl Into<PathBuf>,
        policy: LiveUsbPolicy,
    ) -> Result<Self, LiveUsbError> {
        let target = target.into();
        let mount_point = mount_point.into();
        let lock_file = lock_file.into();
        match policy {
            LiveUsbPolicy::HardwareLiveUsbOnly => {
                let _ = validate_live_usb_device_path(&target)?;
                if mount_point.as_os_str().is_empty() {
                    return Err(LiveUsbError::Validation(
                        "live-USB mount point must not be empty".to_string(),
                    ));
                }
            }
            LiveUsbPolicy::ExplicitRootDir => {
                if target.as_os_str().is_empty() {
                    return Err(LiveUsbError::Validation(
                        "explicit live-USB root dir must not be empty".to_string(),
                    ));
                }
            }
        }
        Ok(Self {
            target,
            mount_point,
            lock_file,
            policy,
        })
    }

    pub fn target(&self) -> &Path {
        &self.target
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    pub fn lock_file(&self) -> &Path {
        &self.lock_file
    }

    pub fn policy(&self) -> LiveUsbPolicy {
        self.policy
    }

    /// Execute a closure with the FAT32 Live-USB mounted (RO or RW) under `UsbFat32Lock`,
    /// guaranteeing unmount + lock release on EVERY return path.
    pub(super) fn with_mounted<T, F>(
        &self,
        platform: &mut dyn StoragePlatform,
        read_write: bool,
        lock_timeout: Duration,
        f: F,
    ) -> Result<T, LiveUsbError>
    where
        F: FnOnce(&Path, u64) -> Result<T, LiveUsbError>,
    {
        let lock = UsbFat32Lock::acquire(&self.lock_file, lock_timeout)?;

        match self.policy {
            LiveUsbPolicy::ExplicitRootDir => {
                let (_, root_dev) = open_dir_nofollow(&self.target, None)?;
                verify_live_usb_markers(&self.target, root_dev)?;
                let out = f(&self.target, root_dev)?;
                if read_write {
                    let _ = platform.sync_filesystem(&self.target);
                }
                drop(lock);
                Ok(out)
            }
            LiveUsbPolicy::HardwareLiveUsbOnly => {
                if let Ok(meta) = fs::symlink_metadata(&self.target)
                    && meta.file_type().is_symlink()
                {
                    return Err(LiveUsbError::SymlinkRejected(self.target.clone()));
                }
                let resolved = platform.resolve_device_path(&self.target);
                let resolved_str = validate_live_usb_device_path(&resolved)?;
                if !platform.device_exists(&resolved) {
                    return Err(LiveUsbError::Storage(StorageError::MountFailed(format!(
                        "live-USB device {} is not present",
                        resolved.display()
                    ))));
                }
                let base = base_block_device(&resolved_str).ok_or_else(|| {
                    LiveUsbError::ForbiddenDevice(format!(
                        "unable to derive base block device for `{resolved_str}`"
                    ))
                })?;
                let sys = platform.inspect_sys_block(&base);
                match classify_device(&resolved_str, "vfat", &sys) {
                    DeviceSafety::SafeRemovable => {}
                    DeviceSafety::ForbiddenInternalFlash(reason)
                    | DeviceSafety::VolatileRam(reason)
                    | DeviceSafety::Unverified(reason) => {
                        return Err(LiveUsbError::ForbiddenDevice(reason));
                    }
                }

                ensure_mount_point_dir(&self.mount_point)?;
                if read_write {
                    platform.mount_removable(&resolved, &self.mount_point, "vfat")?;
                } else {
                    platform.mount_removable_ro(&resolved, &self.mount_point, "vfat")?;
                }

                // Arm RAII guard immediately after mount succeeds so every error path unmounts cleanly.
                let mut guard = LiveUsbMountGuard {
                    platform,
                    mount_point: self.mount_point.clone(),
                    read_write,
                    synced: false,
                    mounted: true,
                    _lock: lock,
                };

                guard.platform.verify_mount_boundary(&guard.mount_point)?;
                let (_, root_dev) = open_dir_nofollow(&guard.mount_point, None)?;
                verify_live_usb_markers(&guard.mount_point, root_dev)?;

                let result = f(&guard.mount_point, root_dev)?;
                if read_write {
                    guard.sync_now()?;
                }
                drop(guard);
                Ok(result)
            }
        }
    }

    /// Read settings, pairings, Wi-Fi PSK, timezone, and last BT MAC in a single RO burst (`<20 ms`).
    pub fn load_state_ro(
        &self,
        platform: &mut dyn StoragePlatform,
    ) -> Result<LiveUsbLoadedState, LiveUsbError> {
        self.load_state_and_shaders_ro(platform, None)
            .map(|(state, _)| state)
    }

    /// Ensure a persistent per-car CSPRNG Wi-Fi WPA2-PSK exists on the Live-USB:
    /// - Fast RO check first (ZERO FAT32 RW mounts on Boot #2+ when PSK & vault cache exist).
    /// - On Boot #1 (absent PSK), executes ONE brief RW burst to persist `greenlight-data/wifi_psk`,
    ///   `greenlight-data/carplay_pairings.glp`, and `mzd-vault.bin`, then immediately unmounts.
    pub fn ensure_wifi_psk(
        &self,
        platform: &mut dyn StoragePlatform,
    ) -> Result<(String, bool), LiveUsbError> {
        let ro = self.load_state_ro(platform)?;
        if let Some(psk) = ro.wifi_psk
            && ro.has_vault_cache
        {
            return Ok((psk, false));
        }
        let burst = self.commit_burst_rw(
            platform,
            &LiveUsbBurstRequest {
                ensure_wifi_psk: true,
                ..LiveUsbBurstRequest::default()
            },
        )?;
        let psk = burst.wifi_psk.ok_or_else(|| {
            LiveUsbError::Validation("ensure_wifi_psk burst returned no passphrase".to_string())
        })?;
        Ok((psk, burst.wifi_psk_generated))
    }
}
