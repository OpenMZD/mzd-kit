// SPDX-License-Identifier: GPL-3.0-or-later
//! IEEE 802.3 CRC32, `GLP1` frame encoding/decoding, and minimal RFC 4648 base64 codec.

use super::{FRAME_MAGIC, FrameHeader, IntegrityError, ZeroizingBytes};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

// ── CRC32 & GLP1 Framing ─────────────────────────────────────────────────────

fn crc32_step(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    crc
}

/// Compute standard IEEE 802.3 CRC-32 (`0xEDB88320`).
pub fn crc32(bytes: &[u8]) -> u32 {
    !crc32_step(0xffff_ffffu32, bytes)
}

/// Compute the canonical `GLP1` CRC32 covering header metadata (`schema`, `gen`, `ts`, `len`)
/// plus the exact UTF-8 JSON body bytes:
/// `CRC32("GLP1 schema=<schema> gen=<gen> ts=<ts> len=<len>\n" || body)`.
pub fn compute_frame_crc32(schema: u32, generation: u64, updated_epoch_s: u64, body: &[u8]) -> u32 {
    let prefix = format!(
        "{FRAME_MAGIC} schema={schema} gen={generation} ts={updated_epoch_s} len={}\n",
        body.len()
    );
    let state = crc32_step(0xffff_ffffu32, prefix.as_bytes());
    !crc32_step(state, body)
}

/// Current Unix epoch timestamp in seconds (0 if clock precedes 1970).
pub fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Encode a `GLP1` framed record with CRC32 over canonical header metadata + exact JSON payload bytes.
pub fn encode_framed<T: Serialize>(
    schema: u32,
    generation: u64,
    updated_epoch_s: u64,
    value: &T,
) -> Result<(FrameHeader, Vec<u8>), IntegrityError> {
    let mut payload = ZeroizingBytes::from_vec(
        serde_json::to_vec_pretty(value).map_err(|e| IntegrityError::Serialize(e.to_string()))?,
    );
    payload.as_mut_vec().push(b'\n');
    let payload_len = payload.len() as u64;
    let checksum = compute_frame_crc32(schema, generation, updated_epoch_s, &payload);
    let header = FrameHeader {
        crc32: checksum,
        schema,
        generation,
        updated_epoch_s,
        payload_len,
    };
    let head_line = format!(
        "{FRAME_MAGIC} crc32={checksum:08x} schema={schema} gen={generation} ts={updated_epoch_s} len={payload_len}\n"
    );
    let mut out = Vec::with_capacity(head_line.len() + payload.len());
    out.extend_from_slice(head_line.as_bytes());
    out.extend_from_slice(&payload);
    Ok((header, out))
}

/// Decode and CRC32-verify a `GLP1` framed record (covering both canonical header metadata and body).
pub fn decode_framed<T: DeserializeOwned>(
    path: &Path,
    expected_schema: u32,
    raw: &[u8],
) -> Result<(FrameHeader, T), IntegrityError> {
    let (header, body) = verify_frame_raw(path, expected_schema, raw)?;
    let value: T = serde_json::from_slice(body).map_err(|e| IntegrityError::Deserialize {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    Ok((header, value))
}

fn parse_header_line(path: &Path, line: &str) -> Result<FrameHeader, IntegrityError> {
    let mut parts = line.split_whitespace();
    let magic = parts.next().unwrap_or("");
    if magic != FRAME_MAGIC {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!("bad magic {magic:?} (expected {FRAME_MAGIC:?})"),
        });
    }

    let mut crc: Option<u32> = None;
    let mut schema: Option<u32> = None;
    let mut generation: Option<u64> = None;
    let mut ts: Option<u64> = None;
    let mut payload_len: Option<u64> = None;

    for tok in parts {
        let Some((k, v)) = tok.split_once('=') else {
            return Err(IntegrityError::InvalidFrame {
                path: path.to_path_buf(),
                reason: format!("malformed header token {tok:?}"),
            });
        };
        match k {
            "crc32" => {
                if crc.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"crc32\"".to_string(),
                    });
                }
                if v.len() != 8 || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: format!("crc32 must be exactly 8 hex digits, got {v:?}"),
                    });
                }
                crc =
                    Some(
                        u32::from_str_radix(v, 16).map_err(|_| IntegrityError::InvalidFrame {
                            path: path.to_path_buf(),
                            reason: format!("invalid crc32 {v:?}"),
                        })?,
                    );
            }
            "schema" => {
                if schema.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"schema\"".to_string(),
                    });
                }
                schema = Some(parse_strict_u32(path, "schema", v)?);
            }
            "gen" => {
                if generation.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"gen\"".to_string(),
                    });
                }
                generation = Some(parse_strict_u64(path, "gen", v)?);
            }
            "ts" => {
                if ts.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"ts\"".to_string(),
                    });
                }
                ts = Some(parse_strict_u64(path, "ts", v)?);
            }
            "len" => {
                if payload_len.is_some() {
                    return Err(IntegrityError::InvalidFrame {
                        path: path.to_path_buf(),
                        reason: "duplicate header key \"len\"".to_string(),
                    });
                }
                payload_len = Some(parse_strict_u64(path, "len", v)?);
            }
            other => {
                return Err(IntegrityError::InvalidFrame {
                    path: path.to_path_buf(),
                    reason: format!("unknown header key {other:?}"),
                });
            }
        }
    }

    Ok(FrameHeader {
        crc32: crc.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing crc32".to_string(),
        })?,
        schema: schema.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing schema".to_string(),
        })?,
        generation: generation.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing gen".to_string(),
        })?,
        updated_epoch_s: ts.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing ts".to_string(),
        })?,
        payload_len: payload_len.ok_or_else(|| IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing len".to_string(),
        })?,
    })
}

fn parse_strict_u32(path: &Path, key: &str, v: &str) -> Result<u32, IntegrityError> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!("invalid {key} {v:?}"),
        });
    }
    v.parse::<u32>().map_err(|_| IntegrityError::InvalidFrame {
        path: path.to_path_buf(),
        reason: format!("invalid {key} {v:?}"),
    })
}

fn parse_strict_u64(path: &Path, key: &str, v: &str) -> Result<u64, IntegrityError> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!("invalid {key} {v:?}"),
        });
    }
    v.parse::<u64>().map_err(|_| IntegrityError::InvalidFrame {
        path: path.to_path_buf(),
        reason: format!("invalid {key} {v:?}"),
    })
}

pub(super) fn verify_frame_raw<'a>(
    path: &Path,
    expected_schema: u32,
    raw: &'a [u8],
) -> Result<(FrameHeader, &'a [u8]), IntegrityError> {
    let Some(nl) = raw.iter().position(|&b| b == b'\n') else {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: "missing header newline".to_string(),
        });
    };
    let head_str = std::str::from_utf8(&raw[..nl]).map_err(|e| IntegrityError::InvalidFrame {
        path: path.to_path_buf(),
        reason: format!("header is not UTF-8: {e}"),
    })?;
    let header = parse_header_line(path, head_str.trim_end_matches('\r'))?;
    if header.schema != expected_schema {
        return Err(IntegrityError::UnsupportedSchema {
            path: path.to_path_buf(),
            got: header.schema,
            expected: expected_schema,
        });
    }
    let body = &raw[nl + 1..];
    let actual_crc = compute_frame_crc32(
        header.schema,
        header.generation,
        header.updated_epoch_s,
        body,
    );
    if actual_crc != header.crc32 {
        return Err(IntegrityError::CrcMismatch {
            path: path.to_path_buf(),
            expected: header.crc32,
            actual: actual_crc,
        });
    }
    if body.len() as u64 != header.payload_len {
        return Err(IntegrityError::InvalidFrame {
            path: path.to_path_buf(),
            reason: format!(
                "payload length mismatch: header len={}, actual {}",
                header.payload_len,
                body.len()
            ),
        });
    }
    Ok((header, body))
}

// ── Minimal RFC 4648 Standard Base64 Codec (zero external deps) ──────────────

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        out.push(B64_ENC[(b0 >> 2) as usize] as char);
        out.push(B64_ENC[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(format!("invalid base64 length {}", bytes.len()));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let total_chunks = bytes.len() / 4;
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let v0 = decode_b64_char(chunk[0])?;
        let v1 = decode_b64_char(chunk[1])?;
        out.push((v0 << 2) | (v1 >> 4));

        match (chunk[2], chunk[3]) {
            (b'=', b'=') => {
                if !is_last {
                    return Err("unexpected base64 padding before end".to_string());
                }
                if (v1 & 0x0f) != 0 {
                    return Err("non-zero canonical base64 padding bits".to_string());
                }
            }
            (c2, b'=') => {
                if !is_last {
                    return Err("unexpected base64 padding before end".to_string());
                }
                let v2 = decode_b64_char(c2)?;
                if (v2 & 0x03) != 0 {
                    return Err("non-zero canonical base64 padding bits".to_string());
                }
                out.push((v1 << 4) | (v2 >> 2));
            }
            (b'=', _) => {
                return Err("malformed base64 padding".to_string());
            }
            (c2, c3) => {
                let v2 = decode_b64_char(c2)?;
                let v3 = decode_b64_char(c3)?;
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
        }
    }
    Ok(out)
}

fn decode_b64_char(b: u8) -> Result<u8, String> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        other => Err(format!("invalid base64 byte 0x{other:02x}")),
    }
}
