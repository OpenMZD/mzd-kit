// SPDX-License-Identifier: GPL-3.0-or-later
//! Crate/module specifications extracted by `xtask/src/rust_sdk_doc/` into `docs/RUST_SDK.md`.

use std::fs;
use std::path::Path;

pub(super) struct ModuleSpec {
    pub(super) title: &'static str,
    pub(super) display_path: &'static str,
    pub(super) files: &'static [&'static str],
}

impl ModuleSpec {
    const fn single(title: &'static str, file: &'static str) -> Self {
        Self {
            title,
            display_path: file,
            files: &[],
        }
    }

    pub(super) fn read_files(&self, src_root: &Path) -> Result<Vec<(String, String)>, String> {
        let rels: &[&str] = if self.files.is_empty() {
            std::slice::from_ref(&self.display_path)
        } else {
            self.files
        };
        let mut out = Vec::with_capacity(rels.len());
        for rel in rels {
            let full = src_root.join(rel);
            let content = fs::read_to_string(&full)
                .map_err(|e| format!("failed to read {}: {e}", full.display()))?;
            out.push(((*rel).to_string(), content));
        }
        Ok(out)
    }
}

pub(super) struct CrateSpec {
    pub(super) crate_name: &'static str,
    pub(super) src_root: &'static str,
    pub(super) modules: &'static [ModuleSpec],
}

pub(super) const PROTOCOL_SPEC: CrateSpec = CrateSpec {
    crate_name: "mzd_protocol",
    src_root: "sdk/crates/mzd-protocol/src",
    modules: &[
        ModuleSpec::single("mzd_protocol (crate root)", "lib.rs"),
        ModuleSpec {
            title: "mzd_protocol::shm",
            display_path: "shm/",
            files: &["shm/mod.rs", "shm/io.rs"],
        },
        ModuleSpec {
            title: "mzd_protocol::input",
            display_path: "input/",
            files: &["input/mod.rs", "input/socket.rs"],
        },
        ModuleSpec {
            title: "mzd_protocol::hal",
            display_path: "hal/",
            files: &[
                "hal/header.rs",
                "hal/capabilities.rs",
                "hal/settings_key.rs",
                "hal/hello.rs",
                "hal/time_usb.rs",
                "hal/eco.rs",
                "hal/body_clock.rs",
                "hal/safety_caps.rs",
                "hal/chassis.rs",
                "hal/hud_warnings.rs",
                "hal/maintenance.rs",
                "hal/messages.rs",
                "hal/codec_frame.rs",
                "hal/transport.rs",
            ],
        },
        ModuleSpec::single("mzd_protocol::layer1_ext", "layer1_ext.rs"),
        ModuleSpec::single("mzd_protocol::dmabuf", "dmabuf.rs"),
        ModuleSpec::single("mzd_protocol::display_shm", "display_shm.rs"),
        ModuleSpec::single("mzd_protocol::time_helper", "time_helper.rs"),
        ModuleSpec::single("mzd_protocol::tlv", "tlv.rs"),
        ModuleSpec::single("mzd_protocol::catalog", "catalog.rs"),
    ],
};

pub(super) const DISPLAY_SPEC: CrateSpec = CrateSpec {
    crate_name: "mzd_display",
    src_root: "sdk/crates/mzd-display/src",
    modules: &[
        ModuleSpec {
            title: "mzd_display::display",
            display_path: "display/",
            files: &["display/mod.rs"],
        },
        ModuleSpec {
            title: "mzd_display::gl",
            display_path: "gl/",
            files: &["gl/mod.rs", "gl/direct_overlay.rs"],
        },
        ModuleSpec {
            title: "mzd_display::yield_ctrl",
            display_path: "yield_ctrl/",
            files: &["yield_ctrl/mod.rs"],
        },
        ModuleSpec::single("mzd_display::drm_common", "drm_common.rs"),
        ModuleSpec::single("mzd_display::error", "error.rs"),
    ],
};

pub(super) const DMABUF_SPEC: CrateSpec = CrateSpec {
    crate_name: "mzd_dmabuf_egl",
    src_root: "sdk/crates/mzd-dmabuf-egl/src",
    modules: &[
        ModuleSpec::single("mzd_dmabuf_egl::stream", "stream.rs"),
        ModuleSpec::single("mzd_dmabuf_egl::egl", "egl.rs"),
        ModuleSpec::single("mzd_dmabuf_egl::ipc", "ipc.rs"),
        ModuleSpec::single("mzd_dmabuf_egl::ring", "ring.rs"),
        ModuleSpec::single("mzd_dmabuf_egl::attribs", "attribs.rs"),
        ModuleSpec::single("mzd_dmabuf_egl::shaders", "shaders.rs"),
    ],
};
