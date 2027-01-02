// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust (`#![forbid(unsafe_code)]`) Linux `/proc/mounts` parser and octal escape decoder.
//!
//! Single source of truth shared across `mzd-boot-kexec`, `mzd-carrier`, `mzd-boot-menu`,
//! and `mzd-bootstrap` so `\040`/`\011`/`\012`/`\134` and multi-byte UTF-8 paths decode
//! identically without octal truncation or Latin-1 corruption.

#![forbid(unsafe_code)]

/// Decode Linux `/proc/mounts` octal escape sequences (`\000`..`\377`, e.g. `\040`, `\011`,
/// `\012`, `\134`) into UTF-8 bytes without truncating out-of-range octal triplets (`\4xx`..`\7xx`).
pub fn unescape_proc_mounts_field(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let (d0, d1, d2) = (bytes[i + 1], bytes[i + 2], bytes[i + 3]);
            if (b'0'..=b'3').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let val = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Normalize a mountpoint path by stripping trailing slashes while preserving `"/"`.
pub fn normalize_mount_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// One parsed `/proc/mounts` entry with unescaped device and mountpoint paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcMountEntry<'a> {
    pub device: String,
    pub mountpoint: String,
    pub fstype: &'a str,
    pub options: &'a str,
}

impl ProcMountEntry<'_> {
    /// Return `true` iff `opt` appears as an exact comma-separated mount option (e.g. `"ro"`).
    pub fn has_option(&self, opt: &str) -> bool {
        self.options.split(',').any(|o| o == opt)
    }
}

/// Parse all valid lines in `/proc/mounts` text into [`ProcMountEntry`] records.
pub fn parse_proc_mounts(proc_mounts: &str) -> Vec<ProcMountEntry<'_>> {
    let mut out = Vec::new();
    for line in proc_mounts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(dev), Some(mp), Some(fstype), Some(options)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        out.push(ProcMountEntry {
            device: unescape_proc_mounts_field(dev),
            mountpoint: normalize_mount_path(&unescape_proc_mounts_field(mp)),
            fstype,
            options,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_octal_spaces_utf8_and_preserves_invalid_high_octal() {
        assert_eq!(
            unescape_proc_mounts_field(r"/mnt/MY\040USB\011DRIVE\134sub"),
            "/mnt/MY USB\tDRIVE\\sub"
        );
        // UTF-8 é = 0xC3 0xA9 = \303\251
        assert_eq!(unescape_proc_mounts_field(r"/mnt/caf\303\251"), "/mnt/café");
        // Leading digit > 3 is not a valid byte octal escape and must stay literal.
        assert_eq!(unescape_proc_mounts_field(r"/mnt/\400foo"), r"/mnt/\400foo");
    }

    #[test]
    fn parses_proc_mounts_and_options() {
        let sample = "/dev/sda1 /mnt/my\\040usb/ vfat ro,relatime 0 0\n";
        let entries = parse_proc_mounts(sample);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].device, "/dev/sda1");
        assert_eq!(entries[0].mountpoint, "/mnt/my usb");
        assert_eq!(entries[0].fstype, "vfat");
        assert!(entries[0].has_option("ro"));
        assert!(!entries[0].has_option("rw"));
    }
}
