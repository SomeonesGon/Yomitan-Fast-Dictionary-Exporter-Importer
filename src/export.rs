//! Writes the Yomitan dictionary collection JSON or one ZIP per dictionary.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Number, Value};

use crate::discover::{fix_output_owner, Logger};
use crate::gecko::{self, JsValue};

/// Table metadata, matching what Dexie writes for Yomitan's "dict" database
/// (database version 60, Dexie version 6). Tables are in alphabetical order.
pub const TABLES: &[(&str, &str, bool)] = &[
    ("dictionaries", "++,title,version", false),
    ("kanji", "++,character,dictionary", false),
    ("kanjiMeta", "++,character,dictionary", false),
    ("media", "++id,dictionary,path", true),
    ("tagMeta", "++,dictionary,name", false),
    ("termMeta", "++,dictionary,expression", false),
    (
        "terms",
        "++id,dictionary,expression,expressionReverse,reading,readingReverse,sequence",
        true,
    ),
];
const DATABASE_VERSION: u32 = 6;

fn io_msg(err: impl std::fmt::Display) -> String {
    err.to_string()
}

pub fn connect_snapshot(sqlite_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        sqlite_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|err| {
        format!(
            "Could not open the Yomitan database ({err}). Try again, or close Firefox and try again."
        )
    })?;
    let setup = (|| -> rusqlite::Result<()> {
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        let _ = conn.execute_batch(
            "PRAGMA cache_size = -65536; PRAGMA mmap_size = 268435456; PRAGMA temp_store = MEMORY;",
        );
        conn.execute_batch("BEGIN")?;
        conn.query_row("SELECT 1 FROM sqlite_master LIMIT 1", [], |_| Ok(()))?;
        Ok(())
    })();
    if let Err(err) = setup {
        return Err(format!(
            "Could not open the Yomitan database ({err}). Try again, or close Firefox and try again."
        ));
    }
    Ok(conn)
}

fn text_from_ref(value: ValueRef) -> String {
    match value {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        _ => String::new(),
    }
}

fn store_ids(conn: &Connection) -> Result<Vec<(String, i64)>, String> {
    let mut stmt = conn
        .prepare("SELECT id, name FROM object_store")
        .map_err(io_msg)?;
    let mut rows = stmt.query([]).map_err(io_msg)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().map_err(io_msg)? {
        let id: i64 = row.get(0).map_err(io_msg)?;
        let name = text_from_ref(row.get_ref(1).map_err(io_msg)?);
        result.push((name, id));
    }
    Ok(result)
}

fn store_id_for(stores: &[(String, i64)], name: &str) -> Option<i64> {
    stores.iter().find(|(n, _)| n == name).map(|(_, id)| *id)
}

fn load_blob_files(sqlite_path: &Path, file_ids: &str) -> Vec<JsValue> {
    if file_ids.is_empty() {
        return Vec::new();
    }
    let files_dir = sqlite_path.with_extension("files");
    let mut blobs = Vec::new();
    let trimmed = file_ids.trim_matches('.');
    if trimmed.is_empty() {
        return blobs;
    }
    for token in trimmed.split(' ') {
        // Some Firefox versions separate ids with dots.
        for file_id in token.split('.').filter(|t| !t.is_empty()) {
            let Ok(number) = file_id.parse::<i64>() else {
                continue;
            };
            let blob_path = files_dir.join(number.unsigned_abs().to_string());
            if !blob_path.exists() {
                continue;
            }
            let value = match fs::read(&blob_path) {
                Ok(raw) => match gecko::decode_value(&raw) {
                    Ok(v) => v,
                    Err(_) => JsValue::Bytes(raw),
                },
                Err(_) => JsValue::Null,
            };
            blobs.push(value);
        }
    }
    blobs
}

fn decode_row_with_scratch(
    raw_key: &[u8],
    raw_data: Option<&[u8]>,
    file_ids: &str,
    sqlite_path: &Path,
    need_key: bool,
    scratch: &mut Vec<u8>,
) -> (JsValue, JsValue, Vec<JsValue>) {
    let key = if need_key {
        match gecko::decode_key(raw_key) {
            Ok(k) => k,
            Err(_) => JsValue::Bytes(raw_key.to_vec()),
        }
    } else {
        JsValue::Null
    };
    let mut value = match raw_data {
        Some(bytes) => match gecko::decode_value_with_scratch(bytes, scratch) {
            Ok(v) => v,
            Err(_) => JsValue::Bytes(bytes.to_vec()),
        },
        None => JsValue::Null,
    };
    let blobs = load_blob_files(sqlite_path, file_ids);
    // When Firefox externalizes a large value, the real record is in .files.
    for blob in &blobs {
        if matches!(blob, JsValue::Object(_) | JsValue::Array(_)) {
            value = blob.clone();
            break;
        }
    }
    (key, value, blobs)
}

fn for_each_row(
    conn: &Connection,
    store_id: i64,
    sqlite_path: &Path,
    need_key: bool,
    order_by_key: bool,
    mut f: impl FnMut(JsValue, JsValue, Vec<JsValue>) -> Result<(), String>,
) -> Result<(), String> {
    let sql = if order_by_key {
        "SELECT key, data, file_ids FROM object_data WHERE object_store_id = ? ORDER BY key"
    } else {
        "SELECT key, data, file_ids FROM object_data WHERE object_store_id = ?"
    };
    let mut stmt = conn.prepare(sql).map_err(io_msg)?;
    let mut rows = stmt.query([store_id]).map_err(io_msg)?;
    let mut int_key_buf = Vec::new();
    let mut int_data_buf = Vec::new();
    let mut scratch = Vec::new();
    while let Some(row) = rows.next().map_err(io_msg)? {
        let raw_key: &[u8] = if need_key {
            match row.get_ref(0).map_err(io_msg)? {
                ValueRef::Blob(b) | ValueRef::Text(b) => b,
                ValueRef::Integer(i) => {
                    int_key_buf.clear();
                    use std::io::Write as _;
                    let _ = write!(int_key_buf, "{i}");
                    &int_key_buf
                }
                _ => &[],
            }
        } else {
            &[]
        };
        let raw_data: Option<&[u8]> = match row.get_ref(1).map_err(io_msg)? {
            ValueRef::Blob(b) | ValueRef::Text(b) => Some(b),
            ValueRef::Integer(i) => {
                int_data_buf.clear();
                use std::io::Write as _;
                let _ = write!(int_data_buf, "{i}");
                Some(&int_data_buf)
            }
            _ => None,
        };
        let file_ids_ref = row.get_ref(2).map_err(io_msg)?;
        let file_ids_owned: String;
        let file_ids: &str = match file_ids_ref {
            ValueRef::Null => "",
            ValueRef::Text(b) | ValueRef::Blob(b) if b.is_empty() => "",
            other => {
                file_ids_owned = text_from_ref(other);
                &file_ids_owned
            }
        };
        let (key, value, blobs) = decode_row_with_scratch(
            raw_key,
            raw_data,
            file_ids,
            sqlite_path,
            need_key,
            &mut scratch,
        );
        f(key, value, blobs)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// JSON conversion for the Dexie collection export
// ---------------------------------------------------------------------------

#[cfg(test)]
fn escape_keypath(key: &str) -> String {
    key.replace('~', "~0").replace('.', "~1")
}

enum JsonVal {
    Undefined,
    Val(Value),
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Convert a decoded Firefox value to plain JSON, recording special types in
/// type_map the same way Dexie's exporter does.
#[cfg(test)]
fn to_plain(
    value: &JsValue,
    path: &str,
    type_map: &mut Map<String, Value>,
    blobs: &[JsValue],
) -> JsonVal {
    match value {
        JsValue::Null => JsonVal::Val(Value::Null),
        JsValue::Undefined => JsonVal::Undefined,
        JsValue::Bool(b) => JsonVal::Val(Value::Bool(*b)),
        JsValue::Int(i) => JsonVal::Val(Value::Number(Number::from(*i))),
        JsValue::BigInt(i) => {
            if let Ok(v) = i64::try_from(*i) {
                JsonVal::Val(Value::Number(Number::from(v)))
            } else {
                JsonVal::Val(Value::Number(
                    Number::from_f64(*i as f64).unwrap_or(0.into()),
                ))
            }
        }
        JsValue::Float(f) => {
            if f.is_nan() {
                type_map.insert(path.to_string(), Value::String("nan".into()));
                JsonVal::Val(Value::String("NaN".into()))
            } else if *f == f64::INFINITY {
                type_map.insert(path.to_string(), Value::String("infinity".into()));
                JsonVal::Val(Value::String("Infinity".into()))
            } else if *f == f64::NEG_INFINITY {
                type_map.insert(path.to_string(), Value::String("negativeInfinity".into()));
                JsonVal::Val(Value::String("-Infinity".into()))
            } else {
                JsonVal::Val(Value::Number(Number::from_f64(*f).unwrap_or(0.into())))
            }
        }
        JsValue::Str(s) => JsonVal::Val(Value::String(s.clone())),
        JsValue::Bytes(bytes) => {
            type_map.insert(path.to_string(), Value::String("arraybuffer".into()));
            JsonVal::Val(Value::String(b64(bytes)))
        }
        JsValue::Date(ms) => {
            type_map.insert(path.to_string(), Value::String("date".into()));
            JsonVal::Val(Value::Number(Number::from(ms.round() as i64)))
        }
        JsValue::Object(entries) => {
            let mut map = Map::new();
            for (key, item) in entries {
                let child_path = if path.is_empty() {
                    escape_keypath(key)
                } else {
                    format!("{path}.{}", escape_keypath(key))
                };
                if let JsonVal::Val(plain) = to_plain(item, &child_path, type_map, blobs) {
                    map.insert(key.clone(), plain);
                }
            }
            JsonVal::Val(Value::Object(map))
        }
        JsValue::Array(items) => {
            let mut result = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let child_path = if path.is_empty() {
                    index.to_string()
                } else {
                    format!("{path}.{index}")
                };
                match to_plain(item, &child_path, type_map, blobs) {
                    JsonVal::Val(plain) => result.push(plain),
                    JsonVal::Undefined => result.push(Value::Null),
                }
            }
            type_map.insert(path.to_string(), Value::String("arrayNonindexKeys".into()));
            JsonVal::Val(Value::Array(result))
        }
        JsValue::Set(items) => {
            let mut result = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let child_path = if path.is_empty() {
                    index.to_string()
                } else {
                    format!("{path}.{index}")
                };
                match to_plain(item, &child_path, type_map, blobs) {
                    JsonVal::Val(plain) => result.push(plain),
                    JsonVal::Undefined => result.push(Value::Null),
                }
            }
            type_map.insert(path.to_string(), Value::String("arrayNonindexKeys".into()));
            JsonVal::Val(Value::Array(result))
        }
        JsValue::Blob { index } => {
            let data = if !blobs.is_empty() {
                let idx = if *index < blobs.len() { *index } else { 0 };
                Some(&blobs[idx])
            } else {
                None
            };
            match data {
                Some(JsValue::Bytes(bytes)) => {
                    type_map.insert(path.to_string(), Value::String("arraybuffer".into()));
                    JsonVal::Val(Value::String(b64(bytes)))
                }
                Some(other) => to_plain(other, path, type_map, blobs),
                None => JsonVal::Val(Value::Null),
            }
        }
        JsValue::RegExp { pattern, flags } => {
            type_map.insert(path.to_string(), Value::String("regexp".into()));
            let mut map = Map::new();
            map.insert("source".into(), Value::String(pattern.clone()));
            map.insert("flags".into(), Value::String(flags.clone()));
            JsonVal::Val(Value::Object(map))
        }
        JsValue::Other(text) => JsonVal::Val(Value::String(text.clone())),
    }
}

#[cfg(test)]
fn key_to_plain(key: &JsValue) -> Value {
    match key {
        JsValue::Int(i) => Value::Number(Number::from(*i)),
        JsValue::BigInt(i) => Value::Number(Number::from(*i as i64)),
        JsValue::Float(f) if f.is_finite() && f.fract() == 0.0 => {
            Value::Number(Number::from(*f as i64))
        }
        JsValue::Float(f) => Value::Number(Number::from_f64(*f).unwrap_or(0.into())),
        JsValue::Str(s) => Value::String(s.clone()),
        JsValue::Bool(b) => Value::Bool(*b),
        JsValue::Bytes(bytes) => Value::String(b64(bytes)),
        JsValue::Null => Value::Null,
        other => Value::String(other.to_string()),
    }
}

#[cfg(test)]
pub fn encode_inbound_row(value: &JsValue, blobs: &[JsValue]) -> Value {
    let mut type_map = Map::new();
    let plain = match to_plain(value, "", &mut type_map, blobs) {
        JsonVal::Val(v) => v,
        JsonVal::Undefined => Value::Null,
    };
    match plain {
        Value::Object(mut map) => {
            if !type_map.is_empty() {
                map.insert("$types".into(), Value::Object(type_map));
            }
            Value::Object(map)
        }
        other => {
            let mut map = Map::new();
            map.insert("$".into(), other);
            if !type_map.is_empty() {
                let mut wrapped = Map::new();
                wrapped.insert("$".into(), Value::Object(type_map));
                map.insert("$types".into(), Value::Object(wrapped));
            }
            Value::Object(map)
        }
    }
}

#[cfg(test)]
pub fn encode_outbound_row(key: &JsValue, value: &JsValue, blobs: &[JsValue]) -> Value {
    let mut type_map = Map::new();
    let plain = match to_plain(value, "1", &mut type_map, blobs) {
        JsonVal::Val(v) => v,
        JsonVal::Undefined => Value::Null,
    };
    let mut wrapper = Map::new();
    wrapper.insert("".into(), Value::String("arrayNonindexKeys".into()));
    for (k, v) in type_map {
        wrapper.insert(k, v);
    }
    let mut inner = Map::new();
    inner.insert("$".into(), Value::Array(vec![key_to_plain(key), plain]));
    let mut outer_types = Map::new();
    outer_types.insert("$".into(), Value::Object(wrapper));
    inner.insert("$types".into(), Value::Object(outer_types));
    Value::Object(inner)
}

fn push_escaped_keypath(buf: &mut String, key: &str) {
    if !buf.is_empty() {
        buf.push('.');
    }
    if !key.contains('~') && !key.contains('.') {
        buf.push_str(key);
        return;
    }
    for ch in key.chars() {
        match ch {
            '~' => buf.push_str("~0"),
            '.' => buf.push_str("~1"),
            _ => buf.push(ch),
        }
    }
}

fn write_types_map<W: Write>(out: &mut W, types: &[(String, &'static str)]) -> io::Result<()> {
    out.write_all(b"{")?;
    for (idx, (path, kind)) in types.iter().enumerate() {
        if idx > 0 {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut *out, path).map_err(io::Error::other)?;
        out.write_all(b":")?;
        serde_json::to_writer(&mut *out, kind).map_err(io::Error::other)?;
    }
    out.write_all(b"}")
}

fn write_key_plain<W: Write>(out: &mut W, key: &JsValue) -> io::Result<()> {
    match key {
        JsValue::Int(i) => serde_json::to_writer(&mut *out, i).map_err(io::Error::other),
        JsValue::BigInt(i) => {
            let v = *i as i64;
            serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
        }
        JsValue::Float(f) if f.is_finite() && f.fract() == 0.0 => {
            let v = *f as i64;
            serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
        }
        JsValue::Float(f) => {
            let n = Number::from_f64(*f).unwrap_or_else(|| 0.into());
            serde_json::to_writer(&mut *out, &n).map_err(io::Error::other)
        }
        JsValue::Str(s) => serde_json::to_writer(&mut *out, s).map_err(io::Error::other),
        JsValue::Bool(b) => out.write_all(if *b { b"true" } else { b"false" }),
        JsValue::Bytes(bytes) => {
            let encoded = b64(bytes);
            serde_json::to_writer(&mut *out, &encoded).map_err(io::Error::other)
        }
        JsValue::Null => out.write_all(b"null"),
        other => {
            let s = other.to_string();
            serde_json::to_writer(&mut *out, &s).map_err(io::Error::other)
        }
    }
}

fn write_plain_js<W: Write>(
    out: &mut W,
    value: &JsValue,
    path_buf: &mut String,
    types: &mut Vec<(String, &'static str)>,
    blobs: &[JsValue],
) -> io::Result<()> {
    match value {
        JsValue::Null | JsValue::Undefined => out.write_all(b"null"),
        JsValue::Bool(b) => out.write_all(if *b { b"true" } else { b"false" }),
        JsValue::Int(i) => serde_json::to_writer(&mut *out, i).map_err(io::Error::other),
        JsValue::BigInt(i) => {
            if let Ok(v) = i64::try_from(*i) {
                serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
            } else {
                let n = Number::from_f64(*i as f64).unwrap_or_else(|| 0.into());
                serde_json::to_writer(&mut *out, &n).map_err(io::Error::other)
            }
        }
        JsValue::Float(f) => {
            if f.is_nan() {
                types.push((path_buf.clone(), "nan"));
                out.write_all(b"\"NaN\"")
            } else if *f == f64::INFINITY {
                types.push((path_buf.clone(), "infinity"));
                out.write_all(b"\"Infinity\"")
            } else if *f == f64::NEG_INFINITY {
                types.push((path_buf.clone(), "negativeInfinity"));
                out.write_all(b"\"-Infinity\"")
            } else {
                let n = Number::from_f64(*f).unwrap_or_else(|| 0.into());
                serde_json::to_writer(&mut *out, &n).map_err(io::Error::other)
            }
        }
        JsValue::Str(s) => serde_json::to_writer(&mut *out, s).map_err(io::Error::other),
        JsValue::Bytes(bytes) => {
            types.push((path_buf.clone(), "arraybuffer"));
            let encoded = b64(bytes);
            serde_json::to_writer(&mut *out, &encoded).map_err(io::Error::other)
        }
        JsValue::Date(ms) => {
            types.push((path_buf.clone(), "date"));
            let v = ms.round() as i64;
            serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
        }
        JsValue::Object(entries) => {
            out.write_all(b"{")?;
            let saved = path_buf.len();
            let mut first = true;
            for (key, item) in entries {
                if is_js_undefined(item, blobs) {
                    continue;
                }
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut *out, key).map_err(io::Error::other)?;
                out.write_all(b":")?;
                push_escaped_keypath(path_buf, key);
                write_plain_js(out, item, path_buf, types, blobs)?;
                path_buf.truncate(saved);
            }
            out.write_all(b"}")
        }
        JsValue::Array(items) | JsValue::Set(items) => {
            out.write_all(b"[")?;
            let saved = path_buf.len();
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.write_all(b",")?;
                }
                if !path_buf.is_empty() {
                    path_buf.push('.');
                }
                use std::fmt::Write as _;
                let _ = write!(path_buf, "{index}");
                write_plain_js(out, item, path_buf, types, blobs)?;
                path_buf.truncate(saved);
            }
            out.write_all(b"]")?;
            types.push((path_buf.clone(), "arrayNonindexKeys"));
            Ok(())
        }
        JsValue::Blob { index } => match resolve_blob(*index, blobs) {
            Some(JsValue::Bytes(bytes)) => {
                types.push((path_buf.clone(), "arraybuffer"));
                let encoded = b64(bytes);
                serde_json::to_writer(&mut *out, &encoded).map_err(io::Error::other)
            }
            Some(other) => write_plain_js(out, other, path_buf, types, blobs),
            None => out.write_all(b"null"),
        },
        JsValue::RegExp { pattern, flags } => {
            types.push((path_buf.clone(), "regexp"));
            out.write_all(b"{\"source\":")?;
            serde_json::to_writer(&mut *out, pattern).map_err(io::Error::other)?;
            out.write_all(b",\"flags\":")?;
            serde_json::to_writer(&mut *out, flags).map_err(io::Error::other)?;
            out.write_all(b"}")
        }
        JsValue::Other(text) => serde_json::to_writer(&mut *out, text).map_err(io::Error::other),
    }
}

fn write_inbound_row<W: Write>(
    out: &mut W,
    value: &JsValue,
    blobs: &[JsValue],
    path_buf: &mut String,
    types: &mut Vec<(String, &'static str)>,
) -> io::Result<()> {
    path_buf.clear();
    types.clear();
    let resolved = match value {
        JsValue::Blob { index } => resolve_blob(*index, blobs).unwrap_or(&JsValue::Null),
        other => other,
    };
    if let JsValue::Object(entries) = resolved {
        out.write_all(b"{")?;
        let mut first = true;
        for (key, item) in entries {
            if is_js_undefined(item, blobs) {
                continue;
            }
            if !first {
                out.write_all(b",")?;
            }
            first = false;
            serde_json::to_writer(&mut *out, key).map_err(io::Error::other)?;
            out.write_all(b":")?;
            push_escaped_keypath(path_buf, key);
            write_plain_js(out, item, path_buf, types, blobs)?;
            path_buf.clear();
        }
        if !types.is_empty() {
            if !first {
                out.write_all(b",")?;
            }
            out.write_all(b"\"$types\":")?;
            write_types_map(out, types)?;
        }
        out.write_all(b"}")
    } else {
        out.write_all(b"{\"$\":")?;
        write_plain_js(out, resolved, path_buf, types, blobs)?;
        if !types.is_empty() {
            out.write_all(b",\"$types\":{\"$\":")?;
            write_types_map(out, types)?;
            out.write_all(b"}")?;
        }
        out.write_all(b"}")
    }
}

fn write_outbound_row<W: Write>(
    out: &mut W,
    key: &JsValue,
    value: &JsValue,
    blobs: &[JsValue],
    path_buf: &mut String,
    types: &mut Vec<(String, &'static str)>,
) -> io::Result<()> {
    path_buf.clear();
    path_buf.push('1');
    types.clear();
    types.push((String::new(), "arrayNonindexKeys"));
    out.write_all(b"{\"$\":[")?;
    write_key_plain(out, key)?;
    out.write_all(b",")?;
    write_plain_js(out, value, path_buf, types, blobs)?;
    out.write_all(b"],\"$types\":{\"$\":")?;
    write_types_map(out, types)?;
    out.write_all(b"}}")
}

// ---------------------------------------------------------------------------
// JSON conversion for dictionary bank rows
// ---------------------------------------------------------------------------

fn resolve_blob<'a>(index: usize, blobs: &'a [JsValue]) -> Option<&'a JsValue> {
    if blobs.is_empty() {
        return None;
    }
    let idx = if index < blobs.len() { index } else { 0 };
    Some(&blobs[idx])
}

fn to_json_value(value: Option<&JsValue>, blobs: &[JsValue]) -> JsonVal {
    let Some(value) = value else {
        return JsonVal::Val(Value::Null);
    };
    match value {
        JsValue::Null => JsonVal::Val(Value::Null),
        JsValue::Undefined => JsonVal::Undefined,
        JsValue::Bool(b) => JsonVal::Val(Value::Bool(*b)),
        JsValue::Int(i) => JsonVal::Val(Value::Number(Number::from(*i))),
        JsValue::BigInt(i) => {
            if let Ok(v) = i64::try_from(*i) {
                JsonVal::Val(Value::Number(Number::from(v)))
            } else {
                JsonVal::Val(Value::Number(
                    Number::from_f64(*i as f64).unwrap_or(0.into()),
                ))
            }
        }
        JsValue::Float(f) => JsonVal::Val(
            Number::from_f64(*f)
                .map(Value::Number)
                .unwrap_or(Value::Null),
        ),
        JsValue::Str(s) => JsonVal::Val(Value::String(s.clone())),
        JsValue::Bytes(bytes) => JsonVal::Val(Value::String(b64(bytes))),
        JsValue::Date(ms) => JsonVal::Val(Value::Number(Number::from(ms.round() as i64))),
        JsValue::Array(items) | JsValue::Set(items) => {
            let mut result = Vec::with_capacity(items.len());
            for item in items {
                match to_json_value(Some(item), blobs) {
                    JsonVal::Val(v) => result.push(v),
                    JsonVal::Undefined => result.push(Value::Null),
                }
            }
            JsonVal::Val(Value::Array(result))
        }
        JsValue::Object(entries) => {
            let mut map = Map::new();
            for (key, item) in entries {
                if let JsonVal::Val(v) = to_json_value(Some(item), blobs) {
                    map.insert(key.clone(), v);
                }
            }
            JsonVal::Val(Value::Object(map))
        }
        JsValue::Blob { index } => match resolve_blob(*index, blobs) {
            Some(JsValue::Bytes(bytes)) => JsonVal::Val(Value::String(b64(bytes))),
            Some(other) => to_json_value(Some(other), blobs),
            None => JsonVal::Val(Value::Null),
        },
        JsValue::RegExp { pattern, flags } => {
            let mut map = Map::new();
            map.insert("source".into(), Value::String(pattern.clone()));
            map.insert("flags".into(), Value::String(flags.clone()));
            JsonVal::Val(Value::Object(map))
        }
        JsValue::Other(text) => JsonVal::Val(Value::String(text.clone())),
    }
}

/// Python `str(value)` for a JSON value.
fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr(&Value::String(k.clone())), py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        other => py_str(other),
    }
}

fn field(row: &JsValue, name: &str, blobs: &[JsValue]) -> Option<Value> {
    match to_json_value(row.get(name), blobs) {
        JsonVal::Undefined => None,
        JsonVal::Val(v) => Some(v),
    }
}

fn string_field(row: &JsValue, name: &str) -> String {
    match field(row, name, &[]) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s,
        Some(other) => py_str(&other),
    }
}

fn string_field_default(row: &JsValue, name: &str, default: &str) -> String {
    let value = string_field(row, name);
    if value.is_empty() {
        default.to_string()
    } else {
        value
    }
}

fn borrow_string_field<'a>(row: &'a JsValue, name: &str) -> Option<&'a str> {
    match row.get(name) {
        Some(JsValue::Str(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn is_js_undefined(value: &JsValue, blobs: &[JsValue]) -> bool {
    match value {
        JsValue::Undefined => true,
        JsValue::Blob { index } => resolve_blob(*index, blobs)
            .is_some_and(|resolved| is_js_undefined(resolved, blobs)),
        _ => false,
    }
}

fn write_js_value<W: Write>(
    out: &mut W,
    value: Option<&JsValue>,
    blobs: &[JsValue],
) -> io::Result<()> {
    write_js_value_inner(out, value, blobs, false)
}

fn write_js_value_inner<W: Write>(
    out: &mut W,
    value: Option<&JsValue>,
    blobs: &[JsValue],
    sanitize_sc_img: bool,
) -> io::Result<()> {
    let Some(value) = value else {
        return out.write_all(b"null");
    };
    match value {
        JsValue::Null | JsValue::Undefined => out.write_all(b"null"),
        JsValue::Bool(b) => out.write_all(if *b { b"true" } else { b"false" }),
        JsValue::Int(i) => serde_json::to_writer(&mut *out, i).map_err(io::Error::other),
        JsValue::BigInt(i) => {
            if let Ok(v) = i64::try_from(*i) {
                serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
            } else {
                let n = Number::from_f64(*i as f64).unwrap_or_else(|| 0.into());
                serde_json::to_writer(&mut *out, &n).map_err(io::Error::other)
            }
        }
        JsValue::Float(f) => {
            if let Some(n) = Number::from_f64(*f) {
                serde_json::to_writer(&mut *out, &n).map_err(io::Error::other)
            } else {
                out.write_all(b"null")
            }
        }
        JsValue::Str(s) => serde_json::to_writer(&mut *out, s).map_err(io::Error::other),
        JsValue::Bytes(bytes) => {
            let encoded = b64(bytes);
            serde_json::to_writer(&mut *out, &encoded).map_err(io::Error::other)
        }
        JsValue::Date(ms) => {
            let v = ms.round() as i64;
            serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
        }
        JsValue::Array(items) | JsValue::Set(items) => {
            out.write_all(b"[")?;
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.write_all(b",")?;
                }
                write_js_value_inner(out, Some(item), blobs, sanitize_sc_img)?;
            }
            out.write_all(b"]")
        }
        JsValue::Object(entries) => {
            // Structured-content `img` nodes do not allow `preferredWidth` /
            // `preferredHeight` in Yomitan's term-bank v3 schema (`width` / `height`
            // are used instead).
            let is_sc_img = sanitize_sc_img
                && entries
                    .iter()
                    .any(|(k, v)| k == "tag" && matches!(v, JsValue::Str(s) if s == "img"));
            let has_width = is_sc_img
                && entries
                    .iter()
                    .any(|(k, v)| k == "width" && !is_js_undefined(v, blobs));
            let has_height = is_sc_img
                && entries
                    .iter()
                    .any(|(k, v)| k == "height" && !is_js_undefined(v, blobs));
            out.write_all(b"{")?;
            let mut first = true;
            for (key, item) in entries {
                if is_js_undefined(item, blobs) {
                    continue;
                }
                let out_key: &str = if is_sc_img && key == "preferredWidth" {
                    if has_width {
                        continue;
                    }
                    "width"
                } else if is_sc_img && key == "preferredHeight" {
                    if has_height {
                        continue;
                    }
                    "height"
                } else {
                    key.as_str()
                };
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(&mut *out, out_key).map_err(io::Error::other)?;
                out.write_all(b":")?;
                write_js_value_inner(out, Some(item), blobs, sanitize_sc_img)?;
            }
            out.write_all(b"}")
        }
        JsValue::Blob { index } => match resolve_blob(*index, blobs) {
            Some(JsValue::Bytes(bytes)) => {
                let encoded = b64(bytes);
                serde_json::to_writer(&mut *out, &encoded).map_err(io::Error::other)
            }
            Some(other) => write_js_value_inner(out, Some(other), blobs, sanitize_sc_img),
            None => out.write_all(b"null"),
        },
        JsValue::RegExp { pattern, flags } => {
            out.write_all(b"{\"source\":")?;
            serde_json::to_writer(&mut *out, pattern).map_err(io::Error::other)?;
            out.write_all(b",\"flags\":")?;
            serde_json::to_writer(&mut *out, flags).map_err(io::Error::other)?;
            out.write_all(b"}")
        }
        JsValue::Other(text) => serde_json::to_writer(&mut *out, text).map_err(io::Error::other),
    }
}

fn write_string_field<W: Write>(out: &mut W, row: &JsValue, name: &str) -> io::Result<()> {
    match row.get(name) {
        None | Some(JsValue::Null) | Some(JsValue::Undefined) => out.write_all(b"\"\""),
        Some(JsValue::Str(s)) => serde_json::to_writer(&mut *out, s).map_err(io::Error::other),
        Some(_) => {
            let s = string_field(row, name);
            serde_json::to_writer(&mut *out, &s).map_err(io::Error::other)
        }
    }
}

fn write_number_field<W: Write>(out: &mut W, row: &JsValue, name: &str) -> io::Result<()> {
    match row.get(name) {
        Some(JsValue::Int(i)) => serde_json::to_writer(&mut *out, i).map_err(io::Error::other),
        Some(JsValue::BigInt(i)) => {
            if let Ok(v) = i64::try_from(*i) {
                serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
            } else if let Some(n) = Number::from_f64(*i as f64) {
                serde_json::to_writer(&mut *out, &n).map_err(io::Error::other)
            } else {
                out.write_all(b"0")
            }
        }
        Some(JsValue::Float(f)) => {
            if f.is_finite()
                && f.fract() == 0.0
                && *f >= i64::MIN as f64
                && *f <= i64::MAX as f64
            {
                let v = *f as i64;
                serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
            } else if let Some(n) = Number::from_f64(*f) {
                serde_json::to_writer(&mut *out, &n).map_err(io::Error::other)
            } else {
                out.write_all(b"0")
            }
        }
        Some(JsValue::Date(ms)) => {
            let v = ms.round() as i64;
            serde_json::to_writer(&mut *out, &v).map_err(io::Error::other)
        }
        _ => out.write_all(b"0"),
    }
}

fn write_list_field<W: Write>(
    out: &mut W,
    row: &JsValue,
    name: &str,
    blobs: &[JsValue],
    sanitize_sc_img: bool,
) -> io::Result<()> {
    match row.get(name) {
        Some(v @ (JsValue::Array(_) | JsValue::Set(_))) => {
            write_js_value_inner(out, Some(v), blobs, sanitize_sc_img)
        }
        Some(JsValue::Blob { index }) => match resolve_blob(*index, blobs) {
            Some(v @ (JsValue::Array(_) | JsValue::Set(_))) => {
                write_js_value_inner(out, Some(v), blobs, sanitize_sc_img)
            }
            _ => out.write_all(b"[]"),
        },
        _ => out.write_all(b"[]"),
    }
}

fn write_dict_field<W: Write>(
    out: &mut W,
    row: &JsValue,
    name: &str,
    blobs: &[JsValue],
) -> io::Result<()> {
    match row.get(name) {
        Some(v @ JsValue::Object(_)) => write_js_value(out, Some(v), blobs),
        Some(JsValue::Blob { index }) => match resolve_blob(*index, blobs) {
            Some(v @ JsValue::Object(_)) => write_js_value(out, Some(v), blobs),
            _ => out.write_all(b"{}"),
        },
        _ => out.write_all(b"{}"),
    }
}

fn write_term_bank_row<W: Write>(out: &mut W, row: &JsValue, blobs: &[JsValue]) -> io::Result<()> {
    out.write_all(b"[")?;
    write_string_field(out, row, "expression")?;
    out.write_all(b",")?;
    write_string_field(out, row, "reading")?;
    out.write_all(b",")?;
    match row.get("definitionTags") {
        None | Some(JsValue::Null) | Some(JsValue::Undefined) => out.write_all(b"null")?,
        Some(JsValue::Str(s)) => serde_json::to_writer(&mut *out, s).map_err(io::Error::other)?,
        Some(_) => match field(row, "definitionTags", blobs) {
            None | Some(Value::Null) => out.write_all(b"null")?,
            Some(Value::String(s)) => {
                serde_json::to_writer(&mut *out, &s).map_err(io::Error::other)?
            }
            Some(other) => {
                let s = py_str(&other);
                serde_json::to_writer(&mut *out, &s).map_err(io::Error::other)?;
            }
        },
    }
    out.write_all(b",")?;
    write_string_field(out, row, "rules")?;
    out.write_all(b",")?;
    write_number_field(out, row, "score")?;
    out.write_all(b",")?;
    write_list_field(out, row, "glossary", blobs, true)?;
    out.write_all(b",")?;
    write_number_field(out, row, "sequence")?;
    out.write_all(b",")?;
    write_string_field(out, row, "termTags")?;
    out.write_all(b"]")
}

fn write_term_meta_bank_row<W: Write>(
    out: &mut W,
    row: &JsValue,
    blobs: &[JsValue],
) -> io::Result<()> {
    out.write_all(b"[")?;
    write_string_field(out, row, "expression")?;
    out.write_all(b",")?;
    write_string_field(out, row, "mode")?;
    out.write_all(b",")?;
    match row.get("data") {
        Some(v) if !is_js_undefined(v, blobs) => write_js_value(out, Some(v), blobs)?,
        _ => out.write_all(b"null")?,
    }
    out.write_all(b"]")
}

fn write_kanji_bank_row<W: Write>(
    out: &mut W,
    row: &JsValue,
    blobs: &[JsValue],
) -> io::Result<()> {
    out.write_all(b"[")?;
    write_string_field(out, row, "character")?;
    out.write_all(b",")?;
    write_string_field(out, row, "onyomi")?;
    out.write_all(b",")?;
    write_string_field(out, row, "kunyomi")?;
    out.write_all(b",")?;
    write_string_field(out, row, "tags")?;
    out.write_all(b",")?;
    write_list_field(out, row, "meanings", blobs, false)?;
    out.write_all(b",")?;
    write_dict_field(out, row, "stats", blobs)?;
    out.write_all(b"]")
}

fn write_kanji_meta_bank_row<W: Write>(
    out: &mut W,
    row: &JsValue,
    blobs: &[JsValue],
) -> io::Result<()> {
    out.write_all(b"[")?;
    write_string_field(out, row, "character")?;
    out.write_all(b",")?;
    write_string_field(out, row, "mode")?;
    out.write_all(b",")?;
    match row.get("data") {
        Some(v) if !is_js_undefined(v, blobs) => write_js_value(out, Some(v), blobs)?,
        _ => out.write_all(b"null")?,
    }
    out.write_all(b"]")
}

fn write_tag_bank_row<W: Write>(
    out: &mut W,
    row: &JsValue,
    _blobs: &[JsValue],
) -> io::Result<()> {
    out.write_all(b"[")?;
    write_string_field(out, row, "name")?;
    out.write_all(b",")?;
    write_string_field(out, row, "category")?;
    out.write_all(b",")?;
    write_number_field(out, row, "order")?;
    out.write_all(b",")?;
    write_string_field(out, row, "notes")?;
    out.write_all(b",")?;
    write_number_field(out, row, "score")?;
    out.write_all(b"]")
}

type WriteBankFn = fn(&mut Vec<u8>, &JsValue, &[JsValue]) -> io::Result<()>;

fn zip_bank(table_name: &str) -> Option<(&'static str, WriteBankFn)> {
    match table_name {
        "terms" => Some(("term_bank", write_term_bank_row)),
        "termMeta" => Some(("term_meta_bank", write_term_meta_bank_row)),
        "kanji" => Some(("kanji_bank", write_kanji_bank_row)),
        "kanjiMeta" => Some(("kanji_meta_bank", write_kanji_meta_bank_row)),
        "tagMeta" => Some(("tag_bank", write_tag_bank_row)),
        _ => None,
    }
}

#[cfg(test)]
fn number_value(value: &Value) -> Option<Number> {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(Number::from(i))
            } else if let Some(u) = n.as_u64() {
                Some(Number::from(u))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64
                {
                    Some(Number::from(f as i64))
                } else {
                    Number::from_f64(f)
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
fn number_field(row: &JsValue, name: &str) -> Value {
    match field(row, name, &[]).as_ref().and_then(number_value) {
        Some(n) => Value::Number(n),
        None => Value::Number(Number::from(0)),
    }
}

#[cfg(test)]
fn list_field(row: &JsValue, name: &str, blobs: &[JsValue]) -> Vec<Value> {
    match field(row, name, blobs) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

#[cfg(test)]
fn term_bank_row(row: &JsValue, blobs: &[JsValue]) -> Value {
    let definition_tags = match field(row, "definitionTags", blobs) {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => Value::String(s),
        Some(other) => Value::String(py_str(&other)),
    };
    Value::Array(vec![
        Value::String(string_field(row, "expression")),
        Value::String(string_field(row, "reading")),
        definition_tags,
        Value::String(string_field(row, "rules")),
        number_field(row, "score"),
        Value::Array(list_field(row, "glossary", blobs)),
        number_field(row, "sequence"),
        Value::String(string_field(row, "termTags")),
    ])
}

#[cfg(test)]
fn tag_bank_row(row: &JsValue, blobs: &[JsValue]) -> Value {
    let _ = blobs;
    Value::Array(vec![
        Value::String(string_field(row, "name")),
        Value::String(string_field(row, "category")),
        number_field(row, "order"),
        Value::String(string_field(row, "notes")),
        number_field(row, "score"),
    ])
}

const INDEX_STRING_FIELDS: &[&str] = &[
    "minimumYomitanVersion",
    "author",
    "url",
    "description",
    "attribution",
    "sourceLanguage",
    "targetLanguage",
    "frequencyMode",
];

fn dictionary_index(row: &JsValue) -> Value {
    let title = string_field(row, "title");
    let revision = string_field_default(row, "revision", "0");
    // The importer rejects updatable dictionaries without URLs, so only keep
    // isUpdatable when both URLs are present.
    let index_url = string_field(row, "indexUrl");
    let download_url = string_field(row, "downloadUrl");
    let has_url = !index_url.is_empty() && !download_url.is_empty();
    let mut index = Map::new();
    index.insert("title".into(), Value::String(title));
    index.insert("revision".into(), Value::String(revision));
    index.insert("format".into(), Value::Number(Number::from(3)));
    if row.get("sequenced").is_some_and(|v| v.is_truthy()) {
        index.insert("sequenced".into(), Value::Bool(true));
    }
    for name in INDEX_STRING_FIELDS {
        let value = string_field(row, name);
        if !value.is_empty() {
            index.insert((*name).into(), Value::String(value));
        }
    }
    if row.get("isUpdatable").is_some_and(|v| v.is_truthy()) && has_url {
        index.insert("isUpdatable".into(), Value::Bool(true));
        index.insert("indexUrl".into(), Value::String(index_url));
        index.insert("downloadUrl".into(), Value::String(download_url));
    }
    Value::Object(index)
}

fn safe_zip_name(title: &str, used: &mut std::collections::HashSet<String>) -> String {
    let mut name = String::new();
    for ch in title.chars() {
        let bad = matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            || (ch as u32) < 0x20;
        name.push(if bad { '_' } else { ch });
    }
    let name = name.trim().trim_matches('.').to_string();
    let name = if name.is_empty() {
        "dictionary".to_string()
    } else {
        name
    };
    let mut candidate = format!("{name}.zip");
    let mut counter = 2;
    while used.contains(&candidate.to_lowercase()) {
        candidate = format!("{name} ({counter}).zip");
        counter += 1;
    }
    used.insert(candidate.to_lowercase());
    candidate
}

fn safe_media_path(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn bytes_from_numbers(items: &[Value]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let n = item.as_i64()?;
        if !(0..=255).contains(&n) {
            return None;
        }
        out.push(n as u8);
    }
    Some(out)
}

fn media_bytes(row: &JsValue, blobs: &[JsValue]) -> Option<Vec<u8>> {
    let content = row.get("content")?;
    match content {
        JsValue::Bytes(bytes) => Some(bytes.clone()),
        JsValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    JsValue::Int(i) if (0..=255).contains(i) => out.push(*i as u8),
                    _ => return None,
                }
            }
            Some(out)
        }
        JsValue::Blob { index } => match resolve_blob(*index, blobs) {
            Some(JsValue::Bytes(bytes)) => Some(bytes.clone()),
            Some(other) => match to_json_value(Some(other), blobs) {
                JsonVal::Val(Value::Array(items)) => bytes_from_numbers(&items),
                _ => None,
            },
            None => None,
        },
        _ => None,
    }
}

fn replace_file(tmp: &Path, dest: &Path) -> io::Result<()> {
    match fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(err) => {
            // Windows does not replace an existing file with rename.
            if dest.exists() && fs::remove_file(dest).is_ok() {
                fs::rename(tmp, dest)
            } else {
                Err(err)
            }
        }
    }
}

fn python_repr_str(text: &str) -> String {
    format!("'{text}'")
}

const MAX_BANK_ROWS: usize = 10_000;

struct BankWriter {
    dir: PathBuf,
    prefix: &'static str,
    bank_index: usize,
    file: BufWriter<File>,
    count: usize,
}

impl BankWriter {
    fn open_file(dir: &Path, prefix: &str, bank_index: usize) -> io::Result<BufWriter<File>> {
        let path = dir.join(format!("{prefix}_{bank_index}.json"));
        let mut file = BufWriter::with_capacity(1024 * 1024, File::create(path)?);
        file.write_all(b"[")?;
        Ok(file)
    }

    fn create(dir: PathBuf, prefix: &'static str) -> io::Result<Self> {
        let file = Self::open_file(&dir, prefix, 1)?;
        Ok(Self {
            dir,
            prefix,
            bank_index: 1,
            file,
            count: 0,
        })
    }

    fn rotate(&mut self) -> Result<(), String> {
        self.file.write_all(b"]").map_err(io_msg)?;
        self.file.flush().map_err(io_msg)?;
        self.bank_index += 1;
        self.file = Self::open_file(&self.dir, self.prefix, self.bank_index).map_err(io_msg)?;
        self.count = 0;
        Ok(())
    }

    fn add_raw_batch(&mut self, buf: &[u8], count: usize) -> Result<(), String> {
        if count == 0 {
            return Ok(());
        }
        if self.count >= MAX_BANK_ROWS {
            self.rotate()?;
        }
        if self.count > 0 {
            self.file.write_all(b",").map_err(io_msg)?;
        }
        self.file.write_all(buf).map_err(io_msg)?;
        self.count += count;
        Ok(())
    }

    fn close(mut self) -> Result<(), String> {
        self.file.write_all(b"]").map_err(io_msg)?;
        self.file.flush().map_err(io_msg)?;
        Ok(())
    }
}

struct TempDir {
    path: PathBuf,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn make_work_dir(output_dir: &Path) -> Result<TempDir, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for attempt in 0..100u32 {
        let path = output_dir.join(format!(
            ".yomitan-zips-{}-{stamp}-{attempt}",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(TempDir { path }),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("Could not create work folder: {err}")),
        }
    }
    Err("Could not create work folder".into())
}

fn collect_files(dir: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, base, out)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(base).unwrap_or(&path);
            let rel_name = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel_name, path));
        }
    }
    Ok(())
}

fn zip_directory(dir: &Path, zip_path: &Path) -> Result<(), String> {
    let tmp_zip = zip_path.with_file_name(format!(
        "{}.partial",
        zip_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let result = (|| -> Result<(), String> {
        let file = File::create(&tmp_zip).map_err(io_msg)?;
        let buffered = BufWriter::with_capacity(1024 * 1024, file);
        let mut writer = zip::ZipWriter::new(buffered);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(1))
            .large_file(true);
        let mut files = Vec::new();
        collect_files(dir, dir, &mut files).map_err(io_msg)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (arcname, path) in files {
            writer.start_file(arcname, options).map_err(io_msg)?;
            let mut src = BufReader::with_capacity(1024 * 1024, File::open(&path).map_err(io_msg)?);
            io::copy(&mut src, &mut writer).map_err(io_msg)?;
        }
        let mut buffered = writer.finish().map_err(io_msg)?;
        buffered.flush().map_err(io_msg)?;
        replace_file(&tmp_zip, zip_path).map_err(io_msg)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_zip);
    }
    result
}

fn finish_banks(writers: &mut [Option<BankWriter>]) -> Result<(), String> {
    for slot in writers.iter_mut() {
        if let Some(writer) = slot.take() {
            writer.close()?;
        }
    }
    Ok(())
}

fn print_count(log: Logger, total_done: &mut usize) {
    *total_done += 1;
    if *total_done % 2000 == 0 {
        log(&format!("  exported {} rows...", *total_done));
    }
}

pub fn export_collection(
    sqlite_path: &Path,
    output_path: &Path,
    log: Logger,
) -> Result<(), String> {
    let conn = connect_snapshot(sqlite_path)?;
    let stores = store_ids(&conn)?;
    const ROW_COUNT_WIDTH: usize = 20;
    let mut header = Vec::with_capacity(512);
    header.extend_from_slice(b"{\"formatName\":\"dexie\",\"formatVersion\":1,\"data\":{");
    header.extend_from_slice(b"\"databaseName\":\"dict\",");
    write!(header, "\"databaseVersion\":{DATABASE_VERSION},\"tables\":[").map_err(io_msg)?;
    let mut row_count_offsets: Vec<u64> = Vec::with_capacity(TABLES.len());
    for (i, (name, schema, _inbound)) in TABLES.iter().enumerate() {
        if i > 0 {
            header.push(b',');
        }
        header.extend_from_slice(b"{\"name\":");
        serde_json::to_writer(&mut header, &Value::String((*name).into())).map_err(io_msg)?;
        header.extend_from_slice(b",\"schema\":");
        serde_json::to_writer(&mut header, &Value::String((*schema).into())).map_err(io_msg)?;
        header.extend_from_slice(b",\"rowCount\":");
        row_count_offsets.push(header.len() as u64);
        write!(header, "{:>ROW_COUNT_WIDTH$}", 0u64).map_err(io_msg)?;
        header.push(b'}');
    }
    header.extend_from_slice(b"],\"data\":[");
    let mut table_counts: Vec<u64> = vec![0; TABLES.len()];

    let tmp_path = output_path.with_file_name(format!(
        "{}.partial",
        output_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let result = (|| -> Result<(), String> {
        let file = File::create(&tmp_path).map_err(io_msg)?;
        let out_state = Mutex::new((BufWriter::with_capacity(4 * 1024 * 1024, file), false));
        {
            let out = &mut out_state.lock().unwrap().0;
            out.write_all(&header).map_err(io_msg)?;
        }
        let decode_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);
        let mut first_table = true;
        let mut total_done: usize = 0;
        for (table_idx, (name, _schema, inbound)) in TABLES.iter().enumerate() {
            {
                let mut guard = out_state.lock().unwrap();
                let out = &mut guard.0;
                if !first_table {
                    out.write_all(b",").map_err(io_msg)?;
                }
                first_table = false;
                out.write_all(b"{\"tableName\":").map_err(io_msg)?;
                serde_json::to_writer(&mut *out, &Value::String((*name).into())).map_err(io_msg)?;
                write!(
                    out,
                    ",\"inbound\":{},\"rows\":[",
                    if *inbound { "true" } else { "false" }
                )
                .map_err(io_msg)?;
                guard.1 = false;
            }
            if let Some(store_id) = store_id_for(&stores, name) {
                if decode_workers > 1 {
                    struct CollectionSlabBatch {
                        slab: Vec<u8>,
                        rows: Vec<((usize, usize), Option<(usize, usize)>, (usize, usize))>,
                    }
                    const BATCH_ROWS: usize = 1024;
                    const BATCH_SLAB_LIMIT: usize = 1024 * 1024;
                    let first_err: Mutex<Option<String>> = Mutex::new(None);
                    let first_err_ref = &first_err;
                    let out_ref = &out_state;
                    let need_key = !*inbound;
                    let (tx, rx) = mpsc::sync_channel::<CollectionSlabBatch>(decode_workers * 2);
                    let rx = Mutex::new(rx);
                    let rx_ref = &rx;

                    let read_res: Result<(), String> = std::thread::scope(|scope| {
                        for _ in 0..decode_workers {
                            scope.spawn(move || {
                                let mut batch_buf = Vec::with_capacity(512 * 1024);
                                let mut scratch = Vec::with_capacity(16 * 1024);
                                let mut path_buf = String::with_capacity(128);
                                let mut types = Vec::with_capacity(16);
                                loop {
                                    if first_err_ref.lock().unwrap().is_some() {
                                        break;
                                    }
                                    let batch = {
                                        let guard = rx_ref.lock().unwrap();
                                        guard.recv()
                                    };
                                    let Ok(batch) = batch else {
                                        break;
                                    };
                                    batch_buf.clear();
                                    let mut chunk_count = 0usize;
                                    for ((k_start, k_end), data_range, (f_start, f_end)) in
                                        batch.rows
                                    {
                                        let raw_key = &batch.slab[k_start..k_end];
                                        let raw_data = data_range.map(|(s, e)| &batch.slab[s..e]);
                                        let file_ids =
                                            std::str::from_utf8(&batch.slab[f_start..f_end])
                                                .unwrap_or("");
                                        let (key, value, blobs) = decode_row_with_scratch(
                                            raw_key,
                                            raw_data,
                                            file_ids,
                                            sqlite_path,
                                            need_key,
                                            &mut scratch,
                                        );
                                        if chunk_count > 0 {
                                            batch_buf.push(b',');
                                        }
                                        let write_res = if need_key {
                                            write_outbound_row(
                                                &mut batch_buf,
                                                &key,
                                                &value,
                                                &blobs,
                                                &mut path_buf,
                                                &mut types,
                                            )
                                        } else {
                                            write_inbound_row(
                                                &mut batch_buf,
                                                &value,
                                                &blobs,
                                                &mut path_buf,
                                                &mut types,
                                            )
                                        };
                                        if let Err(err) = write_res {
                                            let mut slot = first_err_ref.lock().unwrap();
                                            if slot.is_none() {
                                                *slot = Some(io_msg(err));
                                            }
                                            return;
                                        }
                                        chunk_count += 1;
                                    }
                                    if chunk_count > 0 {
                                        let mut guard = out_ref.lock().unwrap();
                                        if guard.1 {
                                            if let Err(err) = guard.0.write_all(b",") {
                                                let mut slot = first_err_ref.lock().unwrap();
                                                if slot.is_none() {
                                                    *slot = Some(io_msg(err));
                                                }
                                                return;
                                            }
                                        }
                                        if let Err(err) = guard.0.write_all(&batch_buf) {
                                            let mut slot = first_err_ref.lock().unwrap();
                                            if slot.is_none() {
                                                *slot = Some(io_msg(err));
                                            }
                                            return;
                                        }
                                        guard.1 = true;
                                    }
                                }
                            });
                        }

                        let sql = if need_key {
                            "SELECT key, data, file_ids FROM object_data WHERE object_store_id = ?"
                        } else {
                            "SELECT NULL, data, file_ids FROM object_data WHERE object_store_id = ?"
                        };
                        let mut stmt = conn.prepare(sql).map_err(io_msg)?;
                        let mut rows = stmt.query([store_id]).map_err(io_msg)?;
                        let mut slab = Vec::with_capacity(256 * 1024);
                        let mut batch_rows = Vec::with_capacity(BATCH_ROWS);
                        while let Some(row) = rows.next().map_err(io_msg)? {
                            let k_start = slab.len();
                            if need_key {
                                match row.get_ref(0).map_err(io_msg)? {
                                    ValueRef::Blob(b) | ValueRef::Text(b) => {
                                        slab.extend_from_slice(b);
                                    }
                                    ValueRef::Integer(i) => {
                                        use std::io::Write as _;
                                        let _ = write!(slab, "{i}");
                                    }
                                    _ => {}
                                }
                            }
                            let k_end = slab.len();
                            let data_range = match row.get_ref(1).map_err(io_msg)? {
                                ValueRef::Blob(b) | ValueRef::Text(b) => {
                                    let s = slab.len();
                                    slab.extend_from_slice(b);
                                    Some((s, slab.len()))
                                }
                                ValueRef::Integer(i) => {
                                    let s = slab.len();
                                    use std::io::Write as _;
                                    let _ = write!(slab, "{i}");
                                    Some((s, slab.len()))
                                }
                                _ => None,
                            };
                            let f_start = slab.len();
                            match row.get_ref(2).map_err(io_msg)? {
                                ValueRef::Null => {}
                                ValueRef::Text(b) | ValueRef::Blob(b) if b.is_empty() => {}
                                other => {
                                    let s = text_from_ref(other);
                                    slab.extend_from_slice(s.as_bytes());
                                }
                            }
                            let f_end = slab.len();
                            batch_rows.push(((k_start, k_end), data_range, (f_start, f_end)));
                            table_counts[table_idx] += 1;
                            print_count(log, &mut total_done);
                            if batch_rows.len() >= BATCH_ROWS || slab.len() >= BATCH_SLAB_LIMIT {
                                let full = CollectionSlabBatch {
                                    slab: std::mem::replace(
                                        &mut slab,
                                        Vec::with_capacity(256 * 1024),
                                    ),
                                    rows: std::mem::replace(
                                        &mut batch_rows,
                                        Vec::with_capacity(BATCH_ROWS),
                                    ),
                                };
                                if tx.send(full).is_err() {
                                    break;
                                }
                            }
                        }
                        if !batch_rows.is_empty() {
                            let _ = tx.send(CollectionSlabBatch {
                                slab,
                                rows: batch_rows,
                            });
                        }
                        drop(tx);
                        Ok(())
                    });
                    read_res?;
                    if let Some(err) = first_err.into_inner().unwrap() {
                        return Err(err);
                    }
                } else {
                    let mut path_buf = String::with_capacity(128);
                    let mut types = Vec::with_capacity(16);
                    let mut guard = out_state.lock().unwrap();
                    let (out, has_written) = &mut *guard;
                    for_each_row(
                        &conn,
                        store_id,
                        sqlite_path,
                        !*inbound,
                        false,
                        |key, value, blobs| {
                            if *has_written {
                                out.write_all(b",").map_err(io_msg)?;
                            }
                            if *inbound {
                                write_inbound_row(out, &value, &blobs, &mut path_buf, &mut types)
                                    .map_err(io_msg)?;
                            } else {
                                write_outbound_row(
                                    out,
                                    &key,
                                    &value,
                                    &blobs,
                                    &mut path_buf,
                                    &mut types,
                                )
                                .map_err(io_msg)?;
                            }
                            *has_written = true;
                            table_counts[table_idx] += 1;
                            print_count(log, &mut total_done);
                            Ok(())
                        },
                    )?;
                }
            }
            out_state.lock().unwrap().0.write_all(b"]}").map_err(io_msg)?;
        }
        {
            let out = &mut out_state.lock().unwrap().0;
            out.write_all(b"]}}\n").map_err(io_msg)?;
            out.flush().map_err(io_msg)?;
            let file = out.get_mut();
            for (offset, count) in row_count_offsets.iter().zip(table_counts.iter()) {
                file.seek(SeekFrom::Start(*offset)).map_err(io_msg)?;
                write!(file, "{count:>ROW_COUNT_WIDTH$}").map_err(io_msg)?;
            }
            file.flush().map_err(io_msg)?;
        }
        replace_file(&tmp_path, output_path).map_err(io_msg)?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            fix_output_owner(output_path);
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

pub fn export_zips(sqlite_path: &Path, output_dir: &Path, log: Logger) -> Result<(), String> {
    fs::create_dir_all(output_dir).map_err(io_msg)?;
    let work_dir = make_work_dir(output_dir)?;
    let conn = connect_snapshot(sqlite_path)?;
    let stores = store_ids(&conn)?;

    // Read dictionary metadata (small) to know which titles exist.
    let mut dictionaries: Vec<(String, JsValue)> = Vec::new();
    if let Some(dict_store_id) = store_id_for(&stores, "dictionaries") {
        for_each_row(
            &conn,
            dict_store_id,
            sqlite_path,
            false,
            true,
            |_key, value, _blobs| {
                if !matches!(value, JsValue::Object(_)) {
                    return Ok(());
                }
                let title = string_field(&value, "title");
                if title.is_empty() {
                    return Ok(());
                }
                dictionaries.push((title, value));
                Ok(())
            },
        )?;
    }
    if dictionaries.is_empty() {
        return Err("No dictionaries found in the Yomitan database.".into());
    }

    let mut dict_index_by_title: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(dictionaries.len());
    let mut dict_dirs: Vec<PathBuf> = Vec::with_capacity(dictionaries.len());
    let mut dict_titles: Vec<String> = Vec::with_capacity(dictionaries.len());
    for (number, (title, meta)) in dictionaries.iter().enumerate() {
        let dir_path = work_dir.path.join(format!("d{}", number + 1));
        fs::create_dir_all(&dir_path).map_err(io_msg)?;
        let index = dictionary_index(meta);
        fs::write(
            dir_path.join("index.json"),
            serde_json::to_vec(&index).map_err(io_msg)?,
        )
        .map_err(io_msg)?;
        let styles = string_field(meta, "styles");
        if !styles.is_empty() {
            fs::write(dir_path.join("styles.css"), styles.as_bytes()).map_err(io_msg)?;
        }
        dict_index_by_title.insert(title.clone(), number);
        dict_dirs.push(dir_path);
        dict_titles.push(title.clone());
    }

    log(&format!(
        "Found {} dictionary/dictionaries in the database.",
        dictionaries.len()
    ));
    let mut total_done: usize = 0;
    let mut unknown_titles: std::collections::HashSet<String> = std::collections::HashSet::new();
    let decode_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8);

    struct RawSlabBatch {
        slab: Vec<u8>,
        rows: Vec<(Option<(usize, usize)>, usize, usize)>,
    }

    const BATCH_SIZE: usize = 1024;
    const ROWID_CHUNK_SIZE: i64 = 4096;

    #[allow(clippy::too_many_arguments)]
    fn process_decoded_row(
        value: &JsValue,
        blobs: &[JsValue],
        dict_index: &std::collections::HashMap<String, usize>,
        local_unknown: &mut std::collections::HashSet<String>,
        new_unknown: &Mutex<Vec<String>>,
        local_bufs: &mut [(Vec<u8>, usize)],
        write_fn: WriteBankFn,
    ) -> Result<(), String> {
        if !matches!(value, JsValue::Object(_)) {
            return Ok(());
        }
        let dict_idx = if let Some(title) = borrow_string_field(value, "dictionary") {
            match dict_index.get(title) {
                Some(&idx) => idx,
                None => {
                    if local_unknown.insert(title.to_string()) {
                        new_unknown.lock().unwrap().push(title.to_string());
                    }
                    return Ok(());
                }
            }
        } else {
            let title = string_field(value, "dictionary");
            match dict_index.get(&title) {
                Some(&idx) => idx,
                None => {
                    if local_unknown.insert(title.clone()) {
                        new_unknown.lock().unwrap().push(title);
                    }
                    return Ok(());
                }
            }
        };
        let (buf, count) = &mut local_bufs[dict_idx];
        if *count > 0 {
            buf.push(b',');
        }
        write_fn(buf, value, blobs).map_err(io_msg)?;
        *count += 1;
        Ok(())
    }

    fn flush_local_bufs(
        local_bufs: &mut [(Vec<u8>, usize)],
        writers: &Mutex<Vec<Option<BankWriter>>>,
        dict_dirs: &[PathBuf],
        bank_prefix: &'static str,
    ) -> Result<(), String> {
        let mut guard = writers.lock().unwrap();
        for (dict_idx, (buf, count)) in local_bufs.iter_mut().enumerate() {
            if *count == 0 {
                continue;
            }
            if guard[dict_idx].is_none() {
                let writer = BankWriter::create(dict_dirs[dict_idx].clone(), bank_prefix)
                    .map_err(io_msg)?;
                guard[dict_idx] = Some(writer);
            }
            if let Some(writer) = guard[dict_idx].as_mut() {
                writer.add_raw_batch(buf, *count)?;
            }
            buf.clear();
            *count = 0;
        }
        Ok(())
    }

    for (table_name, _schema, _inbound) in TABLES {
        if *table_name == "dictionaries" || *table_name == "media" {
            continue;
        }
        let Some((bank_file, write_fn)) = zip_bank(table_name) else {
            continue;
        };
        let Some(store_id) = store_id_for(&stores, table_name) else {
            continue;
        };

        let writers: Mutex<Vec<Option<BankWriter>>> =
            Mutex::new((0..dict_dirs.len()).map(|_| None).collect());
        let new_unknown: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let first_err: Mutex<Option<String>> = Mutex::new(None);

        let dict_index_ref = &dict_index_by_title;
        let dict_dirs_ref = &dict_dirs;
        let writers_ref = &writers;
        let new_unknown_ref = &new_unknown;
        let first_err_ref = &first_err;

        // Probe rowid range: when available, large, and reasonably dense, each worker opens
        // its own read-only SQLite connection and reads disjoint rowid chunks with zero
        // cross-thread row copying.
        let rowid_range: Option<(i64, i64)> = conn
            .query_row(
                "SELECT COUNT(*), MIN(rowid), MAX(rowid) FROM object_data WHERE object_store_id = ?",
                [store_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .ok()
            .and_then(|(count, min_id, max_id)| match (min_id, max_id) {
                (Some(lo), Some(hi))
                    if count >= ROWID_CHUNK_SIZE && (hi - lo) <= count.saturating_mul(4) =>
                {
                    Some((lo, hi))
                }
                _ => None,
            });

        let read_res: Result<(), String> = if let Some((min_rowid, max_rowid)) = rowid_range {
            let next_rowid = AtomicI64::new(min_rowid);
            let next_rowid_ref = &next_rowid;
            let (progress_tx, progress_rx) = mpsc::channel::<usize>();
            std::thread::scope(|scope| {
                for _ in 0..decode_workers {
                    let progress_tx = progress_tx.clone();
                    scope.spawn(move || {
                        let worker_conn = match connect_snapshot(sqlite_path) {
                            Ok(c) => c,
                            Err(err) => {
                                let mut slot = first_err_ref.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                                return;
                            }
                        };
                        let mut stmt = match worker_conn.prepare(
                            "SELECT data, file_ids FROM object_data WHERE +object_store_id = ? AND rowid BETWEEN ? AND ?",
                        ) {
                            Ok(s) => s,
                            Err(err) => {
                                let mut slot = first_err_ref.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(io_msg(err));
                                }
                                return;
                            }
                        };
                        let mut local_bufs: Vec<(Vec<u8>, usize)> = (0..dict_dirs_ref.len())
                            .map(|_| (Vec::with_capacity(64 * 1024), 0))
                            .collect();
                        let mut scratch = Vec::with_capacity(16 * 1024);
                        let mut int_data_buf = Vec::new();
                        let mut local_unknown: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        loop {
                            if first_err_ref.lock().unwrap().is_some() {
                                break;
                            }
                            let start = next_rowid_ref.fetch_add(ROWID_CHUNK_SIZE, Ordering::Relaxed);
                            if start > max_rowid {
                                break;
                            }
                            let end = (start + ROWID_CHUNK_SIZE - 1).min(max_rowid);
                            let mut rows = match stmt.query([store_id, start, end]) {
                                Ok(r) => r,
                                Err(err) => {
                                    let mut slot = first_err_ref.lock().unwrap();
                                    if slot.is_none() {
                                        *slot = Some(io_msg(err));
                                    }
                                    return;
                                }
                            };
                            let mut chunk_count = 0usize;
                            loop {
                                let row = match rows.next() {
                                    Ok(Some(r)) => r,
                                    Ok(None) => break,
                                    Err(err) => {
                                        let mut slot = first_err_ref.lock().unwrap();
                                        if slot.is_none() {
                                            *slot = Some(io_msg(err));
                                        }
                                        return;
                                    }
                                };
                                let raw_data: Option<&[u8]> = match row.get_ref(0) {
                                    Ok(ValueRef::Blob(b) | ValueRef::Text(b)) => Some(b),
                                    Ok(ValueRef::Integer(i)) => {
                                        int_data_buf.clear();
                                        use std::io::Write as _;
                                        let _ = write!(int_data_buf, "{i}");
                                        Some(&int_data_buf)
                                    }
                                    Ok(_) => None,
                                    Err(err) => {
                                        let mut slot = first_err_ref.lock().unwrap();
                                        if slot.is_none() {
                                            *slot = Some(io_msg(err));
                                        }
                                        return;
                                    }
                                };
                                let file_ids_owned: String;
                                let file_ids: &str = match row.get_ref(1) {
                                    Ok(ValueRef::Null) => "",
                                    Ok(ValueRef::Text(b) | ValueRef::Blob(b)) if b.is_empty() => "",
                                    Ok(other) => {
                                        file_ids_owned = text_from_ref(other);
                                        &file_ids_owned
                                    }
                                    Err(err) => {
                                        let mut slot = first_err_ref.lock().unwrap();
                                        if slot.is_none() {
                                            *slot = Some(io_msg(err));
                                        }
                                        return;
                                    }
                                };
                                let (_key, value, blobs) = decode_row_with_scratch(
                                    &[],
                                    raw_data,
                                    file_ids,
                                    sqlite_path,
                                    false,
                                    &mut scratch,
                                );
                                if let Err(err) = process_decoded_row(
                                    &value,
                                    &blobs,
                                    dict_index_ref,
                                    &mut local_unknown,
                                    new_unknown_ref,
                                    &mut local_bufs,
                                    write_fn,
                                ) {
                                    let mut slot = first_err_ref.lock().unwrap();
                                    if slot.is_none() {
                                        *slot = Some(err);
                                    }
                                    return;
                                }
                                chunk_count += 1;
                            }
                            if let Err(err) =
                                flush_local_bufs(&mut local_bufs, writers_ref, dict_dirs_ref, bank_file)
                            {
                                let mut slot = first_err_ref.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                                return;
                            }
                            if chunk_count > 0 {
                                let _ = progress_tx.send(chunk_count);
                            }
                        }
                    });
                }
                drop(progress_tx);
                for count in progress_rx {
                    for _ in 0..count {
                        print_count(log, &mut total_done);
                    }
                }
                Ok(())
            })
        } else {
            let (tx, rx) = mpsc::sync_channel::<RawSlabBatch>(decode_workers * 2);
            let rx = Mutex::new(rx);
            let rx_ref = &rx;

            std::thread::scope(|scope| {
                for _ in 0..decode_workers {
                    scope.spawn(move || {
                        let mut local_bufs: Vec<(Vec<u8>, usize)> = (0..dict_dirs_ref.len())
                            .map(|_| (Vec::with_capacity(64 * 1024), 0))
                            .collect();
                        let mut scratch = Vec::with_capacity(16 * 1024);
                        let mut local_unknown: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        loop {
                            if first_err_ref.lock().unwrap().is_some() {
                                break;
                            }
                            let batch = {
                                let guard = rx_ref.lock().unwrap();
                                guard.recv()
                            };
                            let Ok(batch) = batch else {
                                break;
                            };
                            for (data_range, fid_start, fid_end) in batch.rows {
                                let raw_data =
                                    data_range.map(|(s, e)| &batch.slab[s..e]);
                                let file_ids = std::str::from_utf8(&batch.slab[fid_start..fid_end])
                                    .unwrap_or("");
                                let (_key, value, blobs) = decode_row_with_scratch(
                                    &[],
                                    raw_data,
                                    file_ids,
                                    sqlite_path,
                                    false,
                                    &mut scratch,
                                );
                                if let Err(err) = process_decoded_row(
                                    &value,
                                    &blobs,
                                    dict_index_ref,
                                    &mut local_unknown,
                                    new_unknown_ref,
                                    &mut local_bufs,
                                    write_fn,
                                ) {
                                    let mut slot = first_err_ref.lock().unwrap();
                                    if slot.is_none() {
                                        *slot = Some(err);
                                    }
                                    return;
                                }
                            }
                            if let Err(err) =
                                flush_local_bufs(&mut local_bufs, writers_ref, dict_dirs_ref, bank_file)
                            {
                                let mut slot = first_err_ref.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                                return;
                            }
                        }
                    });
                }

                let mut stmt = conn
                    .prepare("SELECT data, file_ids FROM object_data WHERE object_store_id = ?")
                    .map_err(io_msg)?;
                let mut rows = stmt.query([store_id]).map_err(io_msg)?;
                let mut slab = Vec::with_capacity(256 * 1024);
                let mut batch_rows = Vec::with_capacity(BATCH_SIZE);
                while let Some(row) = rows.next().map_err(io_msg)? {
                    let data_range = match row.get_ref(0).map_err(io_msg)? {
                        ValueRef::Blob(b) | ValueRef::Text(b) => {
                            let s = slab.len();
                            slab.extend_from_slice(b);
                            Some((s, slab.len()))
                        }
                        ValueRef::Integer(i) => {
                            let s = slab.len();
                            use std::io::Write as _;
                            let _ = write!(slab, "{i}");
                            Some((s, slab.len()))
                        }
                        _ => None,
                    };
                    let fid_start = slab.len();
                    match row.get_ref(1).map_err(io_msg)? {
                        ValueRef::Null => {}
                        ValueRef::Text(b) | ValueRef::Blob(b) if b.is_empty() => {}
                        other => {
                            let s = text_from_ref(other);
                            slab.extend_from_slice(s.as_bytes());
                        }
                    }
                    let fid_end = slab.len();
                    batch_rows.push((data_range, fid_start, fid_end));
                    print_count(log, &mut total_done);
                    if batch_rows.len() >= BATCH_SIZE {
                        let full = RawSlabBatch {
                            slab: std::mem::replace(&mut slab, Vec::with_capacity(256 * 1024)),
                            rows: std::mem::replace(&mut batch_rows, Vec::with_capacity(BATCH_SIZE)),
                        };
                        if tx.send(full).is_err() {
                            break;
                        }
                    }
                }
                if !batch_rows.is_empty() {
                    let _ = tx.send(RawSlabBatch {
                        slab,
                        rows: batch_rows,
                    });
                }
                drop(tx);
                Ok(())
            })
        };

        for title in new_unknown.into_inner().unwrap() {
            if unknown_titles.insert(title.clone()) {
                log(&format!(
                    "  skipping {table_name} rows for unknown dictionary {}",
                    python_repr_str(&title)
                ));
            }
        }
        let mut writers = writers.into_inner().unwrap();
        if let Err(err) = read_res {
            let _ = finish_banks(&mut writers);
            return Err(err);
        }
        if let Some(err) = first_err.into_inner().unwrap() {
            let _ = finish_banks(&mut writers);
            return Err(err);
        }
        finish_banks(&mut writers)?;
    }

    // Media files go under their original dictionary paths (written in parallel).
    if let Some(media_store_id) = store_id_for(&stores, "media") {
        let first_err: Mutex<Option<String>> = Mutex::new(None);
        let skipped_media: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        let (tx, rx) = mpsc::sync_channel::<RawSlabBatch>(decode_workers * 2);
        let rx = Mutex::new(rx);

        let dict_index_ref = &dict_index_by_title;
        let dict_dirs_ref = &dict_dirs;
        let dict_titles_ref = &dict_titles;
        let first_err_ref = &first_err;
        let skipped_media_ref = &skipped_media;
        let rx_ref = &rx;

        let read_res: Result<(), String> = std::thread::scope(|scope| {
            for _ in 0..decode_workers {
                scope.spawn(move || {
                    let mut scratch = Vec::with_capacity(16 * 1024);
                    loop {
                        if first_err_ref.lock().unwrap().is_some() {
                            break;
                        }
                        let batch = {
                            let guard = rx_ref.lock().unwrap();
                            guard.recv()
                        };
                        let Ok(batch) = batch else {
                            break;
                        };
                        for (data_range, fid_start, fid_end) in batch.rows {
                            let raw_data = data_range.map(|(s, e)| &batch.slab[s..e]);
                            let file_ids =
                                std::str::from_utf8(&batch.slab[fid_start..fid_end]).unwrap_or("");
                            let (_key, value, blobs) = decode_row_with_scratch(
                                &[],
                                raw_data,
                                file_ids,
                                sqlite_path,
                                false,
                                &mut scratch,
                            );
                            if !matches!(value, JsValue::Object(_)) {
                                continue;
                            }
                            let dict_idx =
                                if let Some(title) = borrow_string_field(&value, "dictionary") {
                                    let Some(&idx) = dict_index_ref.get(title) else {
                                        continue;
                                    };
                                    idx
                                } else {
                                    let title = string_field(&value, "dictionary");
                                    let Some(&idx) = dict_index_ref.get(&title) else {
                                        continue;
                                    };
                                    idx
                                };
                            let raw_path = string_field(&value, "path");
                            let Some(media_path) = safe_media_path(&raw_path) else {
                                continue;
                            };
                            let Some(data) = media_bytes(&value, &blobs) else {
                                skipped_media_ref
                                    .lock()
                                    .unwrap()
                                    .push((dict_titles_ref[dict_idx].clone(), media_path));
                                continue;
                            };
                            let mut target = dict_dirs_ref[dict_idx].clone();
                            for part in media_path.split('/') {
                                target.push(part);
                            }
                            if let Err(err) = fs::write(&target, &data) {
                                if err.kind() == io::ErrorKind::NotFound {
                                    if let Some(parent) = target.parent() {
                                        if let Err(e) = fs::create_dir_all(parent) {
                                            let mut slot = first_err_ref.lock().unwrap();
                                            if slot.is_none() {
                                                *slot = Some(io_msg(e));
                                            }
                                            return;
                                        }
                                    }
                                    if let Err(e) = fs::write(&target, &data) {
                                        let mut slot = first_err_ref.lock().unwrap();
                                        if slot.is_none() {
                                            *slot = Some(io_msg(e));
                                        }
                                        return;
                                    }
                                } else {
                                    let mut slot = first_err_ref.lock().unwrap();
                                    if slot.is_none() {
                                        *slot = Some(io_msg(err));
                                    }
                                    return;
                                }
                            }
                        }
                    }
                });
            }

            let mut stmt = conn
                .prepare("SELECT data, file_ids FROM object_data WHERE object_store_id = ?")
                .map_err(io_msg)?;
            let mut rows = stmt.query([media_store_id]).map_err(io_msg)?;
            let mut slab = Vec::with_capacity(256 * 1024);
            let mut batch_rows = Vec::with_capacity(BATCH_SIZE);
            while let Some(row) = rows.next().map_err(io_msg)? {
                let data_range = match row.get_ref(0).map_err(io_msg)? {
                    ValueRef::Blob(b) | ValueRef::Text(b) => {
                        let s = slab.len();
                        slab.extend_from_slice(b);
                        Some((s, slab.len()))
                    }
                    ValueRef::Integer(i) => {
                        let s = slab.len();
                        use std::io::Write as _;
                        let _ = write!(slab, "{i}");
                        Some((s, slab.len()))
                    }
                    _ => None,
                };
                let fid_start = slab.len();
                match row.get_ref(1).map_err(io_msg)? {
                    ValueRef::Null => {}
                    ValueRef::Text(b) | ValueRef::Blob(b) if b.is_empty() => {}
                    other => {
                        let s = text_from_ref(other);
                        slab.extend_from_slice(s.as_bytes());
                    }
                }
                let fid_end = slab.len();
                batch_rows.push((data_range, fid_start, fid_end));
                print_count(log, &mut total_done);
                if batch_rows.len() >= BATCH_SIZE {
                    let full = RawSlabBatch {
                        slab: std::mem::replace(&mut slab, Vec::with_capacity(256 * 1024)),
                        rows: std::mem::replace(&mut batch_rows, Vec::with_capacity(BATCH_SIZE)),
                    };
                    if tx.send(full).is_err() {
                        break;
                    }
                }
            }
            if !batch_rows.is_empty() {
                let _ = tx.send(RawSlabBatch {
                    slab,
                    rows: batch_rows,
                });
            }
            drop(tx);
            Ok(())
        });

        for (title, media_path) in skipped_media.into_inner().unwrap() {
            log(&format!(
                "  skipping media without content: {title} {media_path}"
            ));
        }
        read_res?;
        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }
    }

    // Build one ZIP per dictionary in parallel, streaming files with low memory.
    let mut used_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let zip_jobs: Vec<(&str, &PathBuf, PathBuf)> = dict_titles
        .iter()
        .enumerate()
        .map(|(idx, title)| {
            let zip_name = safe_zip_name(title, &mut used_names);
            let zip_path = output_dir.join(&zip_name);
            (title.as_str(), &dict_dirs[idx], zip_path)
        })
        .collect();

    let next_job = AtomicUsize::new(0);
    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(zip_jobs.len())
        .max(1);
    let mut results: Vec<Option<Result<u64, String>>> = (0..zip_jobs.len()).map(|_| None).collect();
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let next_job = &next_job;
            let zip_jobs = &zip_jobs;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = next_job.fetch_add(1, Ordering::Relaxed);
                    if idx >= zip_jobs.len() {
                        break;
                    }
                    let (_, dir_path, zip_path) = &zip_jobs[idx];
                    let res = zip_directory(dir_path, zip_path).map(|()| {
                        fs::metadata(zip_path).map(|m| m.len()).unwrap_or(0)
                    });
                    local.push((idx, res));
                }
                local
            }));
        }
        for handle in handles {
            if let Ok(items) = handle.join() {
                for (idx, res) in items {
                    results[idx] = Some(res);
                }
            }
        }
    });

    let mut written = 0usize;
    for (idx, (title, _, zip_path)) in zip_jobs.iter().enumerate() {
        let size = match results[idx].take() {
            Some(Ok(size)) => size,
            Some(Err(err)) => return Err(err),
            None => return Err("ZIP worker exited unexpectedly.".into()),
        };
        log(&format!(
            "Wrote {} for dictionary {} ({size} bytes).",
            zip_path.display(),
            python_repr_str(title)
        ));
        written += 1;
    }
    log(&format!(
        "Done. Wrote {written} ZIP file(s) to {}.",
        output_dir.display()
    ));
    fix_output_owner(output_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_value() -> JsValue {
        JsValue::Object(vec![
            ("expression".into(), JsValue::Str("日本".into())),
            ("reading".into(), JsValue::Str("にほん".into())),
            ("score".into(), JsValue::Int(-5)),
            ("flag".into(), JsValue::Bool(true)),
            ("nothing".into(), JsValue::Null),
            ("gap".into(), JsValue::Undefined),
            (
                "list".into(),
                JsValue::Array(vec![
                    JsValue::Int(1),
                    JsValue::Undefined,
                    JsValue::Float(2.5),
                    JsValue::Float(f64::NAN),
                    JsValue::Str("é".into()),
                ]),
            ),
            (
                "nested".into(),
                JsValue::Object(vec![
                    ("a.b~c".into(), JsValue::Bytes(vec![1, 2, 3])),
                    ("when".into(), JsValue::Date(1577923200000.0)),
                    (
                        "re".into(),
                        JsValue::RegExp {
                            pattern: "a+".into(),
                            flags: "7".into(),
                        },
                    ),
                    ("empty".into(), JsValue::Array(vec![])),
                ]),
            ),
            (
                "arr".into(),
                JsValue::Array(vec![JsValue::Int(1), JsValue::Undefined, JsValue::Int(3)]),
            ),
        ])
    }

    fn compact(v: &Value) -> String {
        serde_json::to_string(v).unwrap()
    }

    #[test]
    fn inbound_row_matches_yomitan_format() {
        let sample = sample_value();
        let row = encode_inbound_row(&sample, &[]);
        let expected = r#"{"expression":"日本","reading":"にほん","score":-5,"flag":true,"nothing":null,"list":[1,null,2.5,"NaN","é"],"nested":{"a.b~c":"AQID","when":1577923200000,"re":{"source":"a+","flags":"7"},"empty":[]},"arr":[1,null,3],"$types":{"list.3":"nan","list":"arrayNonindexKeys","nested.a~1b~0c":"arraybuffer","nested.when":"date","nested.re":"regexp","nested.empty":"arrayNonindexKeys","arr":"arrayNonindexKeys"}}"#;
        assert_eq!(compact(&row), expected);
        let mut streamed = Vec::new();
        let mut path_buf = String::new();
        let mut types = Vec::new();
        write_inbound_row(&mut streamed, &sample, &[], &mut path_buf, &mut types).unwrap();
        assert_eq!(String::from_utf8(streamed).unwrap(), expected);
    }

    #[test]
    fn outbound_row_matches_yomitan_format() {
        let sample = sample_value();
        let row = encode_outbound_row(&JsValue::Int(42), &sample, &[]);
        let expected = r#"{"$":[42,{"expression":"日本","reading":"にほん","score":-5,"flag":true,"nothing":null,"list":[1,null,2.5,"NaN","é"],"nested":{"a.b~c":"AQID","when":1577923200000,"re":{"source":"a+","flags":"7"},"empty":[]},"arr":[1,null,3]}],"$types":{"$":{"":"arrayNonindexKeys","1.list.3":"nan","1.list":"arrayNonindexKeys","1.nested.a~1b~0c":"arraybuffer","1.nested.when":"date","1.nested.re":"regexp","1.nested.empty":"arrayNonindexKeys","1.arr":"arrayNonindexKeys"}}}"#;
        assert_eq!(compact(&row), expected);
        let mut streamed = Vec::new();
        let mut path_buf = String::new();
        let mut types = Vec::new();
        write_outbound_row(
            &mut streamed,
            &JsValue::Int(42),
            &sample,
            &[],
            &mut path_buf,
            &mut types,
        )
        .unwrap();
        assert_eq!(String::from_utf8(streamed).unwrap(), expected);
    }

    #[test]
    fn inbound_array_is_wrapped() {
        let value = JsValue::Array(vec![
            JsValue::Int(1),
            JsValue::Undefined,
            JsValue::Str("x".into()),
        ]);
        assert_eq!(
            compact(&encode_inbound_row(&value, &[])),
            r#"{"$":[1,null,"x"],"$types":{"$":{"":"arrayNonindexKeys"}}}"#
        );
        assert_eq!(
            compact(&encode_outbound_row(
                &JsValue::Str("k".into()),
                &JsValue::Object(vec![("a".into(), JsValue::Int(1))]),
                &[]
            )),
            r#"{"$":["k",{"a":1}],"$types":{"$":{"":"arrayNonindexKeys"}}}"#
        );
    }

    #[test]
    fn dictionary_index_fields() {
        let meta = JsValue::Object(vec![
            ("title".into(), JsValue::Str("Test 辞書".into())),
            ("revision".into(), JsValue::Str("".into())),
            ("sequenced".into(), JsValue::Bool(true)),
            ("styles".into(), JsValue::Str("css".into())),
            ("author".into(), JsValue::Str("Me".into())),
            ("isUpdatable".into(), JsValue::Bool(true)),
            ("indexUrl".into(), JsValue::Str("https://x".into())),
            ("downloadUrl".into(), JsValue::Str("https://y".into())),
            ("url".into(), JsValue::Str("".into())),
        ]);
        assert_eq!(
            compact(&dictionary_index(&meta)),
            r#"{"title":"Test 辞書","revision":"0","format":3,"sequenced":true,"author":"Me","isUpdatable":true,"indexUrl":"https://x","downloadUrl":"https://y"}"#
        );
        let no_url = JsValue::Object(vec![
            ("title".into(), JsValue::Str("T".into())),
            ("isUpdatable".into(), JsValue::Bool(true)),
            ("indexUrl".into(), JsValue::Str("https://x".into())),
        ]);
        assert_eq!(
            compact(&dictionary_index(&no_url)),
            r#"{"title":"T","revision":"0","format":3}"#
        );
    }

    #[test]
    fn zip_names_are_safe_and_unique() {
        let mut used = std::collections::HashSet::new();
        assert_eq!(
            safe_zip_name("a/b:c*d?\"e<f>g|h", &mut used),
            "a_b_c_d__e_f_g_h.zip"
        );
        assert_eq!(safe_zip_name("  ..  ", &mut used), "dictionary.zip");
        assert_eq!(safe_zip_name("", &mut used), "dictionary (2).zip");
        assert_eq!(safe_zip_name("日本 語", &mut used), "日本 語.zip");
    }

    #[test]
    fn media_paths_are_checked() {
        assert_eq!(safe_media_path("img/logo.png"), Some("img/logo.png".into()));
        assert_eq!(
            safe_media_path("img\\logo.png"),
            Some("img/logo.png".into())
        );
        assert_eq!(safe_media_path("./img//a.png"), Some("img/a.png".into()));
        assert_eq!(safe_media_path("../evil.png"), None);
        assert_eq!(safe_media_path(""), None);
    }

    #[test]
    fn bank_rows_match_yomitan_format() {
        let row = JsValue::Object(vec![
            ("expression".into(), JsValue::Str("日".into())),
            ("reading".into(), JsValue::Str("ひ".into())),
            ("definitionTags".into(), JsValue::Null),
            ("rules".into(), JsValue::Str("v1".into())),
            ("score".into(), JsValue::Int(-1)),
            (
                "glossary".into(),
                JsValue::Array(vec![
                    JsValue::Str("a".into()),
                    JsValue::Object(vec![("x".into(), JsValue::Int(1))]),
                ]),
            ),
            ("sequence".into(), JsValue::Int(123)),
            ("termTags".into(), JsValue::Str("".into())),
        ]);
        assert_eq!(
            compact(&term_bank_row(&row, &[])),
            r#"["日","ひ",null,"v1",-1,["a",{"x":1}],123,""]"#
        );
        let mut streamed_term = Vec::new();
        write_term_bank_row(&mut streamed_term, &row, &[]).unwrap();
        assert_eq!(
            String::from_utf8(streamed_term).unwrap(),
            r#"["日","ひ",null,"v1",-1,["a",{"x":1}],123,""]"#
        );
        let tag = JsValue::Object(vec![
            ("name".into(), JsValue::Str("n".into())),
            ("category".into(), JsValue::Str("c".into())),
            ("order".into(), JsValue::Int(5)),
            ("notes".into(), JsValue::Str("no".into())),
            ("score".into(), JsValue::Int(-2)),
        ]);
        assert_eq!(compact(&tag_bank_row(&tag, &[])), r#"["n","c",5,"no",-2]"#);
        let mut streamed_tag = Vec::new();
        write_tag_bank_row(&mut streamed_tag, &tag, &[]).unwrap();
        assert_eq!(
            String::from_utf8(streamed_tag).unwrap(),
            r#"["n","c",5,"no",-2]"#
        );
    }

    #[test]
    fn media_bytes_from_raw_value() {
        let row = JsValue::Object(vec![(
            "content".into(),
            JsValue::Array(vec![JsValue::Int(97), JsValue::Int(98), JsValue::Int(99)]),
        )]);
        assert_eq!(media_bytes(&row, &[]), Some(b"abc".to_vec()));
        let row = JsValue::Object(vec![("content".into(), JsValue::Bytes(vec![1, 2]))]);
        assert_eq!(media_bytes(&row, &[]), Some(vec![1, 2]));
        let bad = JsValue::Object(vec![(
            "content".into(),
            JsValue::Array(vec![JsValue::Int(300)]),
        )]);
        assert_eq!(media_bytes(&bad, &[]), None);
    }

    #[test]
    fn sanitizes_structured_content_img_preferred_width() {
        let row = JsValue::Object(vec![
            ("expression".into(), JsValue::Str("test".into())),
            ("reading".into(), JsValue::Str("".into())),
            ("definitionTags".into(), JsValue::Null),
            ("rules".into(), JsValue::Str("".into())),
            ("score".into(), JsValue::Int(0)),
            (
                "glossary".into(),
                JsValue::Array(vec![
                    JsValue::Object(vec![
                        ("type".into(), JsValue::Str("structured-content".into())),
                        (
                            "content".into(),
                            JsValue::Array(vec![
                                JsValue::Object(vec![
                                    ("tag".into(), JsValue::Str("img".into())),
                                    ("path".into(), JsValue::Str("a.png".into())),
                                    ("preferredWidth".into(), JsValue::Int(100)),
                                    ("preferredHeight".into(), JsValue::Int(80)),
                                ]),
                                JsValue::Object(vec![
                                    ("tag".into(), JsValue::Str("img".into())),
                                    ("path".into(), JsValue::Str("b.png".into())),
                                    ("width".into(), JsValue::Int(50)),
                                    ("preferredWidth".into(), JsValue::Int(100)),
                                    ("height".into(), JsValue::Int(40)),
                                    ("preferredHeight".into(), JsValue::Int(80)),
                                ]),
                            ]),
                        ),
                    ]),
                    JsValue::Object(vec![
                        ("type".into(), JsValue::Str("image".into())),
                        ("path".into(), JsValue::Str("c.png".into())),
                        ("preferredWidth".into(), JsValue::Int(120)),
                    ]),
                ]),
            ),
            ("sequence".into(), JsValue::Int(1)),
            ("termTags".into(), JsValue::Str("".into())),
        ]);
        let mut out = Vec::new();
        write_term_bank_row(&mut out, &row, &[]).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            r#"["test","",null,"",0,[{"type":"structured-content","content":[{"tag":"img","path":"a.png","width":100,"height":80},{"tag":"img","path":"b.png","width":50,"height":40}]},{"type":"image","path":"c.png","preferredWidth":120}],1,""]"#
        );
    }

    #[test]
    fn bank_writer_rotates_after_max_rows() {
        let dir = make_work_dir(&std::env::temp_dir()).unwrap();
        let mut writer = BankWriter::create(dir.path.clone(), "term_bank").unwrap();
        writer.add_raw_batch(b"1", MAX_BANK_ROWS).unwrap();
        writer.add_raw_batch(b"2,3", 2).unwrap();
        writer.close().unwrap();
        assert_eq!(
            fs::read_to_string(dir.path.join("term_bank_1.json")).unwrap(),
            "[1]"
        );
        assert_eq!(
            fs::read_to_string(dir.path.join("term_bank_2.json")).unwrap(),
            "[2,3]"
        );
    }
}
