// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust (`#![forbid(unsafe_code)]`) SVR4 `newc` (`070701`) / `crc` (`070702`) CPIO
//! header parser, archive reader, and deterministic archive builder.
//!
//! Single source of truth shared across `mzd-boot-layout`, `mzd-boot-kexec`, `mzd-carrier`,
//! `mzd-option-a2-ffx00`, and `mzd-pack`.

#![forbid(unsafe_code)]

/// SVR4 `newc` magic (`"070701"`).
pub const CPIO_NEWC_MAGIC: &[u8; 6] = b"070701";
/// SVR4 `crc` magic (`"070702"`, identical 110-byte header layout to `newc`).
pub const CPIO_CRC_MAGIC: &[u8; 6] = b"070702";
/// Fixed 110-byte `newc`/`crc` header length.
pub const CPIO_NEWC_HDR_LEN: usize = 110;
/// Standard CPIO end-of-archive marker name.
pub const CPIO_TRAILER_NAME: &str = "TRAILER!!!";

/// Directory file mode (`S_IFDIR | 0755`).
pub const CPIO_MODE_DIR: u32 = 0o040_755;
/// Read-only regular file mode (`S_IFREG | 0444`).
pub const CPIO_MODE_REG_RO: u32 = 0o100_444;
/// Executable regular file mode (`S_IFREG | 0755`).
pub const CPIO_MODE_REG_EXEC: u32 = 0o100_755;

/// Errors returned while building or parsing SVR4 `newc`/`crc` CPIO archives.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CpioError(pub String);

/// One entry to encode into a `newc` CPIO archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpioEntry<'a> {
    pub name: &'a str,
    pub mode: u32,
    pub data: &'a [u8],
}

/// Decoded 110-byte SVR4 `newc`/`crc` CPIO header fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpioHeader {
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub mtime: u32,
    pub filesize: u32,
    pub devmajor: u32,
    pub devminor: u32,
    pub rdevmajor: u32,
    pub rdevminor: u32,
    pub namesize: u32,
}

/// One parsed entry from an in-memory `newc`/`crc` CPIO archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCpioEntry<'a> {
    pub name: String,
    pub mode: u32,
    pub data: &'a [u8],
}

/// Round `n` up to the next 4-byte boundary (required between `newc` headers, data, and
/// concatenated Linux initramfs archives in `init/initramfs.c`).
pub const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Compute the 4-byte zero padding needed after `base_initramfs_len` before concatenating a
/// second CPIO archive (Linux `init/initramfs.c` skips NUL padding up to a 4-byte boundary).
pub const fn concat_pad_len(base_initramfs_len: usize) -> usize {
    align4(base_initramfs_len) - base_initramfs_len
}

fn push_zeros(out: &mut Vec<u8>, count: usize) {
    out.resize(out.len() + count, 0u8);
}

fn validate_cpio_rel_path(name: &str) -> Result<(), CpioError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\0')
        || name
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(CpioError(format!("invalid CPIO relative path `{name}`")));
    }
    Ok(())
}

fn parse_hex8(hdr: &[u8; CPIO_NEWC_HDR_LEN], off: usize) -> Result<u32, CpioError> {
    let s = std::str::from_utf8(&hdr[off..off + 8])
        .map_err(|_| CpioError(format!("non-ASCII CPIO header field at +{off}")))?;
    u32::from_str_radix(s, 16).map_err(|_| CpioError(format!("invalid hex CPIO header `{s}`")))
}

/// Parse a 110-byte SVR4 `newc` (`070701`) or `crc` (`070702`) CPIO header.
pub fn parse_newc_header(hdr: &[u8; CPIO_NEWC_HDR_LEN]) -> Result<CpioHeader, CpioError> {
    let magic = &hdr[0..6];
    if magic != CPIO_NEWC_MAGIC && magic != CPIO_CRC_MAGIC {
        return Err(CpioError(format!("invalid CPIO newc magic {:02x?}", magic)));
    }
    let namesize = parse_hex8(hdr, 94)?;
    if namesize == 0 {
        return Err(CpioError("CPIO entry has zero namesize".to_string()));
    }
    Ok(CpioHeader {
        ino: parse_hex8(hdr, 6)?,
        mode: parse_hex8(hdr, 14)?,
        uid: parse_hex8(hdr, 22)?,
        gid: parse_hex8(hdr, 30)?,
        nlink: parse_hex8(hdr, 38)?,
        mtime: parse_hex8(hdr, 46)?,
        filesize: parse_hex8(hdr, 54)?,
        devmajor: parse_hex8(hdr, 62)?,
        devminor: parse_hex8(hdr, 70)?,
        rdevmajor: parse_hex8(hdr, 78)?,
        rdevminor: parse_hex8(hdr, 86)?,
        namesize,
    })
}

/// Append a single `newc` (`070701`) entry to `out`.
pub fn append_newc_entry(
    out: &mut Vec<u8>,
    ino: u32,
    mode: u32,
    nlink: u32,
    name: &str,
    data: &[u8],
) -> Result<(), CpioError> {
    if name != CPIO_TRAILER_NAME {
        validate_cpio_rel_path(name)?;
    }
    let name_bytes = name.as_bytes();
    let namesize = name_bytes.len() + 1;
    let filesize = data.len();
    if namesize > u32::MAX as usize || filesize > u32::MAX as usize {
        return Err(CpioError(
            "CPIO entry exceeds 32-bit newc header limits".to_string(),
        ));
    }

    let hdr = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,
        mode,
        0u32,
        0u32,
        nlink,
        0u32,
        filesize as u32,
        0u32,
        0u32,
        0u32,
        0u32,
        namesize as u32,
        0u32,
    );
    debug_assert_eq!(hdr.len(), CPIO_NEWC_HDR_LEN);

    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    let hdr_pad = align4(CPIO_NEWC_HDR_LEN + namesize) - (CPIO_NEWC_HDR_LEN + namesize);
    push_zeros(out, hdr_pad);

    out.extend_from_slice(data);
    let data_pad = align4(filesize) - filesize;
    push_zeros(out, data_pad);
    Ok(())
}

/// Build a complete, deterministic, 4-byte-aligned SVR4 `newc` CPIO archive containing
/// `entries` (plus automatic parent directories for nested paths) terminated by `TRAILER!!!`.
pub fn build_newc_archive(entries: &[CpioEntry<'_>]) -> Result<Vec<u8>, CpioError> {
    let mut out = Vec::new();
    let mut created_dirs: Vec<String> = Vec::new();
    let mut next_ino: u32 = 1;

    for e in entries {
        validate_cpio_rel_path(e.name)?;
        let parts: Vec<&str> = e.name.split('/').collect();
        if parts.len() > 1 {
            let mut prefix = String::new();
            for dir_seg in &parts[..parts.len() - 1] {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(dir_seg);
                if !created_dirs.iter().any(|d| d == &prefix) {
                    append_newc_entry(&mut out, next_ino, CPIO_MODE_DIR, 2, &prefix, &[])?;
                    next_ino = next_ino.wrapping_add(1);
                    created_dirs.push(prefix.clone());
                }
            }
        }
        let nlink = if (e.mode & 0o170_000) == 0o040_000 {
            2
        } else {
            1
        };
        append_newc_entry(&mut out, next_ino, e.mode, nlink, e.name, e.data)?;
        next_ino = next_ino.wrapping_add(1);
    }

    append_newc_entry(&mut out, 0, 0, 1, CPIO_TRAILER_NAME, &[])?;
    debug_assert_eq!(out.len() % 4, 0);
    Ok(out)
}

fn parse_one_newc_archive<'a>(
    archive: &'a [u8],
    start: usize,
    out: &mut Vec<ParsedCpioEntry<'a>>,
) -> Result<usize, CpioError> {
    let mut pos = start;
    while let Some(hdr_end) = pos.checked_add(CPIO_NEWC_HDR_LEN) {
        if hdr_end > archive.len() {
            break;
        }
        let hdr_arr: &[u8; CPIO_NEWC_HDR_LEN] = archive[pos..hdr_end]
            .try_into()
            .expect("fixed 110-byte CPIO header slice");
        let hdr = parse_newc_header(hdr_arr)?;
        let namesize = hdr.namesize as usize;
        let filesize = hdr.filesize as usize;

        let name_start = hdr_end;
        let name_end = name_start
            .checked_add(namesize)
            .ok_or_else(|| CpioError("CPIO namesize overflow".to_string()))?;
        if name_end > archive.len() {
            return Err(CpioError("CPIO name extends past archive EOF".to_string()));
        }
        let raw_name = &archive[name_start..name_end];
        let trimmed = raw_name.strip_suffix(&[0]).unwrap_or(raw_name);
        let name = std::str::from_utf8(trimmed)
            .map_err(|_| CpioError("non-UTF-8 CPIO entry name".to_string()))?
            .to_string();

        let data_start = align4(name_end);
        let data_end = data_start
            .checked_add(filesize)
            .ok_or_else(|| CpioError("CPIO filesize overflow".to_string()))?;
        if data_end > archive.len() {
            return Err(CpioError(format!(
                "CPIO entry `{name}` data extends past archive EOF"
            )));
        }
        if name == CPIO_TRAILER_NAME {
            return Ok(align4(data_end));
        }
        out.push(ParsedCpioEntry {
            name,
            mode: hdr.mode,
            data: &archive[data_start..data_end],
        });
        pos = align4(data_end);
    }
    Err(CpioError("CPIO archive missing TRAILER!!!".to_string()))
}

/// Parse an uncompressed SVR4 `newc` (`070701`) or `crc` (`070702`) CPIO archive and return
/// parsed entries up to the first `TRAILER!!!`.
pub fn parse_newc_entries(archive: &[u8]) -> Result<Vec<ParsedCpioEntry<'_>>, CpioError> {
    let mut out = Vec::new();
    parse_one_newc_archive(archive, 0, &mut out)?;
    Ok(out)
}

/// Parse an entire uncompressed SVR4 `newc`/`crc` CPIO stream including any NUL-padded
/// concatenated CPIO archives (matching Linux `init/initramfs.c` `unpack_to_rootfs`), failing
/// closed on non-zero trailing garbage after `TRAILER!!!`.
pub fn parse_all_newc_stream_entries(
    archive: &[u8],
) -> Result<Vec<ParsedCpioEntry<'_>>, CpioError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        pos = parse_one_newc_archive(archive, pos, &mut out)?;
        while pos < archive.len() && archive[pos] == 0 {
            pos += 1;
        }
        if pos >= archive.len() {
            return Ok(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newc_roundtrip_and_concatenated_stream_rejects_trailing_garbage() {
        let a1 = build_newc_archive(&[CpioEntry {
            name: "etc/hello.txt",
            mode: CPIO_MODE_REG_RO,
            data: b"hello",
        }])
        .unwrap();
        let a2 = build_newc_archive(&[CpioEntry {
            name: "bin/tool",
            mode: CPIO_MODE_REG_EXEC,
            data: b"exec",
        }])
        .unwrap();

        let mut combined = a1;
        combined.extend_from_slice(&[0u8; 8]);
        combined.extend_from_slice(&a2);

        let entries = parse_all_newc_stream_entries(&combined).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].name, "etc");
        assert_eq!(entries[1].name, "etc/hello.txt");
        assert_eq!(entries[1].data, b"hello");
        assert_eq!(entries[2].name, "bin");
        assert_eq!(entries[3].name, "bin/tool");
        assert_eq!(entries[3].data, b"exec");

        combined.push(0xAA);
        assert!(parse_all_newc_stream_entries(&combined).is_err());
    }
}
