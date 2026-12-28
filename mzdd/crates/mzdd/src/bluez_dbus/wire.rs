// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust D-Bus 1.0 binary wire codec (little-endian TX, LE/BE RX).

use super::{
    DbusError, HDR_DESTINATION, HDR_ERROR_NAME, HDR_INTERFACE, HDR_MEMBER, HDR_PATH,
    HDR_REPLY_SERIAL, HDR_SENDER, HDR_SIGNATURE, MSG_ERROR, MSG_METHOD_CALL, MSG_METHOD_RETURN,
};

const MAX_HEADER_FIELDS_BYTES: usize = 65_536;
const MAX_MESSAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_SIG_DEPTH: usize = 32;

#[derive(Debug, Clone, PartialEq)]
pub enum DbusValue {
    Bool(bool),
    Uint32(u32),
    String(String),
    ObjectPath(String),
    Signature(String),
    Variant(Box<DbusValue>),
    Array(String, Vec<DbusValue>),
    Dict(String, String, Vec<(DbusValue, DbusValue)>),
    Ignored,
}

impl DbusValue {
    pub fn signature(&self) -> String {
        match self {
            Self::Bool(_) => "b".into(),
            Self::Uint32(_) => "u".into(),
            Self::String(_) => "s".into(),
            Self::ObjectPath(_) => "o".into(),
            Self::Signature(_) => "g".into(),
            Self::Variant(_) => "v".into(),
            Self::Array(e, _) => format!("a{e}"),
            Self::Dict(k, v, _) => format!("a{{{k}{v}}}"),
            Self::Ignored => "y".into(),
        }
    }

    pub fn unwrap_variant(&self) -> &Self {
        match self {
            Self::Variant(i) => i.unwrap_variant(),
            o => o,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self.unwrap_variant() {
            Self::String(s) | Self::ObjectPath(s) | Self::Signature(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self.unwrap_variant() {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        match self.unwrap_variant() {
            Self::Uint32(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&[(DbusValue, DbusValue)]> {
        match self.unwrap_variant() {
            Self::Dict(_, _, e) => Some(e),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[DbusValue]> {
        match self.unwrap_variant() {
            Self::Array(_, items) => Some(items),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DbusMessage {
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub body: Vec<DbusValue>,
}

impl DbusMessage {
    pub(super) fn call(
        serial: u32,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        body: Vec<DbusValue>,
    ) -> Self {
        Self {
            msg_type: MSG_METHOD_CALL,
            serial,
            path: Some(path.into()),
            interface: Some(iface.into()),
            member: Some(member.into()),
            destination: Some(dest.into()),
            body,
            ..Self::default()
        }
    }

    pub(super) fn reply(
        serial: u32,
        reply_serial: u32,
        dest: Option<String>,
        err: Option<String>,
        body: Vec<DbusValue>,
    ) -> Self {
        Self {
            msg_type: if err.is_some() {
                MSG_ERROR
            } else {
                MSG_METHOD_RETURN
            },
            serial,
            error_name: err,
            reply_serial: Some(reply_serial),
            destination: dest,
            body,
            ..Self::default()
        }
    }
}

fn align_up(offset: usize, align: usize) -> usize {
    if align <= 1 {
        offset
    } else {
        (offset + align - 1) & !(align - 1)
    }
}

fn align_of_sig_byte(b: u8) -> Result<usize, DbusError> {
    match b {
        b'y' | b'g' | b'v' => Ok(1),
        b'n' | b'q' => Ok(2),
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => Ok(4),
        b'x' | b't' | b'd' | b'(' | b'{' => Ok(8),
        _ => Err(DbusError::Protocol(format!("unsupported type 0x{b:02x}"))),
    }
}

fn split_complete_type(sig: &str, depth: usize) -> Result<(&str, &str), DbusError> {
    if depth > MAX_SIG_DEPTH || sig.is_empty() {
        return Err(DbusError::Protocol(
            "invalid or deeply nested signature".into(),
        ));
    }
    let bytes = sig.as_bytes();
    match bytes[0] {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b'h' | b's' | b'o'
        | b'g' | b'v' => Ok((&sig[..1], &sig[1..])),
        b'a' => {
            let (e, r) = split_complete_type(&sig[1..], depth + 1)?;
            Ok((&sig[..1 + e.len()], r))
        }
        b'(' | b'{' => {
            let open = bytes[0];
            let close = if open == b'(' { b')' } else { b'}' };
            let mut nesting = 0usize;
            for (idx, &ch) in bytes.iter().enumerate() {
                if ch == open {
                    nesting += 1;
                } else if ch == close {
                    nesting -= 1;
                    if nesting == 0 {
                        return Ok((&sig[..=idx], &sig[idx + 1..]));
                    }
                }
            }
            Err(DbusError::Protocol(format!(
                "unterminated container in {sig}"
            )))
        }
        other => Err(DbusError::Protocol(format!(
            "invalid sig token 0x{other:02x}"
        ))),
    }
}

pub(super) struct WireWriter {
    pub(super) buf: Vec<u8>,
}

impl WireWriter {
    pub(super) fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
        }
    }

    pub(super) fn pad(&mut self, align: usize) {
        self.buf.resize(align_up(self.buf.len(), align), 0);
    }

    pub(super) fn u32(&mut self, v: u32) {
        self.pad(4);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub(super) fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    pub(super) fn sig(&mut self, s: &str) {
        self.buf.push(s.len() as u8);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
    }

    pub(super) fn len_prefixed(
        &mut self,
        elem_align: usize,
        f: impl FnOnce(&mut Self) -> Result<(), DbusError>,
    ) -> Result<(), DbusError> {
        self.pad(4);
        let len_pos = self.buf.len();
        self.buf.extend_from_slice(&0u32.to_le_bytes());
        self.pad(elem_align);
        let start = self.buf.len();
        f(self)?;
        let n = (self.buf.len() - start) as u32;
        self.buf[len_pos..len_pos + 4].copy_from_slice(&n.to_le_bytes());
        Ok(())
    }

    pub(super) fn value(&mut self, val: &DbusValue) -> Result<(), DbusError> {
        match val {
            DbusValue::Ignored => self.buf.push(0),
            DbusValue::Bool(v) => self.u32(u32::from(*v)),
            DbusValue::Uint32(v) => self.u32(*v),
            DbusValue::String(s) | DbusValue::ObjectPath(s) => self.str(s),
            DbusValue::Signature(s) => self.sig(s),
            DbusValue::Variant(inner) => {
                self.sig(&inner.signature());
                self.value(inner)?;
            }
            DbusValue::Array(elem_sig, items) => {
                let first = *elem_sig
                    .as_bytes()
                    .first()
                    .ok_or_else(|| DbusError::Protocol("empty array sig".into()))?;
                self.len_prefixed(align_of_sig_byte(first)?, |w| {
                    for item in items {
                        w.value(item)?;
                    }
                    Ok(())
                })?;
            }
            DbusValue::Dict(_, _, entries) => {
                self.len_prefixed(8, |w| {
                    for (k, v) in entries {
                        w.pad(8);
                        w.value(k)?;
                        w.value(v)?;
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn hdr(&mut self, code: u8, val: &DbusValue) -> Result<(), DbusError> {
        self.pad(8);
        self.buf.push(code);
        self.sig(&val.signature());
        self.value(val)
    }
}

struct WireReader<'a> {
    data: &'a [u8],
    pos: usize,
    le: bool,
}

impl<'a> WireReader<'a> {
    fn new(data: &'a [u8], le: bool) -> Self {
        Self { data, pos: 0, le }
    }

    fn pad(&mut self, align: usize) -> Result<(), DbusError> {
        let next = align_up(self.pos, align);
        if next > self.data.len() {
            return Err(DbusError::Protocol("truncated padding".into()));
        }
        self.pos = next;
        Ok(())
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], DbusError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| DbusError::Protocol("overflow".into()))?;
        if end > self.data.len() {
            return Err(DbusError::Protocol("truncated payload".into()));
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, DbusError> {
        Ok(self.bytes(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, DbusError> {
        self.pad(4)?;
        let b: [u8; 4] = self.bytes(4)?.try_into().unwrap();
        Ok(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    fn utf8(&mut self, len: usize) -> Result<String, DbusError> {
        let b = self.bytes(len)?;
        if self.u8()? != 0 {
            return Err(DbusError::Protocol("missing NUL".into()));
        }
        String::from_utf8(b.to_vec()).map_err(|_| DbusError::Protocol("invalid UTF-8".into()))
    }

    fn value(&mut self, sig: &str, depth: usize) -> Result<DbusValue, DbusError> {
        if depth > MAX_SIG_DEPTH || sig.is_empty() {
            return Err(DbusError::Protocol("sig depth".into()));
        }
        match sig.as_bytes()[0] {
            b'y' => {
                let _ = self.u8()?;
                Ok(DbusValue::Ignored)
            }
            b'n' | b'q' => {
                self.pad(2)?;
                let _ = self.bytes(2)?;
                Ok(DbusValue::Ignored)
            }
            b'i' => {
                let _ = self.u32()?;
                Ok(DbusValue::Ignored)
            }
            b'x' | b't' | b'd' => {
                self.pad(8)?;
                let _ = self.bytes(8)?;
                Ok(DbusValue::Ignored)
            }
            b'b' => Ok(DbusValue::Bool(self.u32()? != 0)),
            b'u' | b'h' => Ok(DbusValue::Uint32(self.u32()?)),
            b's' => {
                let n = self.u32()? as usize;
                Ok(DbusValue::String(self.utf8(n)?))
            }
            b'o' => {
                let n = self.u32()? as usize;
                Ok(DbusValue::ObjectPath(self.utf8(n)?))
            }
            b'g' => {
                let n = self.u8()? as usize;
                Ok(DbusValue::Signature(self.utf8(n)?))
            }
            b'v' => {
                let n = self.u8()? as usize;
                let inner = self.utf8(n)?;
                let (one, rest) = split_complete_type(&inner, depth + 1)?;
                if !rest.is_empty() {
                    return Err(DbusError::Protocol("variant must be single type".into()));
                }
                Ok(DbusValue::Variant(Box::new(self.value(one, depth + 1)?)))
            }
            b'a' => self.read_array(&sig[1..], depth),
            b'(' => {
                let mut rem = sig
                    .strip_prefix('(')
                    .and_then(|s| s.strip_suffix(')'))
                    .ok_or_else(|| DbusError::Protocol("malformed struct".into()))?;
                self.pad(8)?;
                while !rem.is_empty() {
                    let (one, next) = split_complete_type(rem, depth + 1)?;
                    let _ = self.value(one, depth + 1)?;
                    rem = next;
                }
                Ok(DbusValue::Ignored)
            }
            other => Err(DbusError::Protocol(format!(
                "unsupported decode 0x{other:02x}"
            ))),
        }
    }

    fn read_array(&mut self, elem_sig: &str, depth: usize) -> Result<DbusValue, DbusError> {
        let first = *elem_sig
            .as_bytes()
            .first()
            .ok_or_else(|| DbusError::Protocol("dangling array".into()))?;
        let byte_len = self.u32()? as usize;
        self.pad(align_of_sig_byte(first)?)?;
        let end = self
            .pos
            .checked_add(byte_len)
            .ok_or_else(|| DbusError::Protocol("array overflow".into()))?;
        if end > self.data.len() {
            return Err(DbusError::Protocol("truncated array".into()));
        }
        if first == b'{' {
            let inner = elem_sig
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .ok_or_else(|| DbusError::Protocol("malformed dict".into()))?;
            let (key_sig, val_sig) = split_complete_type(inner, depth + 1)?;
            let mut entries = Vec::new();
            while self.pos < end {
                self.pad(8)?;
                let k = self.value(key_sig, depth + 1)?;
                let v = self.value(val_sig, depth + 1)?;
                entries.push((k, v));
            }
            if self.pos != end {
                return Err(DbusError::Protocol("dict overrun".into()));
            }
            Ok(DbusValue::Dict(key_sig.into(), val_sig.into(), entries))
        } else if first == b'y' {
            self.pos = end;
            Ok(DbusValue::Array("y".into(), Vec::new()))
        } else {
            let mut items = Vec::new();
            while self.pos < end {
                items.push(self.value(elem_sig, depth + 1)?);
            }
            if self.pos != end {
                return Err(DbusError::Protocol("array overrun".into()));
            }
            Ok(DbusValue::Array(elem_sig.into(), items))
        }
    }
}

pub fn encode_message(msg: &DbusMessage) -> Result<Vec<u8>, DbusError> {
    let mut body_w = WireWriter::new();
    let mut body_sig = String::new();
    for val in &msg.body {
        body_sig.push_str(&val.signature());
        body_w.value(val)?;
    }
    let mut w = WireWriter::new();
    w.buf.extend_from_slice(&[b'l', msg.msg_type, msg.flags, 1]);
    w.u32(body_w.buf.len() as u32);
    w.u32(msg.serial);
    w.len_prefixed(8, |w| {
        if let Some(ref p) = msg.path {
            w.hdr(HDR_PATH, &DbusValue::ObjectPath(p.clone()))?;
        }
        if let Some(ref i) = msg.interface {
            w.hdr(HDR_INTERFACE, &DbusValue::String(i.clone()))?;
        }
        if let Some(ref m) = msg.member {
            w.hdr(HDR_MEMBER, &DbusValue::String(m.clone()))?;
        }
        if let Some(ref e) = msg.error_name {
            w.hdr(HDR_ERROR_NAME, &DbusValue::String(e.clone()))?;
        }
        if let Some(rs) = msg.reply_serial {
            w.hdr(HDR_REPLY_SERIAL, &DbusValue::Uint32(rs))?;
        }
        if let Some(ref d) = msg.destination {
            w.hdr(HDR_DESTINATION, &DbusValue::String(d.clone()))?;
        }
        if let Some(ref s) = msg.sender {
            w.hdr(HDR_SENDER, &DbusValue::String(s.clone()))?;
        }
        if !body_sig.is_empty() {
            w.hdr(HDR_SIGNATURE, &DbusValue::Signature(body_sig))?;
        }
        Ok(())
    })?;
    w.pad(8);
    w.buf.extend_from_slice(&body_w.buf);
    Ok(w.buf)
}

pub(super) fn peek_message_len(buf: &[u8]) -> Result<Option<usize>, DbusError> {
    if buf.len() < 16 {
        return Ok(None);
    }
    let le = match buf[0] {
        b'l' => true,
        b'B' => false,
        o => return Err(DbusError::Protocol(format!("endian 0x{o:02x}"))),
    };
    if buf[3] != 1 {
        return Err(DbusError::Protocol(format!("version {}", buf[3])));
    }
    let u32_at = |off: usize| {
        let b: [u8; 4] = buf[off..off + 4].try_into().unwrap();
        if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };
    let body_len = u32_at(4) as usize;
    let fields_len = u32_at(12) as usize;
    if fields_len > MAX_HEADER_FIELDS_BYTES {
        return Err(DbusError::Protocol("header > 64 KiB".into()));
    }
    let total = align_up(16 + fields_len, 8)
        .checked_add(body_len)
        .ok_or_else(|| DbusError::Protocol("len overflow".into()))?;
    if total > MAX_MESSAGE_BYTES {
        return Err(DbusError::Protocol("msg > 2 MiB".into()));
    }
    Ok((buf.len() >= total).then_some(total))
}

pub fn decode_message(frame: &[u8]) -> Result<DbusMessage, DbusError> {
    let total =
        peek_message_len(frame)?.ok_or_else(|| DbusError::Protocol("incomplete frame".into()))?;
    let le = frame[0] == b'l';
    let mut hdr = WireReader::new(&frame[..total], le);
    hdr.pos = 4;
    let body_len = hdr.u32()? as usize;
    let serial = hdr.u32()?;
    let fields_len = hdr.u32()? as usize;
    let fields_end = 16 + fields_len;

    let mut msg = DbusMessage {
        msg_type: frame[1],
        flags: frame[2],
        serial,
        ..DbusMessage::default()
    };
    let mut signature = String::new();
    while hdr.pos < fields_end {
        hdr.pad(8)?;
        let code = hdr.u8()?;
        let val = hdr.value("v", 0)?;
        match code {
            HDR_PATH => msg.path = val.as_str().map(str::to_string),
            HDR_INTERFACE => msg.interface = val.as_str().map(str::to_string),
            HDR_MEMBER => msg.member = val.as_str().map(str::to_string),
            HDR_ERROR_NAME => msg.error_name = val.as_str().map(str::to_string),
            HDR_REPLY_SERIAL => msg.reply_serial = val.as_u32(),
            HDR_DESTINATION => msg.destination = val.as_str().map(str::to_string),
            HDR_SENDER => msg.sender = val.as_str().map(str::to_string),
            HDR_SIGNATURE => {
                if let Some(s) = val.as_str() {
                    signature = s.into();
                }
            }
            _ => {}
        }
    }
    let header_end = align_up(fields_end, 8);
    if !signature.is_empty() {
        let mut br = WireReader::new(&frame[header_end..header_end + body_len], le);
        let mut rem = signature.as_str();
        while !rem.is_empty() {
            let (one, next) = split_complete_type(rem, 0)?;
            msg.body.push(br.value(one, 0)?);
            rem = next;
        }
    }
    Ok(msg)
}
