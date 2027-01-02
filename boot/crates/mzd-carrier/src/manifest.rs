// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical `.mzd` bundle `manifest.toml` (schema v2) types, parser, validator, and serializer
//! re-exported directly from [`mzd_boot_kexec::manifest`].

pub use mzd_boot_kexec::manifest::{
    BUNDLE_MANIFEST_FILENAME, BootManifest, DEFAULT_MAX_UNSETTLED_BOOTS, EscapeHatch, KexecMode,
    MANIFEST_SCHEMA_V2, MAX_MANIFEST_BYTES, MAX_UNSETTLED_BOOTS_LIMIT, ManifestError, PayloadKind,
    SafeRelPath, SafetyPolicy, Sha256Manifest,
};
