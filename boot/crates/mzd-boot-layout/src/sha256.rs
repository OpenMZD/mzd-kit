// SPDX-License-Identifier: GPL-3.0-or-later
//! FIPS 180-4 streaming SHA-256 wrapper backed by the standard `sha2` crate.
//!
//! Shared single source of truth across `mzd-boot-layout`, `mzd-boot-kexec`,
//! `mzd-option-a2-ffx00`, `mzd-carrier`, and `mzd-pack`.

#![forbid(unsafe_code)]

use sha2::Digest as _;
use std::fmt;
use std::io::{self, Read};

/// Streaming read buffer size (64 KiB) for [`Sha256::hash_reader`].
const STREAM_BUF_LEN: usize = 64 * 1024;

/// A validated 32-byte SHA-256 digest.
#[derive(Copy, Clone, PartialEq, Eq, Hash)]
pub struct Digest(pub [u8; 32]);

/// Error returned when strictly parsing a hex-encoded SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestParseError {
    InvalidLength { got: usize },
    InvalidHexChar { pos: usize, ch: char },
}

impl fmt::Display for DigestParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLength { got } => {
                write!(f, "expected 64 hex characters for SHA-256, got {got}")
            }
            Self::InvalidHexChar { pos, ch } => {
                write!(f, "invalid hex character {ch:?} at byte offset {pos}")
            }
        }
    }
}

impl std::error::Error for DigestParseError {}

impl Digest {
    /// Parse a 64-character lowercase or uppercase hexadecimal SHA-256 string (trimming surrounding
    /// ASCII whitespace).
    pub fn from_hex(s: &str) -> Result<Self, String> {
        Self::from_hex_strict(s.trim()).map_err(|e| e.to_string())
    }

    /// Parse a strict 64-character hex string (case-insensitive, zero surrounding whitespace).
    pub fn from_hex_strict(s: &str) -> Result<Self, DigestParseError> {
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return Err(DigestParseError::InvalidLength { got: bytes.len() });
        }
        let mut out = [0u8; 32];
        for (i, pair) in bytes.chunks_exact(2).enumerate() {
            let hi = decode_nibble(pair[0], i * 2)?;
            let lo = decode_nibble(pair[1], i * 2 + 1)?;
            out[i] = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    /// Encode as a 64-character lowercase hexadecimal string.
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for &b in &self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }

    /// Constant-time digest comparison.
    pub fn ct_eq(&self, other: &Self) -> bool {
        let mut diff = 0u8;
        for (a, b) in self.0.iter().zip(other.0.iter()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    /// Borrow the raw 32-byte digest array.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({})", self.to_hex())
    }
}

fn decode_nibble(b: u8, pos: usize) -> Result<u8, DigestParseError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(DigestParseError::InvalidHexChar { pos, ch: b as char }),
    }
}

/// Streaming FIPS 180-4 SHA-256 hasher.
#[derive(Clone, Default)]
pub struct Sha256(sha2::Sha256);

impl Sha256 {
    /// Create a fresh SHA-256 hasher.
    pub fn new() -> Self {
        Self(sha2::Sha256::new())
    }

    /// Feed bytes into the hasher.
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    /// Finish hashing and return the 32-byte digest.
    pub fn finalize(self) -> Digest {
        let bytes: [u8; 32] = self.0.finalize().into();
        Digest(bytes)
    }

    /// Hash an in-memory slice in one shot.
    pub fn hash_bytes(data: &[u8]) -> Digest {
        let bytes: [u8; 32] = sha2::Sha256::digest(data).into();
        Digest(bytes)
    }

    /// Stream from any [`Read`] in fixed 64 KiB chunks, returning `(digest, bytes_read)`.
    pub fn hash_reader<R: Read>(reader: &mut R) -> io::Result<(Digest, u64)> {
        let mut hasher = Self::new();
        let mut buf = vec![0u8; STREAM_BUF_LEN];
        let mut total = 0u64;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            total = total.checked_add(n as u64).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "stream length overflow")
            })?;
        }
        Ok((hasher.finalize(), total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nist_sha256_vectors_and_streaming_reader() {
        assert_eq!(
            Sha256::hash_bytes(b"").to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            Sha256::hash_bytes(b"abc").to_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            Sha256::hash_bytes(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")
                .to_hex(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let mut h = Sha256::new();
        h.update(b"abcdbcde");
        h.update(b"cdefdefgefghfghighijhijk");
        h.update(b"ijkljklmklmnlmnomnopnopq");
        let streamed = h.finalize();
        assert_eq!(
            streamed.to_hex(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let mut cur = io::Cursor::new(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        let (rd_digest, n) = Sha256::hash_reader(&mut cur).unwrap();
        assert_eq!(n, 56);
        assert!(rd_digest.ct_eq(&streamed));
    }

    #[test]
    fn digest_hex_parsing_strict_and_trimmed() {
        let hex = "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD";
        let d = Digest::from_hex_strict(hex).unwrap();
        assert!(d.ct_eq(&Sha256::hash_bytes(b"abc")));
        assert!(!d.ct_eq(&Sha256::hash_bytes(b"abd")));
        assert_eq!(Digest::from_hex(&format!("  {hex}\n")).unwrap(), d);
        assert_eq!(
            Digest::from_hex_strict(&format!(" {hex}")),
            Err(DigestParseError::InvalidLength { got: 65 })
        );
        assert_eq!(
            Digest::from_hex_strict("short"),
            Err(DigestParseError::InvalidLength { got: 5 })
        );
        assert_eq!(
            Digest::from_hex_strict(&"g".repeat(64)),
            Err(DigestParseError::InvalidHexChar { pos: 0, ch: 'g' })
        );
    }
}
