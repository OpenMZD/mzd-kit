// SPDX-License-Identifier: GPL-3.0-or-later
//! USB `.mzd` OS bundle info builder.

#![forbid(unsafe_code)]

use crate::state::{TwoStageBundleInfo, UsbBundleInfo};
use mzd_boot_kexec::kexec::VerifiedBundleReport;
use std::path::PathBuf;

/// Single-source builder converting a verified `.mzd` [`VerifiedBundleReport`] into
/// [`UsbBundleInfo`], populating bootloader metadata, inline `install_tips`, and upfront rootfs
/// extractability while holding zero open file handles.
pub fn build_usb_bundle_info_from_report(
    bundle_path: PathBuf,
    rep: VerifiedBundleReport,
) -> UsbBundleInfo {
    let two_stage = match (
        rep.stage1_bin_sha256,
        rep.stage1_version,
        rep.stage2_overlay_sha256,
    ) {
        (Some(s1_sha), Some(s1_ver), Some(s2_sha)) => Some(TwoStageBundleInfo {
            stage1_bin_sha256: s1_sha,
            stage1_version: s1_ver,
            stage2_overlay_sha256: s2_sha,
            slot_initramfs_sha256: rep.slot_initramfs_sha256,
        }),
        _ => None,
    };
    UsbBundleInfo {
        bundle_path,
        id: rep.id,
        name: rep.name,
        version: rep.version,
        kernel_sha256: rep.kernel_sha256,
        dtb_sha256: rep.dtb_sha256,
        initramfs_sha256: rep.initramfs_sha256,
        two_stage,
        cmdline: rep.cmdline,
        bundled_mzd_boot_sha256: rep.mzd_boot_payload_sha256,
        bundled_mzd_boot_version: rep.mzd_boot_version,
        install_tips: rep.install_tips,
        rootfs_install_error: rep.initramfs_install_error,
    }
}
