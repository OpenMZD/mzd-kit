// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for the `rust_sdk_doc` public API extractor.

use super::parser::parse_module_api;
use super::render_module_body;

#[test]
fn extractor_preserves_cfgs_docs_fields_variants_and_skips_tests() {
    let sample = r##"
/// Top scalar constant.
pub const MAGIC: u32 = 0x1234;

/// Multi-line shader elided cleanly.
pub const SHADER: &str = r#"
void main() {}
"#;

/// Sample struct with mixed visibility.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub struct Demo {
    /// Visible count.
    pub count: u32,
    secret: u8,
}

impl Default for Demo {
    fn default() -> Self { Self::new() }
}

impl Demo {
    /// Construct demo.
    pub const fn new() -> Self { Self { count: 0, secret: 1 } }

    #[cfg(target_os = "linux")]
    pub fn linux_only(&self) -> bool { true }

    fn private_helper(&self) {}
}

#[cfg(unix)]
impl std::os::unix::io::AsRawFd for Demo {
    fn as_raw_fd(&self) -> i32 { 0 }
}

/// Sample enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Off state.
    Off = 0,
    Active {
        /// Brightness percent.
        pct: u8,
    },
}

impl core::convert::TryFrom<u8> for Mode {
    type Error = ();
    fn try_from(v: u8) -> Result<Self, ()> { if v == 0 { Ok(Self::Off) } else { Err(()) } }
}

/// Sample trait.
pub trait Control {
    /// Drop master.
    fn drop_master(&mut self) -> Result<(), i32>;
}

#[cfg(test)]
mod tests {
    pub const SHOULD_NOT_APPEAR: u32 = 999;
    pub fn test_helper() {}
}
"##;
    let api = parse_module_api(sample);
    let mut rendered = String::new();
    render_module_body(&mut rendered, &api);

    assert!(
        rendered.contains("pub const MAGIC: u32 = 0x1234;"),
        "{rendered}"
    );
    assert!(rendered.contains("pub const SHADER: &str;"), "{rendered}");
    assert!(rendered.contains("#[cfg(unix)]"), "{rendered}");
    assert!(rendered.contains("pub count: u32,"), "{rendered}");
    assert!(rendered.contains("/* private fields */"), "{rendered}");
    assert!(!rendered.contains("secret:"), "{rendered}");
    assert!(
        rendered.contains("pub const fn new() -> Self;"),
        "{rendered}"
    );
    assert!(
        rendered.contains("#[cfg(target_os = \"linux\")]"),
        "{rendered}"
    );
    assert!(
        rendered.contains("pub fn linux_only(&self) -> bool;"),
        "{rendered}"
    );
    assert!(!rendered.contains("private_helper"), "{rendered}");
    assert!(
        rendered.contains("#[derive(Debug, Clone, Copy)]"),
        "{rendered}"
    );
    assert!(rendered.contains("// impl Default for Demo"), "{rendered}");
    assert!(
        rendered.contains("// #[cfg(unix)] impl AsRawFd for Demo"),
        "{rendered}"
    );
    assert!(
        rendered.contains("#[derive(Debug, Clone, Copy, PartialEq, Eq)]"),
        "{rendered}"
    );
    assert!(
        rendered.contains("// impl TryFrom<u8> for Mode"),
        "{rendered}"
    );
    assert!(rendered.contains("Off = 0,"), "{rendered}");
    assert!(rendered.contains("Active { pct: u8 },"), "{rendered}");
    assert!(
        rendered.contains("fn drop_master(&mut self) -> Result<(), i32>;"),
        "{rendered}"
    );
    assert!(!rendered.contains("SHOULD_NOT_APPEAR"), "{rendered}");
    assert!(!rendered.contains("test_helper"), "{rendered}");
}
