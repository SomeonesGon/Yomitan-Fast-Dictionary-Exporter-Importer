//! Decoder for Firefox IndexedDB keys and values.
//!
//! This is a Rust port of the Firefox IndexedDB structured clone decoder from
//! google/dfindexeddb (Apache License 2.0). See THIRD-PARTY-NOTICES.md.
//!
//! One difference from the Python decoder: 32-bit integers are read as signed
//! values, as Firefox stores them. Negative values (for example a score of -1)
//! stay negative instead of becoming a large positive number.

use std::fmt;

pub type Result<T> = std::result::Result<T, String>;

/// A decoded JavaScript value from Firefox IndexedDB.
#[derive(Clone, Debug)]
pub enum JsValue {
    Null,
    Undefined,
    Bool(bool),
    Int(i64),
    BigInt(i128),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    /// Milliseconds since the Unix epoch.
    Date(f64),
    Array(Vec<JsValue>),
    /// Object with keys in insertion order. Setting an existing key keeps its
    /// original position, like a Python dict.
    Object(Vec<(String, JsValue)>),
    Set(Vec<JsValue>),
    RegExp {
        pattern: String,
        flags: String,
    },
    /// A Blob or File. `index` points into the record's external files.
    Blob {
        index: usize,
    },
    Other(String),
}

impl JsValue {
    pub fn get(&self, key: &str) -> Option<&JsValue> {
        match self {
            JsValue::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Python `bool(value)` semantics.
    pub fn is_truthy(&self) -> bool {
        match self {
            JsValue::Null | JsValue::Undefined => false,
            JsValue::Bool(b) => *b,
            JsValue::Int(i) => *i != 0,
            JsValue::BigInt(i) => *i != 0,
            JsValue::Float(f) => *f != 0.0,
            JsValue::Str(s) => !s.is_empty(),
            JsValue::Bytes(b) => !b.is_empty(),
            JsValue::Array(a) => !a.is_empty(),
            JsValue::Object(o) => !o.is_empty(),
            JsValue::Set(s) => !s.is_empty(),
            _ => true,
        }
    }
}

impl fmt::Display for JsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsValue::Null => write!(f, "None"),
            JsValue::Undefined => write!(f, "undefined"),
            JsValue::Bool(b) => write!(f, "{}", if *b { "True" } else { "False" }),
            JsValue::Int(i) => write!(f, "{i}"),
            JsValue::BigInt(i) => write!(f, "{i}"),
            JsValue::Float(x) => write!(f, "{x}"),
            JsValue::Str(s) => write!(f, "{s}"),
            _ => write!(f, "<value>"),
        }
    }
}

pub fn object_set(obj: &mut Vec<(String, JsValue)>, key: String, value: JsValue) {
    if let Some(slot) = obj.iter_mut().find(|(k, _)| *k == key) {
        slot.1 = value;
    } else {
        obj.push((key, value));
    }
}

// Structured data types (tag is the high 32 bits of the 8-byte header).
const FLOAT_MAX: u32 = 0xFFF0_0000;
const HEADER: u32 = 0xFFF1_0000;
const NULL: u32 = 0xFFFF_0000;
const UNDEFINED: u32 = 0xFFFF_0001;
const BOOLEAN: u32 = 0xFFFF_0002;
const INT32: u32 = 0xFFFF_0003;
const STRING: u32 = 0xFFFF_0004;
const DATE_OBJECT: u32 = 0xFFFF_0005;
const REGEXP_OBJECT: u32 = 0xFFFF_0006;
const ARRAY_OBJECT: u32 = 0xFFFF_0007;
const OBJECT_OBJECT: u32 = 0xFFFF_0008;
const ARRAY_BUFFER_OBJECT_V2: u32 = 0xFFFF_0009;
const BOOLEAN_OBJECT: u32 = 0xFFFF_000A;
const STRING_OBJECT: u32 = 0xFFFF_000B;
const NUMBER_OBJECT: u32 = 0xFFFF_000C;
const BACK_REFERENCE_OBJECT: u32 = 0xFFFF_000D;
const TYPED_ARRAY_OBJECT_V2: u32 = 0xFFFF_0010;
const MAP_OBJECT: u32 = 0xFFFF_0011;
const SET_OBJECT: u32 = 0xFFFF_0012;
const END_OF_KEYS: u32 = 0xFFFF_0013;
const SHARED_ARRAY_BUFFER_OBJECT: u32 = 0xFFFF_001B;
const BIGINT: u32 = 0xFFFF_001D;
const BIGINT_OBJECT: u32 = 0xFFFF_001E;
const ARRAY_BUFFER_OBJECT: u32 = 0xFFFF_001F;
const TYPED_ARRAY_OBJECT: u32 = 0xFFFF_0020;
const ERROR_OBJECT: u32 = 0xFFFF_0022;
const RESIZABLE_ARRAY_BUFFER_OBJECT: u32 = 0xFFFF_0023;
const GROWABLE_SHARED_ARRAY_BUFFER_OBJECT: u32 = 0xFFFF_0024;
const TYPED_ARRAY_V1_FIRST: u32 = 0xFFFF_0100;
const TYPED_ARRAY_V1_LAST: u32 = 0xFFFF_0108;
const TRANSFER_MAP_HEADER: u32 = 0xFFFF_0200;

// Structured clone tags.
const SCT_BLOB: u32 = 0xFFFF_8001;
const SCT_FILE_WITHOUT_LASTMODIFIEDDATE: u32 = 0xFFFF_8002;
const SCT_FILELIST: u32 = 0xFFFF_8003;
const SCT_MUTABLEFILE: u32 = 0xFFFF_8004;
const SCT_FILE: u32 = 0xFFFF_8005;
const SCT_WASM_MODULE: u32 = 0xFFFF_8006;
const SCT_URLSEARCHPARAMS: u32 = 0xFFFF_8014;
const SCT_DIRECTORY: u32 = 0xFFFF_8020;

const MAX_LENGTH: usize = (1 << 30) - 2;

const FRAME_HEADER: [u8; 10] = [0xff, 0x06, 0x00, 0x00, b's', b'N', b'a', b'P', b'p', b'Y'];

/// Decompress the Firefox snappy container (frame header) or raw snappy data into `out`.
fn uncompress_into(raw: &[u8], out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    let mut decoder = snap::raw::Decoder::new();
    if raw.starts_with(&FRAME_HEADER) {
        let mut pos = FRAME_HEADER.len();
        while pos < raw.len() {
            if pos + 8 > raw.len() {
                return Err("Bad snappy frame".into());
            }
            let is_uncompressed = raw[pos];
            let block_size =
                u32::from_le_bytes([raw[pos + 1], raw[pos + 2], raw[pos + 3], 0]) as usize;
            if block_size < 4 || pos + 8 + (block_size - 4) > raw.len() {
                return Err("Bad snappy frame".into());
            }
            let payload = &raw[pos + 8..pos + 8 + block_size - 4];
            if is_uncompressed != 0 {
                out.extend_from_slice(payload);
            } else {
                let len = snap::raw::decompress_len(payload)
                    .map_err(|e| format!("Failed to decompress: {e}"))?;
                let old_len = out.len();
                out.resize(old_len + len, 0);
                let written = decoder
                    .decompress(payload, &mut out[old_len..])
                    .map_err(|e| format!("Failed to decompress: {e}"))?;
                out.truncate(old_len + written);
            }
            pos += block_size + 4;
        }
        Ok(())
    } else {
        let len =
            snap::raw::decompress_len(raw).map_err(|e| format!("Failed to decompress: {e}"))?;
        out.resize(len, 0);
        let written = decoder
            .decompress(raw, out)
            .map_err(|e| format!("Failed to decompress: {e}"))?;
        out.truncate(written);
        Ok(())
    }
}

/// Decode a structured clone value stored in an IndexedDB record, reusing `scratch`.
pub fn decode_value_with_scratch(raw: &[u8], scratch: &mut Vec<u8>) -> Result<JsValue> {
    uncompress_into(raw, scratch)?;
    let mut decoder = Decoder {
        buf: scratch.as_slice(),
        pos: 0,
        all: Vec::with_capacity(16),
    };
    decoder.decode_top()
}

/// Decode a structured clone value stored in an IndexedDB record.
pub fn decode_value(raw: &[u8]) -> Result<JsValue> {
    let mut scratch = Vec::new();
    decode_value_with_scratch(raw, &mut scratch)
}

pub fn decode_key(raw: &[u8]) -> Result<JsValue> {
    let mut decoder = KeyDecoder { buf: raw, pos: 0 };
    decoder.decode_key()
}

struct KeyDecoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> KeyDecoder<'a> {
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn peek_byte(&self) -> Result<u8> {
        self.buf
            .get(self.pos)
            .copied()
            .ok_or_else(|| "Unexpected end of key".to_string())
    }

    fn read_bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        if self.remaining() < n {
            return Err("Unexpected end of key".into());
        }
        let slice = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        Ok(slice)
    }

    fn decode_key(&mut self) -> Result<JsValue> {
        let key_type = self.peek_byte()?;
        self.decode_js_val_internal(key_type, 0, 0)
    }

    fn decode_js_val_internal(
        &mut self,
        mut key_type: u8,
        mut type_offset: i32,
        recursion_depth: u32,
    ) -> Result<JsValue> {
        if recursion_depth == 64 {
            return Err("Reached Maximum Recursion Depth".into());
        }
        let value;
        let kt = |t: u8| t as i32;
        if kt(key_type) - type_offset >= 0x50 {
            type_offset += 0x50;
            if type_offset == 0x50 * 3 {
                self.read_bytes(1)?;
                type_offset = 0;
            }
            let mut items = Vec::new();
            while self.remaining() > 0 && (kt(key_type) - type_offset) != 0 {
                items.push(self.decode_js_val_internal(
                    key_type,
                    type_offset,
                    recursion_depth + 1,
                )?);
                type_offset = 0;
                if self.remaining() > 0 {
                    key_type = self.peek_byte()?;
                }
            }
            if self.remaining() > 0 {
                self.read_bytes(1)?;
            }
            value = JsValue::Array(items);
        } else if kt(key_type) - type_offset == 0x30 {
            let bytes = self.decode_as_stringy(1)?;
            let text = String::from_utf8(bytes).map_err(|e| format!("Bad UTF-8 key: {e}"))?;
            value = JsValue::Str(text);
        } else if kt(key_type) - type_offset == 0x20 {
            let number = self.decode_float()?;
            value = JsValue::Date(number);
        } else if kt(key_type) - type_offset == 0x10 {
            value = JsValue::Float(self.decode_float()?);
        } else if kt(key_type) - type_offset == 0x40 {
            value = JsValue::Bytes(self.decode_as_stringy(1)?);
        } else {
            return Err(format!(
                "Unknown key type parsed: {}",
                kt(key_type) - type_offset
            ));
        }
        Ok(value)
    }

    fn read_until_null(&mut self) -> Vec<u8> {
        let mut result = Vec::new();
        while self.remaining() > 0 {
            let byte = self.buf[self.pos];
            self.pos += 1;
            if byte == 0 {
                break;
            }
            result.push(byte);
        }
        result
    }

    fn decode_as_stringy(&mut self, element_size: usize) -> Result<Vec<u8>> {
        let type_int = self.read_bytes(1)?[0];
        let kind = type_int % 0x50;
        if kind != 0x30 && kind != 0x40 {
            return Err("Invalid key string type".into());
        }
        let mut result = self.read_until_null();
        let mut i = 0;
        while i < result.len() {
            if result[i] & 0x80 == 0 {
                result[i] = result[i].wrapping_sub(1);
            } else if element_size == 2 || result[i] & 0x40 == 0 {
                if i + 1 >= result.len() {
                    return Err("Bad two-byte key char".into());
                }
                let c = u16::from_be_bytes([result[i], result[i + 1]]);
                // d = c - 0x8000 - (-0x7f)
                let d = (c as i32 - 0x8000 + 0x7f) as u16;
                let bytes = d.to_be_bytes();
                result[i] = bytes[0];
                result[i + 1] = bytes[1];
            } else {
                return Err("Unsupported byte in key".into());
            }
            i += 1;
        }
        Ok(result)
    }

    fn decode_float(&mut self) -> Result<f64> {
        let type_byte = self.read_bytes(1)?[0];
        let kind = type_byte % 0x50;
        if kind != 0x10 && kind != 0x20 {
            return Err("Invalid key float type".into());
        }
        let take = self.remaining().min(8);
        let mut number_bytes = self.read_bytes(take)?;
        number_bytes.resize(8, 0);
        let mut int_value = i64::from_be_bytes(number_bytes.try_into().unwrap());
        if int_value & i64::MIN != 0 {
            int_value &= i64::MAX;
        } else {
            int_value = -int_value;
        }
        Ok(f64::from_be_bytes(int_value.to_be_bytes()))
    }
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
    all: Vec<JsValue>,
}

impl<'a> Decoder<'a> {
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, n: usize) -> Result<&[u8]> {
        if self.remaining() < n {
            return Err("Unexpected end of data".into());
        }
        let start = self.pos;
        self.pos += n;
        Ok(&self.buf[start..self.pos])
    }

    fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_f64(&mut self) -> Result<f64> {
        let b = self.read_bytes(8)?;
        Ok(f64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn align8(&mut self) {
        let offset = self.pos % 8;
        if offset != 0 {
            let skip = (8 - offset).min(self.remaining());
            self.pos += skip;
        }
    }

    fn peek_tag(&self) -> Result<(u32, u32)> {
        if self.remaining() < 8 {
            return Err("Unexpected end of data".into());
        }
        let pair = u64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
        Ok(((pair >> 32) as u32, (pair & 0xFFFF_FFFF) as u32))
    }

    fn read_tag_data(&mut self) -> Result<(u32, u32)> {
        Ok(self.peek_tag().map(|_| {
            let pair = u64::from_le_bytes(self.buf[self.pos..self.pos + 8].try_into().unwrap());
            self.pos += 8;
            ((pair >> 32) as u32, (pair & 0xFFFF_FFFF) as u32)
        })?)
    }

    fn decode_top(&mut self) -> Result<JsValue> {
        let (tag, _) = self.read_tag_data()?;
        if tag != HEADER {
            return Err("Header tag not found.".into());
        }
        let (peek, _) = self.peek_tag()?;
        if peek == TRANSFER_MAP_HEADER {
            return Err("Transfer Map is not supported.".into());
        }
        self.start_read()
    }

    fn decode_string(&mut self, data: u32) -> Result<String> {
        let number_chars = (data & 0x7FFF_FFFF) as usize;
        let latin1 = data & 0x8000_0000 != 0;
        if number_chars > MAX_LENGTH {
            return Err("Bad serialized string length".into());
        }
        if latin1 {
            let bytes = self.read_bytes(number_chars)?;
            if bytes.is_ascii() {
                // SAFETY: `is_ascii()` guarantees every byte is valid UTF-8.
                Ok(unsafe { std::str::from_utf8_unchecked(bytes) }.to_owned())
            } else {
                let mut s = String::with_capacity(number_chars * 2);
                for &b in bytes {
                    s.push(b as char);
                }
                Ok(s)
            }
        } else {
            let bytes = self.read_bytes(number_chars * 2)?;
            let mut s = String::with_capacity(number_chars * 2);
            for result in char::decode_utf16(
                bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]])),
            ) {
                s.push(result.unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            Ok(s)
        }
    }

    fn decode_bigint(&mut self, data: u32) -> Result<JsValue> {
        let length = (data & 0x7FFF_FFFF) as usize;
        let is_negative = data & 0x8000_0000 != 0;
        if length == 0 {
            return Ok(JsValue::BigInt(0));
        }
        let mut contents = Vec::with_capacity(length * 8);
        for _ in 0..length {
            contents.extend_from_slice(self.read_bytes(8)?);
        }
        // Little-endian two's complement into i128.
        let mut value: i128 = if is_negative { -1 } else { 0 };
        let bytes = &contents[..contents.len().min(16)];
        for (i, &b) in bytes.iter().enumerate() {
            let shift = (i * 8) as u32;
            let part = (b as i128) << shift;
            if is_negative {
                value = (value & !(0xFFi128 << shift)) | part;
            } else {
                value |= part;
            }
        }
        Ok(JsValue::BigInt(value))
    }

    fn decode_array_buffer(&mut self, buffer_type: u32, data: u32) -> Result<JsValue> {
        let number_bytes = if buffer_type == ARRAY_BUFFER_OBJECT {
            self.read_u64()? as usize
        } else if buffer_type == RESIZABLE_ARRAY_BUFFER_OBJECT {
            let n = self.read_u64()? as usize;
            let _max = self.read_u64()?;
            n
        } else {
            data as usize
        };
        let bytes = self.read_bytes(number_bytes)?.to_vec();
        Ok(JsValue::Bytes(bytes))
    }

    fn decode_typed_array(&mut self, _array_type: u32, _number_elements: u32) -> Result<JsValue> {
        let index = self.all.len();
        self.all.push(JsValue::Null);
        let value = self.start_read()?;
        let _byte_offset = self.read_u64()?;
        self.all[index] = value.clone();
        Ok(value)
    }

    fn read_blob_string(&mut self) -> Result<String> {
        let length = self.read_u64()? as usize;
        let bytes = self.read_bytes(length)?.to_vec();
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn decode_blob_or_file(&mut self, tag: u32, index: u32) -> Result<JsValue> {
        let _size = self.read_u64()?;
        let _mime_type = self.read_blob_string()?;
        if tag == SCT_BLOB {
            return Ok(JsValue::Blob {
                index: index as usize,
            });
        }
        if tag == SCT_FILE {
            let _last_modified = self.read_u64()?;
        }
        let _name = self.read_blob_string()?;
        Ok(JsValue::Blob {
            index: index as usize,
        })
    }

    fn decode_structured_clone_type(&mut self, tag: u32, data: u32) -> Result<JsValue> {
        match tag {
            SCT_URLSEARCHPARAMS => {
                let param_count = self.read_u32()? as usize;
                let _ = self.read_u32()?;
                let mut params = Vec::new();
                for _ in 0..param_count {
                    let key = self.read_blob_string()?;
                    let value = self.read_blob_string()?;
                    params.push(format!("('{key}', '{value}')"));
                }
                Ok(JsValue::Other(format!(
                    "URLSearchParams(params=[{}])",
                    params.join(", ")
                )))
            }
            SCT_FILELIST => {
                let mut files = Vec::new();
                for _ in 0..data {
                    let file_tag = self.read_u32()?;
                    let index = self.read_u32()?;
                    if file_tag != SCT_FILE {
                        return Err("Unexpected tag in FileList".into());
                    }
                    files.push(self.decode_blob_or_file(file_tag, index)?);
                }
                let _ = files;
                Ok(JsValue::Other("FileList()".into()))
            }
            SCT_BLOB | SCT_FILE | SCT_FILE_WITHOUT_LASTMODIFIEDDATE => {
                self.decode_blob_or_file(tag, data)
            }
            SCT_WASM_MODULE => {
                let _ = self.read_u32()?;
                let _ = self.read_u32()?;
                Ok(JsValue::Other("WasmModule".into()))
            }
            SCT_MUTABLEFILE => {
                let file_type = self.read_blob_string()?;
                let name = self.read_blob_string()?;
                Ok(JsValue::Other(format!(
                    "MutableFile(name='{name}', type='{file_type}')"
                )))
            }
            SCT_DIRECTORY => {
                let path = self.read_blob_string()?;
                Ok(JsValue::Other(format!("Directory(path='{path}')")))
            }
            _ => Err(format!("Unsupported StructuredCloneTag {tag:#x}")),
        }
    }

    fn decode_regexp(&mut self, flags: u32) -> Result<JsValue> {
        let (tag, string_data) = self.read_tag_data()?;
        if tag != STRING {
            return Err("String tag not found".into());
        }
        let pattern = self.decode_string(string_data)?;
        Ok(JsValue::RegExp {
            pattern,
            flags: flags.to_string(),
        })
    }

    fn property_key(value: &JsValue) -> String {
        match value {
            JsValue::Str(s) => s.clone(),
            JsValue::Int(i) => i.to_string(),
            JsValue::BigInt(i) => i.to_string(),
            JsValue::Float(f) => format!("{f}"),
            JsValue::Bool(b) => (if *b { "True" } else { "False" }).to_string(),
            JsValue::Null => "None".into(),
            JsValue::Undefined => "undefined".into(),
            _ => "<key>".into(),
        }
    }

    fn as_index(value: &JsValue) -> Option<usize> {
        match value {
            JsValue::Int(i) if *i >= 0 => Some(*i as usize),
            JsValue::Float(f) if *f >= 0.0 && f.fract() == 0.0 => Some(*f as usize),
            _ => None,
        }
    }

    fn start_read(&mut self) -> Result<JsValue> {
        let (tag, data) = self.read_tag_data()?;
        let value = match tag {
            NULL => JsValue::Null,
            UNDEFINED => JsValue::Undefined,
            INT32 => JsValue::Int(data as i32 as i64),
            BOOLEAN => JsValue::Bool(data != 0),
            BOOLEAN_OBJECT => {
                let v = JsValue::Bool(data != 0);
                self.all.push(v.clone());
                v
            }
            STRING => JsValue::Str(self.decode_string(data)?),
            STRING_OBJECT => {
                let v = JsValue::Str(self.decode_string(data)?);
                self.all.push(v.clone());
                v
            }
            NUMBER_OBJECT => {
                let v = JsValue::Float(self.read_f64()?);
                self.all.push(v.clone());
                v
            }
            BIGINT => self.decode_bigint(data)?,
            BIGINT_OBJECT => {
                let v = self.decode_bigint(data)?;
                self.all.push(v.clone());
                v
            }
            DATE_OBJECT => {
                let timestamp = self.read_f64()?;
                let v = JsValue::Date(timestamp);
                self.all.push(v.clone());
                v
            }
            REGEXP_OBJECT => {
                let v = self.decode_regexp(data)?;
                self.all.push(v.clone());
                v
            }
            ARRAY_OBJECT => self.decode_array_object(data)?,
            OBJECT_OBJECT => self.decode_object_object(false)?,
            MAP_OBJECT => self.decode_object_object(true)?,
            SET_OBJECT => self.decode_set_object()?,
            BACK_REFERENCE_OBJECT => self
                .all
                .get(data as usize)
                .cloned()
                .ok_or_else(|| "Bad back reference".to_string())?,
            ARRAY_BUFFER_OBJECT_V2 | ARRAY_BUFFER_OBJECT | RESIZABLE_ARRAY_BUFFER_OBJECT => {
                let v = self.decode_array_buffer(tag, data)?;
                self.all.push(v.clone());
                v
            }
            SHARED_ARRAY_BUFFER_OBJECT | GROWABLE_SHARED_ARRAY_BUFFER_OBJECT | ERROR_OBJECT => {
                return Err(format!("Unsupported data type {tag:#x}"));
            }
            TYPED_ARRAY_OBJECT_V2 => {
                let array_type = self.read_u64()? as u32;
                self.decode_typed_array(array_type, data)?;
                JsValue::Null
            }
            TYPED_ARRAY_OBJECT => {
                let number_elements = self.read_u64()? as u32;
                self.decode_typed_array(data, number_elements)?
            }
            TYPED_ARRAY_V1_FIRST..=TYPED_ARRAY_V1_LAST => {
                return Err("V1 Array Buffer not supported".into());
            }
            _ if tag <= FLOAT_MAX => {
                let bits = ((tag as u64) << 32) | (data as u64);
                JsValue::Float(f64::from_bits(bits))
            }
            SCT_BLOB
            | SCT_FILE_WITHOUT_LASTMODIFIEDDATE
            | SCT_FILELIST
            | SCT_MUTABLEFILE
            | SCT_FILE
            | SCT_WASM_MODULE
            | SCT_URLSEARCHPARAMS
            | SCT_DIRECTORY => self.decode_structured_clone_type(tag, data)?,
            _ => return Err(format!("Unknown tag {tag:#x}")),
        };
        self.align8();
        Ok(value)
    }

    fn decode_array_object(&mut self, length: u32) -> Result<JsValue> {
        let index = self.all.len();
        self.all.push(JsValue::Null);
        let mut items = vec![JsValue::Null; length as usize];
        loop {
            self.align8();
            let (tag, _) = self.peek_tag()?;
            if tag == END_OF_KEYS {
                self.read_tag_data()?;
                break;
            }
            let key = self.start_read()?;
            let field = self.start_read()?;
            if let Some(i) = Self::as_index(&key) {
                if i < items.len() {
                    items[i] = field;
                }
            }
        }
        let value = JsValue::Array(items);
        self.all[index] = value.clone();
        Ok(value)
    }

    fn decode_object_object(&mut self, _is_map: bool) -> Result<JsValue> {
        let index = self.all.len();
        self.all.push(JsValue::Null);
        let mut entries: Vec<(String, JsValue)> = Vec::new();
        loop {
            self.align8();
            let (tag, _) = self.peek_tag()?;
            if tag == END_OF_KEYS {
                self.read_tag_data()?;
                break;
            }
            let key = self.start_read()?;
            if matches!(key, JsValue::Null) {
                break;
            }
            let field = self.start_read()?;
            object_set(&mut entries, Self::property_key(&key), field);
        }
        let value = JsValue::Object(entries);
        self.all[index] = value.clone();
        Ok(value)
    }

    fn decode_set_object(&mut self) -> Result<JsValue> {
        let index = self.all.len();
        self.all.push(JsValue::Null);
        let mut items = Vec::new();
        loop {
            self.align8();
            let (tag, _) = self.peek_tag()?;
            if tag == END_OF_KEYS {
                self.read_tag_data()?;
                break;
            }
            let key = self.start_read()?;
            if matches!(key, JsValue::Null) {
                break;
            }
            items.push(key);
        }
        let value = JsValue::Set(items);
        self.all[index] = value.clone();
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_ascii_string_key() {
        // Gecko IndexedDB string key: type byte 0x30, each ASCII byte + 1, then 0x00.
        assert!(matches!(decode_key(b"\x30bcd\x00"), Ok(JsValue::Str(s)) if s == "abc"));
    }

    #[test]
    fn decodes_number_keys() {
        // Auto-increment keys start with the float tag 0x10.
        let key = decode_key(b"\x10").unwrap();
        match key {
            JsValue::Float(f) => assert_eq!(f, 0.0),
            other => panic!("unexpected key: {other:?}"),
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode_value(b"not snappy data").is_err());
    }
}
