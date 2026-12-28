// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-brick removable SD/USB storage discovery, internal-flash guard, and
//! testable OS storage platform (`StoragePlatform`).
//!
//! Enforces Greenlight OS's non-negotiable hardware safety rule:
//! - NEVER write to internal NOR (`ecspi1`/`2008000`), NAND (`gpmi`/`00112000`/`112000.nand`/`mtd*`/`ubi*`/`ffx*`),
//!   eMMC (`usdhc3`/`2198000.mmc`, `usdhc4`/`219c000`, `device/type == "MMC"`), or eFuses (`ocotp`/`21bc000`).
//! - NEVER mutate `CMUBOOT` (`cmu-boot.toml`) boot partitions.
//! - Prefer removable SD/USB `p4` Data partition (`sda4` / `sdb4`, `ext4` `noatime,sync`
//!   per `docs/boot-spec.md`), falling back cleanly to mounted removable USB storage or
//!   pure `InMemory` mode on bench/simulator hosts.

mod classify;
mod discover;
mod path_guard;
mod platform;

pub use classify::{
    base_block_device, classify_device, find_mount_for_path, is_cmu_boot_partition,
    parse_proc_mounts, verify_mount_boundary_stat,
};
pub use discover::discover_storage;
pub use path_guard::{verify_removable_dir, verify_removable_dir_with_mode};
#[cfg(not(target_os = "linux"))]
pub use platform::HostStoragePlatform;
#[cfg(target_os = "linux")]
pub use platform::LinuxStoragePlatform;
pub use platform::{MockStoragePlatform, StorageOp, native_storage_platform};

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// Preferred mountpoint for the `p4` Data partition (`docs/boot-spec.md`).
pub const DEFAULT_DATA_MOUNT: &str = "/mnt/data";

/// Subdirectory inside a shared removable mount (e.g., `/mnt/usb`) holding persistent data.
pub const DATA_SUBDIR_NAME: &str = "greenlight-data";

/// Marker filename identifying a `CMUBOOT` boot partition (`docs/boot-spec.md`), which
/// persistence MUST never mutate.
pub const CMUBOOT_MARKER_FILE: &str = "cmu-boot.toml";

/// Default `vfat` mount options enforcing owner-only `0600` files and `0700` directories
/// so secret pairing keys are never world-readable on FAT32 USB/SD drives.
pub const VFAT_SECRET_MOUNT_OPTIONS: &str = "fmask=0177,dmask=0077,shortname=mixed,utf8";

/// Policy controlling which storage backends are permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoragePolicy {
    /// Production CMU mode: ONLY verified removable SD/USB block devices are allowed.
    /// Internal flash/eMMC/NAND/NOR and volatile tmpfs are rejected (falling back to InMemory).
    RemovableOnly,
    /// Desktop / integration test mode: allow writing to an explicitly configured directory
    /// without Linux `/proc/mounts` removable-block verification.
    ExplicitDirectory,
}

/// Access mode governing whether discovery may mutate/mount storage or must remain zero-write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AccessMode {
    /// Normal read/write operation: requires a writable mount and probes writability.
    #[default]
    ReadWrite,
    /// Read-only inspection or cold-boot restore: accepts RO removable mounts with ZERO writes
    /// (never calls `create_dir`, `probe_writable`, or auto-mount).
    ReadOnly,
    /// Fast ACC-OFF quiesce path: accepts ONLY already-mounted RW removable mounts with ZERO
    /// auto-mount, ZERO `probe_writable`, and ZERO directory creation.
    QuiesceFast,
}

/// Active storage mode reported by the persistence manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageMode {
    /// Persisting to a verified directory (removable SD/USB on CMU, or explicit test dir).
    Persistent {
        data_dir: PathBuf,
        mount_point: Option<PathBuf>,
        backing_device: Option<String>,
        fstype: Option<String>,
        read_only: bool,
        expected_st_dev: Option<u64>,
    },
    /// Running purely in RAM (no safe removable storage mounted, or bench/simulator mode).
    InMemory { reason: String },
}

impl StorageMode {
    pub fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent { .. })
    }

    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::Persistent {
                read_only: true,
                ..
            }
        )
    }

    pub fn data_dir(&self) -> Option<&Path> {
        match self {
            Self::Persistent { data_dir, .. } => Some(data_dir.as_path()),
            Self::InMemory { .. } => None,
        }
    }

    pub fn mount_point(&self) -> Option<&Path> {
        match self {
            Self::Persistent { mount_point, .. } => mount_point.as_deref(),
            Self::InMemory { .. } => None,
        }
    }

    pub fn expected_st_dev(&self) -> Option<u64> {
        match self {
            Self::Persistent {
                expected_st_dev, ..
            } => *expected_st_dev,
            Self::InMemory { .. } => None,
        }
    }
}

/// Safety classification of a backing block device or filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSafety {
    /// Verified removable USB/SD block device safe for Greenlight persistence.
    SafeRemovable,
    /// Internal CMU flash (NOR/NAND/eMMC/MTD/UBI/FlashFX/OCOTP) — STRICTLY FORBIDDEN.
    ForbiddenInternalFlash(String),
    /// Volatile RAM/pseudo filesystem (`tmpfs`, `ramfs`, `rootfs`, `squashfs`, `overlay`).
    VolatileRam(String),
    /// Cannot prove device is removable — fail closed under `StoragePolicy::RemovableOnly`.
    Unverified(String),
}

/// Parsed line from `/proc/mounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub device: String,
    pub mount_point: PathBuf,
    pub fstype: String,
    pub read_only: bool,
    pub options: String,
}

/// Metadata read from `/sys/block/<base>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SysBlockInfo {
    pub removable: Option<bool>,
    pub sysfs_target: Option<String>,
    /// Value of `/sys/block/<base>/device/type` (e.g. `"SD"` vs `"MMC"` for eMMC).
    pub device_type: Option<String>,
}

/// Mount flags preserved across `MS_REMOUNT` transitions (both RO and RW).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreservedMountFlags(u32);

impl PreservedMountFlags {
    pub const NOATIME: u32 = 1 << 0;
    pub const NODIRATIME: u32 = 1 << 1;
    pub const RELATIME: u32 = 1 << 2;
    pub const SYNCHRONOUS: u32 = 1 << 3;
    pub const NOSUID: u32 = 1 << 4;
    pub const NODEV: u32 = 1 << 5;
    pub const NOEXEC: u32 = 1 << 6;

    pub const fn noatime(self) -> bool {
        (self.0 & Self::NOATIME) != 0
    }

    pub const fn nodiratime(self) -> bool {
        (self.0 & Self::NODIRATIME) != 0
    }

    pub const fn relatime(self) -> bool {
        (self.0 & Self::RELATIME) != 0
    }

    pub const fn synchronous(self) -> bool {
        (self.0 & Self::SYNCHRONOUS) != 0
    }

    pub const fn nosuid(self) -> bool {
        (self.0 & Self::NOSUID) != 0
    }

    pub const fn nodev(self) -> bool {
        (self.0 & Self::NODEV) != 0
    }

    pub const fn noexec(self) -> bool {
        (self.0 & Self::NOEXEC) != 0
    }

    /// Parse preserved mount flags from a `/proc/mounts` comma-separated options field.
    pub fn from_proc_options(opts: &str) -> Self {
        let mut bits = 0u32;
        for tok in opts.split(',') {
            bits |= match tok {
                "noatime" => Self::NOATIME,
                "nodiratime" => Self::NODIRATIME,
                "relatime" => Self::RELATIME,
                "sync" => Self::SYNCHRONOUS,
                "nosuid" => Self::NOSUID,
                "nodev" => Self::NODEV,
                "noexec" => Self::NOEXEC,
                _ => 0,
            };
        }
        Self(bits)
    }

    /// Merge two flag sets (union).
    pub const fn merge(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Extract preserved flags from Linux `statvfs::f_flag`.
    #[cfg(target_os = "linux")]
    pub fn from_statvfs_flags(f_flag: libc::c_ulong) -> Self {
        let mut bits = 0u32;
        if (f_flag & libc::MS_NOATIME) != 0 {
            bits |= Self::NOATIME;
        }
        if (f_flag & libc::MS_NODIRATIME) != 0 {
            bits |= Self::NODIRATIME;
        }
        if (f_flag & libc::MS_RELATIME) != 0 {
            bits |= Self::RELATIME;
        }
        if (f_flag & libc::MS_SYNCHRONOUS) != 0 {
            bits |= Self::SYNCHRONOUS;
        }
        if (f_flag & libc::MS_NOSUID) != 0 {
            bits |= Self::NOSUID;
        }
        if (f_flag & libc::MS_NODEV) != 0 {
            bits |= Self::NODEV;
        }
        if (f_flag & libc::MS_NOEXEC) != 0 {
            bits |= Self::NOEXEC;
        }
        Self(bits)
    }

    /// Convert to Linux `mount(2)` bitmask.
    #[cfg(target_os = "linux")]
    pub fn to_linux_flags(self) -> libc::c_ulong {
        let mut out: libc::c_ulong = 0;
        if self.noatime() {
            out |= libc::MS_NOATIME;
        }
        if self.nodiratime() {
            out |= libc::MS_NODIRATIME;
        }
        if self.relatime() && !self.noatime() {
            out |= libc::MS_RELATIME;
        }
        if self.synchronous() {
            out |= libc::MS_SYNCHRONOUS;
        }
        if self.nosuid() {
            out |= libc::MS_NOSUID;
        }
        if self.nodev() {
            out |= libc::MS_NODEV;
        }
        if self.noexec() {
            out |= libc::MS_NOEXEC;
        }
        out
    }
}

/// Return filesystem-specific mount data string (`vfat` gets owner-only `0600`/`0700` masks).
pub fn mount_options_for_fstype(fstype: &str) -> Option<&'static str> {
    if fstype.eq_ignore_ascii_case("vfat") {
        Some(VFAT_SECRET_MOUNT_OPTIONS)
    } else {
        None
    }
}

/// Storage / mount / quiesce errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    ForbiddenDevice(String),
    MountFailed(String),
    SyncFailed(String),
    RemountFailed(String),
    Io(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenDevice(s) => write!(f, "forbidden internal/unsafe device: {s}"),
            Self::MountFailed(s) => write!(f, "mount failed: {s}"),
            Self::SyncFailed(s) => write!(f, "filesystem sync failed: {s}"),
            Self::RemountFailed(s) => write!(f, "remount failed: {s}"),
            Self::Io(s) => write!(f, "storage I/O error: {s}"),
        }
    }
}

impl std::error::Error for StorageError {}

/// Testable OS abstraction for mount discovery, `/sys/block` inspection, `syncfs`, and remounting.
pub trait StoragePlatform: Send {
    fn read_proc_mounts(&self) -> io::Result<String>;
    fn inspect_sys_block(&self, base_dev: &str) -> SysBlockInfo;
    fn device_exists(&self, dev_path: &Path) -> bool;

    /// Canonicalize a `/dev/...` device node path (resolves `/dev/disk/by-*` symlinks on Linux).
    fn resolve_device_path(&self, dev_path: &Path) -> PathBuf {
        dev_path.to_path_buf()
    }

    /// Verify that `mount_point` is an active mountpoint boundary (`stat(mp).st_dev != stat(mp/..).st_dev` on Linux).
    fn verify_mount_boundary(&self, mount_point: &Path) -> Result<(), StorageError>;

    fn mount_removable(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError>;
    fn mount_removable_ro(
        &mut self,
        dev_path: &Path,
        mount_point: &Path,
        fstype: &str,
    ) -> Result<(), StorageError>;
    fn umount(&mut self, mount_point: &Path) -> Result<(), StorageError>;
    fn sync_filesystem(&mut self, dir: &Path) -> Result<(), StorageError>;
    fn remount_read_only(&mut self, mount_point: &Path) -> Result<(), StorageError>;
    fn remount_read_write(&mut self, mount_point: &Path) -> Result<(), StorageError>;
}

/// Configuration for automatic removable data partition discovery.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    pub policy: StoragePolicy,
    pub access_mode: AccessMode,
    /// Optional explicit directory (e.g. from `--data-dir` or `MZD_DATA_DIR`).
    pub explicit_dir: Option<PathBuf>,
    /// Existing mountpoints checked in priority order under `RemovableOnly`.
    pub candidate_mounts: Vec<PathBuf>,
    /// Legacy auto-mount flag retained strictly for API compatibility (always ignored; Greenlight
    /// mounts removable storage explicitly via `LiveUsbStore` only).
    pub allow_auto_mount: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            policy: StoragePolicy::RemovableOnly,
            access_mode: AccessMode::ReadWrite,
            explicit_dir: None,
            candidate_mounts: vec![PathBuf::from(DEFAULT_DATA_MOUNT)],
            allow_auto_mount: false,
        }
    }
}
