// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-safe Commander-only state machine for `mzd-boot` (Screens 1..10, Path A).
//!
//! Strictly matches the approved minimalist monochrome visual spec:
//! - Standard `Cancel`-default 2-step confirmation screens (never accidental destructive clicks)
//! - Mazda physical `★` Favorites button (`VIP 0x00a9`, legacy `0x00b6`) toggles power-on default OS (`Custom`/`Stock`)
//! - Option 2A live USB/SD scratch gate (`>= 3 GiB` writable) on `ConfirmUninstall`
//! - Clean 2-row `Cancel` / `Install` confirmation with `Install <Name>?` title and quiet `mzd-boot` version transition note
//! - Live USB hotplug keeps `Restore Factory` visible
//! - Calm progress screens with real `%`, dynamic ETA, and ACC-shutoff guidance lock all inputs

#![forbid(unsafe_code)]

mod bench_stdin;
mod hotplug;
mod identity;
mod machine;
#[cfg(test)]
mod tests;
mod transitions;
mod types;

pub use bench_stdin::{parse_stdin_key_byte, BenchStdinDecoder, BENCH_STDIN_ESC_TIMEOUT};
pub use identity::{
    compute_upgrade_sha_transition, format_eta_secs, format_os_label, is_same_os_identity,
    sanitize_error_detail, sanitize_os_label, sanitize_os_name, sanitize_os_version, short_sha8,
    split_os_name_version, DEFAULT_COMPLETE_AUTO_RESTART_S, DEFAULT_INSTALLED_NAME,
    DEFAULT_RECOVERY_COUNTDOWN_S, DEFAULT_UNNAMED_OS, DEFAULT_USB_NAME, MAX_DISPLAY_LABEL_LEN,
    MAX_ERROR_DETAIL_LEN,
};
pub use machine::MenuState;
pub use types::{
    CompleteKind, DefaultOsChoice, ErrorScreenKind, InitialScreen, InstallPolicy, MainMenuItem,
    MenuAction, MenuInput, ProgressKind, ProgressStep, ReturnScreen, ScratchIssue, ScratchMedia,
    Screen, TwoStageBundleInfo, UsbBundleInfo, UsbPickerIntent, FIRST_INSTALL_STEPS, INSTALL_STEPS,
    UNINSTALL_STEPS, UPGRADE_STEPS, USB_MUTATION_PRESS_INHIBIT,
};
