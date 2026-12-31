// SPDX-License-Identifier: GPL-3.0-or-later
//! Canonical schema v1 `cmu-boot.toml` types, parser, validator, and serializer
//! re-exported directly from [`mzd_boot_kexec::manifest`].

pub use mzd_boot_kexec::manifest::{
    BootManifest, DEFAULT_MANIFEST_FILENAME, DEFAULT_MAX_UNSETTLED_BOOTS, EscapeHatch, KexecMode,
    MANIFEST_SCHEMA_V1, MAX_MANIFEST_BYTES, MAX_UNSETTLED_BOOTS_LIMIT, ManifestError, PayloadKind,
    SafeRelPath, SafetyPolicy, Sha256Manifest,
};
