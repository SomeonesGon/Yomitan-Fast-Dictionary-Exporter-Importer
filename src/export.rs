//! Writes the Yomitan dictionary collection JSON or one ZIP per dictionary.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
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

fn decode_row(
    raw_key: &[u8],
    raw_data: Option<&[u8]>,
    file_ids: &str,
    sqlite_path: &Path,
) -> (JsValue, JsValue, Vec<JsValue>) {
    let key = match gecko::decode_key(raw_key) {
        Ok(k) => k,
        Err(_) => JsValue::Bytes(raw_key.to_vec()),
    };
    let mut value = match raw_data {
        Some(bytes) => match gecko::decode_value(bytes) {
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
    mut f: impl FnMut(JsValue, JsValue, Vec<JsValue>) -> Result<(), String>,
) -> Result<(), String> {
    let mut stmt = conn
        .prepare(
            "SELECT key, data, file_ids FROM object_data WHERE object_store_id = ? ORDER BY key",
        )
        .map_err(io_msg)?;
    let mut rows = stmt.query([store_id]).map_err(io_msg)?;
    while let Some(row) = rows.next().map_err(io_msg)? {
        let raw_key = match row.get_ref(0).map_err(io_msg)? {
            ValueRef::Blob(b) => b.to_vec(),
            ValueRef::Text(b) => b.to_vec(),
            ValueRef::Integer(i) => i.to_string().into_bytes(),
            _ => Vec::new(),
        };
        let raw_data = match row.get_ref(1).map_err(io_msg)? {
            ValueRef::Blob(b) => Some(b.to_vec()),
            ValueRef::Text(b) => Some(b.to_vec()),
            ValueRef::Integer(i) => Some(i.to_string().into_bytes()),
            _ => None,
        };
        let file_ids = text_from_ref(row.get_ref(2).map_err(io_msg)?);
        let (key, value, blobs) = decode_row(&raw_key, raw_data.as_deref(), &file_ids, sqlite_path);
        f(key, value, blobs)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// JSON conversion for the Dexie collection export
// ---------------------------------------------------------------------------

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

fn number_field(row: &JsValue, name: &str) -> Value {
    match field(row, name, &[]).as_ref().and_then(number_value) {
        Some(n) => Value::Number(n),
        None => Value::Number(Number::from(0)),
    }
}

fn list_field(row: &JsValue, name: &str, blobs: &[JsValue]) -> Vec<Value> {
    match field(row, name, blobs) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn dict_field(row: &JsValue, name: &str, blobs: &[JsValue]) -> Map<String, Value> {
    match field(row, name, blobs) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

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

fn term_meta_bank_row(row: &JsValue, blobs: &[JsValue]) -> Value {
    let data = match field(row, "data", blobs) {
        Some(v) => v,
        None => Value::Null,
    };
    Value::Array(vec![
        Value::String(string_field(row, "expression")),
        Value::String(string_field(row, "mode")),
        data,
    ])
}

fn kanji_bank_row(row: &JsValue, blobs: &[JsValue]) -> Value {
    Value::Array(vec![
        Value::String(string_field(row, "character")),
        Value::String(string_field(row, "onyomi")),
        Value::String(string_field(row, "kunyomi")),
        Value::String(string_field(row, "tags")),
        Value::Array(list_field(row, "meanings", blobs)),
        Value::Object(dict_field(row, "stats", blobs)),
    ])
}

fn kanji_meta_bank_row(row: &JsValue, blobs: &[JsValue]) -> Value {
    let data = match field(row, "data", blobs) {
        Some(v) => v,
        None => Value::Null,
    };
    Value::Array(vec![
        Value::String(string_field(row, "character")),
        Value::String(string_field(row, "mode")),
        data,
    ])
}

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

type BankFn = fn(&JsValue, &[JsValue]) -> Value;

fn zip_bank(table_name: &str) -> Option<(&'static str, BankFn)> {
    match table_name {
        "terms" => Some(("term_bank_1.json", term_bank_row)),
        "termMeta" => Some(("term_meta_bank_1.json", term_meta_bank_row)),
        "kanji" => Some(("kanji_bank_1.json", kanji_bank_row)),
        "kanjiMeta" => Some(("kanji_meta_bank_1.json", kanji_meta_bank_row)),
        "tagMeta" => Some(("tag_bank_1.json", tag_bank_row)),
        _ => None,
    }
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

struct BankWriter {
    file: BufWriter<File>,
    count: usize,
}

impl BankWriter {
    fn create(path: &Path) -> io::Result<Self> {
        let mut file = BufWriter::with_capacity(1024 * 1024, File::create(path)?);
        file.write_all(b"[")?;
        Ok(Self { file, count: 0 })
    }

    fn add(&mut self, row: &Value) -> Result<(), String> {
        if self.count > 0 {
            self.file.write_all(b",").map_err(io_msg)?;
        }
        serde_json::to_writer(&mut self.file, row).map_err(io_msg)?;
        self.count += 1;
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
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .large_file(true);
        let mut files = Vec::new();
        collect_files(dir, dir, &mut files).map_err(io_msg)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (arcname, path) in files {
            writer.start_file(arcname, options).map_err(io_msg)?;
            let mut src = File::open(&path).map_err(io_msg)?;
            io::copy(&mut src, &mut writer).map_err(io_msg)?;
        }
        writer.finish().map_err(io_msg)?;
        replace_file(&tmp_zip, zip_path).map_err(io_msg)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_zip);
    }
    result
}

fn finish_banks(
    bank_handles: &mut std::collections::HashMap<(String, String), BankWriter>,
) -> Result<(), String> {
    for key in bank_handles.keys().cloned().collect::<Vec<_>>() {
        if let Some(writer) = bank_handles.remove(&key) {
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
    let mut counts: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT object_store_id, COUNT(*) FROM object_data GROUP BY object_store_id")
            .map_err(io_msg)?;
        let mut rows = stmt.query([]).map_err(io_msg)?;
        while let Some(row) = rows.next().map_err(io_msg)? {
            let id: i64 = row.get(0).map_err(io_msg)?;
            let count: i64 = row.get(1).map_err(io_msg)?;
            counts.insert(id, count);
        }
    }
    let mut table_meta = Vec::new();
    for (name, schema, _inbound) in TABLES {
        let store_id = store_id_for(&stores, name);
        let row_count = store_id
            .and_then(|id| counts.get(&id).copied())
            .unwrap_or(0);
        let mut table = Map::new();
        table.insert("name".into(), Value::String((*name).into()));
        table.insert("schema".into(), Value::String((*schema).into()));
        table.insert("rowCount".into(), Value::Number(Number::from(row_count)));
        table_meta.push(Value::Object(table));
    }

    let tmp_path = output_path.with_file_name(format!(
        "{}.partial",
        output_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    let result = (|| -> Result<(), String> {
        let file = File::create(&tmp_path).map_err(io_msg)?;
        let mut out = BufWriter::with_capacity(1024 * 1024, file);
        out.write_all(b"{\"formatName\":\"dexie\",\"formatVersion\":1,\"data\":{")
            .map_err(io_msg)?;
        out.write_all(b"\"databaseName\":\"dict\",")
            .map_err(io_msg)?;
        write!(out, "\"databaseVersion\":{DATABASE_VERSION},\"tables\":").map_err(io_msg)?;
        serde_json::to_writer(&mut out, &Value::Array(table_meta)).map_err(io_msg)?;
        out.write_all(b",\"data\":[").map_err(io_msg)?;
        let mut first_table = true;
        let mut total_done: usize = 0;
        for (name, _schema, inbound) in TABLES {
            if !first_table {
                out.write_all(b",").map_err(io_msg)?;
            }
            first_table = false;
            out.write_all(b"{\"tableName\":").map_err(io_msg)?;
            serde_json::to_writer(&mut out, &Value::String((*name).into())).map_err(io_msg)?;
            write!(
                out,
                ",\"inbound\":{},\"rows\":[",
                if *inbound { "true" } else { "false" }
            )
            .map_err(io_msg)?;
            if let Some(store_id) = store_id_for(&stores, name) {
                let mut written = 0usize;
                for_each_row(&conn, store_id, sqlite_path, |key, value, blobs| {
                    let row = if *inbound {
                        encode_inbound_row(&value, &blobs)
                    } else {
                        encode_outbound_row(&key, &value, &blobs)
                    };
                    if written > 0 {
                        out.write_all(b",").map_err(io_msg)?;
                    }
                    serde_json::to_writer(&mut out, &row).map_err(io_msg)?;
                    written += 1;
                    print_count(log, &mut total_done);
                    Ok(())
                })?;
            }
            out.write_all(b"]}").map_err(io_msg)?;
        }
        out.write_all(b"]}}\n").map_err(io_msg)?;
        out.flush().map_err(io_msg)?;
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
        for_each_row(&conn, dict_store_id, sqlite_path, |_key, value, _blobs| {
            if !matches!(value, JsValue::Object(_)) {
                return Ok(());
            }
            let title = string_field(&value, "title");
            if title.is_empty() {
                return Ok(());
            }
            dictionaries.push((title, value));
            Ok(())
        })?;
    }
    if dictionaries.is_empty() {
        return Err("No dictionaries found in the Yomitan database.".into());
    }

    let mut dict_dirs: std::collections::HashMap<String, PathBuf> =
        std::collections::HashMap::new();
    let mut dict_dir_list: Vec<String> = Vec::new();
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
        dict_dirs.insert(title.clone(), dir_path);
        dict_dir_list.push(title.clone());
    }

    log(&format!(
        "Found {} dictionary/dictionaries in the database.",
        dictionaries.len()
    ));
    let mut total_done: usize = 0;
    let mut unknown_titles: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut bank_handles: std::collections::HashMap<(String, String), BankWriter> =
        std::collections::HashMap::new();

    let result = (|| -> Result<(), String> {
        for (table_name, _schema, _inbound) in TABLES {
            if *table_name == "dictionaries" || *table_name == "media" {
                continue;
            }
            let Some((bank_file, converter)) = zip_bank(table_name) else {
                continue;
            };
            let Some(store_id) = store_id_for(&stores, table_name) else {
                continue;
            };
            for_each_row(&conn, store_id, sqlite_path, |_key, value, blobs| {
                if !matches!(value, JsValue::Object(_)) {
                    return Ok(());
                }
                let title = string_field(&value, "dictionary");
                let Some(dir_path) = dict_dirs.get(&title) else {
                    if unknown_titles.insert(title.clone()) {
                        log(&format!(
                            "  skipping {table_name} rows for unknown dictionary {}",
                            python_repr_str(&title)
                        ));
                    }
                    return Ok(());
                };
                let key = (
                    dir_path.to_string_lossy().into_owned(),
                    (*table_name).to_string(),
                );
                if !bank_handles.contains_key(&key) {
                    let writer = BankWriter::create(&dir_path.join(bank_file)).map_err(io_msg)?;
                    bank_handles.insert(key.clone(), writer);
                }
                let row = converter(&value, &blobs);
                if let Some(writer) = bank_handles.get_mut(&key) {
                    writer.add(&row)?;
                }
                print_count(log, &mut total_done);
                Ok(())
            })?;
        }

        // Close bank files. Empty banks are not written at all.
        finish_banks(&mut bank_handles)?;

        // Media files go under their original dictionary paths.
        if let Some(media_store_id) = store_id_for(&stores, "media") {
            for_each_row(&conn, media_store_id, sqlite_path, |_key, value, blobs| {
                if !matches!(value, JsValue::Object(_)) {
                    return Ok(());
                }
                let title = string_field(&value, "dictionary");
                let Some(dir_path) = dict_dirs.get(&title) else {
                    return Ok(());
                };
                let raw_path = string_field(&value, "path");
                let Some(media_path) = safe_media_path(&raw_path) else {
                    return Ok(());
                };
                let Some(data) = media_bytes(&value, &blobs) else {
                    log(&format!(
                        "  skipping media without content: {title} {media_path}"
                    ));
                    return Ok(());
                };
                let mut target = dir_path.clone();
                for part in media_path.split('/') {
                    target.push(part);
                }
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(io_msg)?;
                }
                fs::write(&target, &data).map_err(io_msg)?;
                print_count(log, &mut total_done);
                Ok(())
            })?;
        }
        Ok(())
    })();

    if let Err(err) = result {
        let _ = finish_banks(&mut bank_handles);
        return Err(err);
    }

    // Build one ZIP per dictionary, streaming files with low memory.
    let mut used_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut written = 0usize;
    for title in &dict_dir_list {
        let dir_path = &dict_dirs[title];
        let zip_name = safe_zip_name(title, &mut used_names);
        let zip_path = output_dir.join(&zip_name);
        zip_directory(dir_path, &zip_path)?;
        let size = fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0);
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
        let row = encode_inbound_row(&sample_value(), &[]);
        assert_eq!(
            compact(&row),
            r#"{"expression":"日本","reading":"にほん","score":-5,"flag":true,"nothing":null,"list":[1,null,2.5,"NaN","é"],"nested":{"a.b~c":"AQID","when":1577923200000,"re":{"source":"a+","flags":"7"},"empty":[]},"arr":[1,null,3],"$types":{"list.3":"nan","list":"arrayNonindexKeys","nested.a~1b~0c":"arraybuffer","nested.when":"date","nested.re":"regexp","nested.empty":"arrayNonindexKeys","arr":"arrayNonindexKeys"}}"#
        );
    }

    #[test]
    fn outbound_row_matches_yomitan_format() {
        let row = encode_outbound_row(&JsValue::Int(42), &sample_value(), &[]);
        assert_eq!(
            compact(&row),
            r#"{"$":[42,{"expression":"日本","reading":"にほん","score":-5,"flag":true,"nothing":null,"list":[1,null,2.5,"NaN","é"],"nested":{"a.b~c":"AQID","when":1577923200000,"re":{"source":"a+","flags":"7"},"empty":[]},"arr":[1,null,3]}],"$types":{"$":{"":"arrayNonindexKeys","1.list.3":"nan","1.list":"arrayNonindexKeys","1.nested.a~1b~0c":"arraybuffer","1.nested.when":"date","1.nested.re":"regexp","1.nested.empty":"arrayNonindexKeys","1.arr":"arrayNonindexKeys"}}}"#
        );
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
        let tag = JsValue::Object(vec![
            ("name".into(), JsValue::Str("n".into())),
            ("category".into(), JsValue::Str("c".into())),
            ("order".into(), JsValue::Int(5)),
            ("notes".into(), JsValue::Str("no".into())),
            ("score".into(), JsValue::Int(-2)),
        ]);
        assert_eq!(compact(&tag_bank_row(&tag, &[])), r#"["n","c",5,"no",-2]"#);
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
}
