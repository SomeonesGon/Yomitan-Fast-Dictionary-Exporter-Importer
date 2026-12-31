//! Fast, low-memory importer from a Dexie collection JSON file directly into
//! a Firefox-based browser's Yomitan IndexedDB SQLite database.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::sync::{mpsc, Mutex};

use base64::Engine;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{Map, Value};

use crate::discover::Logger;
use crate::gecko::{self, JsValue};

#[derive(Clone)]
struct StoreMeta {
    id: i64,
    key_path: Option<String>,
    indexes: Vec<IndexMeta>,
}

#[derive(Clone)]
struct IndexMeta {
    id: i64,
    key_path: String,
    unique_index: bool,
}

struct RawRowBatch {
    /// Concatenated JSON byte slices of individual row objects.
    slab: Vec<u8>,
    ranges: Vec<(usize, usize)>,
}

struct EncodedRow {
    store_id: i64,
    key: Vec<u8>,
    data: Vec<u8>,
    index_data_values: Option<Vec<u8>>,
    index_entries: Vec<(i64, Vec<u8>, bool)>, // (index_id, encoded_val, is_unique)
}

fn io_msg(err: impl std::fmt::Display) -> String {
    err.to_string()
}

fn write_varint(mut n: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (n & 0x7F) as u8;
        n >>= 7;
        if n != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            break;
        }
    }
}

fn unescape_path_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '~' {
            match chars.next() {
                Some('0') => out.push('~'),
                Some('1') => out.push('.'),
                Some(other) => {
                    out.push('~');
                    out.push(other);
                }
                None => out.push('~'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn apply_type_tag(val: JsValue, tag: &str) -> JsValue {
    match tag {
        "arraybuffer" | "arrayBuffer" | "bytes" | "blob" | "file" => {
            if let JsValue::Str(ref b64) = val {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    return JsValue::Bytes(bytes);
                }
            }
            val
        }
        "date" => match val {
            JsValue::Int(ms) => JsValue::Date(ms as f64),
            JsValue::Float(ms) => JsValue::Date(ms),
            _ => val,
        },
        "nan" => JsValue::Float(f64::NAN),
        "infinity" => JsValue::Float(f64::INFINITY),
        "negativeInfinity" => JsValue::Float(f64::NEG_INFINITY),
        "undef" | "undefined" => JsValue::Undefined,
        _ => val,
    }
}

fn json_to_js(value: Value) -> JsValue {
    match value {
        Value::Null => JsValue::Null,
        Value::Bool(b) => JsValue::Bool(b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                JsValue::Int(i)
            } else if let Some(u) = n.as_u64() {
                JsValue::Float(u as f64)
            } else {
                JsValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => JsValue::Str(s),
        Value::Array(items) => JsValue::Array(items.into_iter().map(json_to_js).collect()),
        Value::Object(map) => JsValue::Object(
            map.into_iter()
                .map(|(k, v)| (k, json_to_js(v)))
                .collect(),
        ),
    }
}

fn apply_type_at_path(root: &mut JsValue, path: &str, tag: &str) {
    if path.is_empty() {
        let old = std::mem::replace(root, JsValue::Null);
        *root = apply_type_tag(old, tag);
        return;
    }
    let parts: Vec<String> = path.split('.').map(unescape_path_key).collect();
    let mut cur = root;
    for part in &parts[..parts.len() - 1] {
        cur = match cur {
            JsValue::Object(entries) => match entries.iter_mut().find(|(k, _)| k == part) {
                Some((_, v)) => v,
                None => return,
            },
            JsValue::Array(items) => match part.parse::<usize>().ok().and_then(|i| items.get_mut(i))
            {
                Some(v) => v,
                None => return,
            },
            _ => return,
        };
    }
    let last = &parts[parts.len() - 1];
    match cur {
        JsValue::Object(entries) => {
            if let Some((_, v)) = entries.iter_mut().find(|(k, _)| k == last) {
                let old = std::mem::replace(v, JsValue::Null);
                *v = apply_type_tag(old, tag);
            }
        }
        JsValue::Array(items) => {
            if let Some(v) = last.parse::<usize>().ok().and_then(|i| items.get_mut(i)) {
                let old = std::mem::replace(v, JsValue::Null);
                *v = apply_type_tag(old, tag);
            }
        }
        _ => {}
    }
}

fn apply_type_map(root: &mut JsValue, type_map: &Map<String, Value>) {
    for (path, tag_val) in type_map {
        if let Some(tag) = tag_val.as_str() {
            if tag != "arrayNonindexKeys" {
                apply_type_at_path(root, path, tag);
            }
        }
    }
}

/// Parse one Dexie row JSON object into `(key, value)`.
fn parse_dexie_row(
    json_bytes: &[u8],
    inbound: bool,
    key_path: Option<&str>,
    fallback_id: u64,
) -> Result<(JsValue, JsValue), String> {
    let mut parsed: Value = serde_json::from_slice(json_bytes).map_err(io_msg)?;
    if inbound {
        let mut type_map = None;
        if let Value::Object(ref mut map) = parsed {
            if let Some(Value::Object(t)) = map.remove("$types") {
                type_map = Some(t);
            }
        }
        let mut val = json_to_js(parsed);
        if let Some(t) = type_map {
            apply_type_map(&mut val, &t);
        }
        let key = if let Some(kp) = key_path {
            val.get(kp)
                .cloned()
                .unwrap_or(JsValue::Float(fallback_id as f64))
        } else {
            JsValue::Float(fallback_id as f64)
        };
        Ok((key, val))
    } else if let Value::Object(mut map) = parsed {
        let types_obj = map.remove("$types").and_then(|v| match v {
            Value::Object(mut m) => m.remove("$").and_then(|inner| match inner {
                Value::Object(t) => Some(t),
                _ => None,
            }),
            _ => None,
        });
        if let Some(Value::Array(mut pair)) = map.remove("$") {
            if pair.len() == 2 {
                let raw_val = pair.pop().unwrap();
                let raw_key = pair.pop().unwrap();
                let mut key = json_to_js(raw_key);
                let mut val = json_to_js(raw_val);
                if let Some(ref t) = types_obj {
                    let mut val_types = Map::new();
                    for (p, tv) in t {
                        if let Some(rest) = p.strip_prefix("1.") {
                            val_types.insert(rest.to_string(), tv.clone());
                        } else if p == "1" {
                            val_types.insert(String::new(), tv.clone());
                        } else if p == "0" {
                            if let Some(tag) = tv.as_str() {
                                key = apply_type_tag(key, tag);
                            }
                        }
                    }
                    apply_type_map(&mut val, &val_types);
                }
                return Ok((key, val));
            }
        }
        Err("Unexpected outbound row shape in collection JSON".into())
    } else {
        Err("Expected JSON object row in collection JSON".into())
    }
}

fn build_indexes(
    store: &StoreMeta,
    value: &JsValue,
    key_buf: &mut Vec<u8>,
) -> (Option<Vec<u8>>, Vec<(i64, Vec<u8>, bool)>) {
    let mut idv = Vec::new();
    let mut entries = Vec::with_capacity(store.indexes.len());
    for idx in &store.indexes {
        if let Some(field) = value.get(&idx.key_path) {
            if gecko::encode_key_into(field, key_buf).is_ok() && !key_buf.is_empty() {
                write_varint((idx.id as u64) << 1, &mut idv);
                write_varint(key_buf.len() as u64, &mut idv);
                idv.extend_from_slice(key_buf);
                idv.push(0);
                entries.push((idx.id, key_buf.clone(), idx.unique_index));
            }
        }
    }
    let idv_opt = if idv.is_empty() { None } else { Some(idv) };
    (idv_opt, entries)
}

/// Minimal streaming byte reader over a `BufReader<File>` for navigating Dexie JSON.
struct StreamReader<R: Read> {
    inner: BufReader<R>,
}

impl<R: Read> StreamReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner: BufReader::with_capacity(8 * 1024 * 1024, inner),
        }
    }

    fn peek(&mut self) -> Result<Option<u8>, String> {
        let buf = self.inner.fill_buf().map_err(io_msg)?;
        Ok(buf.first().copied())
    }

    fn next_byte(&mut self) -> Result<Option<u8>, String> {
        let buf = self.inner.fill_buf().map_err(io_msg)?;
        if let Some(&b) = buf.first() {
            self.inner.consume(1);
            Ok(Some(b))
        } else {
            Ok(None)
        }
    }

    fn skip_ws(&mut self) -> Result<Option<u8>, String> {
        loop {
            let buf = self.inner.fill_buf().map_err(io_msg)?;
            if buf.is_empty() {
                return Ok(None);
            }
            if let Some(idx) = buf
                .iter()
                .position(|&b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
            {
                let b = buf[idx];
                self.inner.consume(idx);
                return Ok(Some(b));
            }
            let len = buf.len();
            self.inner.consume(len);
        }
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), String> {
        match self.skip_ws()? {
            Some(b) if b == expected => {
                self.inner.consume(1);
                Ok(())
            }
            Some(other) => Err(format!(
                "Expected '{}', found '{}'",
                expected as char, other as char
            )),
            None => Err(format!("Unexpected EOF waiting for '{}'", expected as char)),
        }
    }

    fn read_json_string(&mut self) -> Result<String, String> {
        self.expect_byte(b'"')?;
        let mut raw = vec![b'"'];
        let mut escape = false;
        loop {
            let b = self
                .next_byte()?
                .ok_or_else(|| "Unexpected EOF in JSON string".to_string())?;
            raw.push(b);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                break;
            }
        }
        serde_json::from_slice(&raw).map_err(io_msg)
    }

    /// Read one complete JSON value (object/array/string/primitive) into `out` starting at `out.len()`.
    fn read_raw_value_into(&mut self, out: &mut Vec<u8>) -> Result<(), String> {
        let first = self
            .skip_ws()?
            .ok_or_else(|| "Unexpected EOF reading JSON value".to_string())?;
        if first != b'{' && first != b'[' && first != b'"' {
            loop {
                match self.peek()? {
                    Some(b) if matches!(b, b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n') => {
                        break
                    }
                    Some(b) => {
                        out.push(b);
                        self.inner.consume(1);
                    }
                    None => break,
                }
            }
            return Ok(());
        }
        let mut depth: usize = 0;
        let mut in_str = false;
        let mut escape = false;
        loop {
            let buf = self.inner.fill_buf().map_err(io_msg)?;
            if buf.is_empty() {
                return Err("Unexpected EOF inside JSON value".into());
            }
            let mut consumed = 0;
            let mut done = false;
            while consumed < buf.len() {
                let b = buf[consumed];
                consumed += 1;
                if in_str {
                    if escape {
                        escape = false;
                    } else if b == b'\\' {
                        escape = true;
                    } else if b == b'"' {
                        in_str = false;
                        if depth == 0 {
                            done = true;
                            break;
                        }
                    }
                } else {
                    match b {
                        b'"' => in_str = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                done = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            out.extend_from_slice(&buf[..consumed]);
            self.inner.consume(consumed);
            if done {
                return Ok(());
            }
        }
    }

    fn skip_raw_value(&mut self) -> Result<(), String> {
        let mut scratch = Vec::new();
        self.read_raw_value_into(&mut scratch)
    }
}

/// Check that the database isn't locked by a running browser and clone its schema
/// into a temporary SQLite file so the original stays untouched on error.
fn prepare_temp_db(
    sqlite_path: &Path,
    tmp_path: &Path,
) -> Result<(Connection, HashMap<String, StoreMeta>, Vec<String>), String> {
    let probe = Connection::open_with_flags(sqlite_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|err| {
            format!(
                "Could not open the Yomitan database for writing ({err}). Close the browser and try again."
            )
        })?;
    probe
        .busy_timeout(std::time::Duration::from_millis(500))
        .map_err(io_msg)?;
    // Verify we can take a write lock (fails immediately if browser holds it).
    probe.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").map_err(|_| {
        "The Yomitan database is currently locked. Close Firefox/Zen Browser and try again."
            .to_string()
    })?;

    // Copy schema DDL and metadata tables from the existing DB.
    // Indexes and triggers are created after bulk load:
    // - Secondary indexes (value_locale partial indexes) don't need to be checked on 40M+ inserts.
    // - Triggers reference Firefox's custom `update_refcount()` SQL function.
    let mut table_ddl: Vec<String> = Vec::new();
    let mut post_ddl: Vec<String> = Vec::new();
    {
        let mut stmt = probe
            .prepare("SELECT type, sql FROM sqlite_master WHERE sql IS NOT NULL AND type IN ('table', 'index', 'trigger') ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END")
            .map_err(io_msg)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(io_msg)?;
        for row in rows {
            let (kind, sql) = row.map_err(io_msg)?;
            if kind == "table" {
                table_ddl.push(sql);
            } else {
                post_ddl.push(sql);
            }
        }
    }

    let db_rows: Vec<(String, String, i64, i64, i64, i64)> = {
        let mut stmt = probe
            .prepare("SELECT name, origin, version, last_vacuum_time, last_analyze_time, last_vacuum_size FROM database")
            .map_err(io_msg)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .map_err(io_msg)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(io_msg)?
    };

    let os_rows: Vec<(i64, i64, String, Option<String>)> = {
        let mut stmt = probe
            .prepare("SELECT id, auto_increment, name, key_path FROM object_store")
            .map_err(io_msg)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(io_msg)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(io_msg)?
    };

    let idx_rows: Vec<(i64, i64, String, String, i64, i64, Option<String>, i64)> = {
        let mut stmt = probe
            .prepare("SELECT id, object_store_id, name, key_path, unique_index, multientry, locale, is_auto_locale FROM object_store_index ORDER BY id")
            .map_err(io_msg)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })
            .map_err(io_msg)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(io_msg)?
    };

    // Match the original DB's page_size, user_version (Firefox IDB schema version,
    // e.g. 416), and application_id so Gecko accepts the database immediately.
    let page_size: i64 = probe
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap_or(4096);
    let user_version: i64 = probe
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    let application_id: i64 = probe
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .unwrap_or(0);
    drop(probe);

    if tmp_path.exists() {
        let _ = fs::remove_file(tmp_path);
    }
    let out = Connection::open(tmp_path).map_err(io_msg)?;
    out.execute_batch(&format!(
        "PRAGMA page_size = {page_size};
         PRAGMA user_version = {user_version};
         PRAGMA application_id = {application_id};
         PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA locking_mode = EXCLUSIVE;
         PRAGMA cache_size = -524288;
         PRAGMA mmap_size = 2147483648;
         PRAGMA temp_store = MEMORY;
         PRAGMA foreign_keys = OFF;"
    ))
    .map_err(io_msg)?;

    for sql in table_ddl {
        out.execute_batch(&sql).map_err(io_msg)?;
    }
    for (name, origin, version, lvt, lat, lvs) in db_rows {
        out.execute(
            "INSERT INTO database (name, origin, version, last_vacuum_time, last_analyze_time, last_vacuum_size) VALUES (?, ?, ?, ?, ?, ?)",
            params![name, origin, version, lvt, lat, lvs],
        )
        .map_err(io_msg)?;
    }

    let mut store_map: HashMap<String, StoreMeta> = HashMap::new();
    let mut id_to_name: HashMap<i64, String> = HashMap::new();
    for (id, auto_inc, name, key_path) in os_rows {
        out.execute(
            "INSERT INTO object_store (id, auto_increment, name, key_path) VALUES (?, ?, ?, ?)",
            params![id, auto_inc, name, key_path],
        )
        .map_err(io_msg)?;
        id_to_name.insert(id, name.clone());
        store_map.insert(
            name,
            StoreMeta {
                id,
                key_path,
                indexes: Vec::new(),
            },
        );
    }
    for (id, os_id, name, key_path, unique_idx, multientry, locale, is_auto_locale) in idx_rows {
        out.execute(
            "INSERT INTO object_store_index (id, object_store_id, name, key_path, unique_index, multientry, locale, is_auto_locale) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![id, os_id, name, key_path, unique_idx, multientry, locale, is_auto_locale],
        )
        .map_err(io_msg)?;
        if let Some(sname) = id_to_name.get(&os_id) {
            if let Some(meta) = store_map.get_mut(sname) {
                meta.indexes.push(IndexMeta {
                    id,
                    key_path,
                    unique_index: unique_idx != 0,
                });
            }
        }
    }
    Ok((out, store_map, post_ddl))
}

/// Import a Dexie collection JSON file into `sqlite_path` with low memory use.
/// The browser must be closed while importing.
pub fn import_collection(
    json_path: &Path,
    sqlite_path: &Path,
    log: Logger,
) -> Result<(), String> {
    let tmp_path = sqlite_path.with_file_name(format!(
        "{}.importing",
        sqlite_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));

    log(&format!("Opening {}...", json_path.display()));
    let file = File::open(json_path).map_err(io_msg)?;
    let (conn, stores, post_ddl) = prepare_temp_db(sqlite_path, &tmp_path)?;

    let res = (|| -> Result<(), String> {
        let mut reader = StreamReader::new(file);
        reader.expect_byte(b'{')?;
        // Walk top-level object looking for "data".
        let mut found_data = false;
        loop {
            match reader.skip_ws()? {
                Some(b'}') => {
                    reader.next_byte()?;
                    break;
                }
                Some(b',') => {
                    reader.next_byte()?;
                }
                Some(b'"') => {
                    let key = reader.read_json_string()?;
                    reader.expect_byte(b':')?;
                    if key == "data" {
                        found_data = true;
                        break;
                    }
                    reader.skip_raw_value()?;
                }
                _ => return Err("Invalid top-level JSON structure".into()),
            }
        }
        if !found_data {
            return Err("Missing 'data' field in Dexie collection JSON".into());
        }

        // Walk "data" object looking for inner "data" array of tables.
        reader.expect_byte(b'{')?;
        let mut found_tables = false;
        loop {
            match reader.skip_ws()? {
                Some(b'}') => {
                    reader.next_byte()?;
                    break;
                }
                Some(b',') => {
                    reader.next_byte()?;
                }
                Some(b'"') => {
                    let key = reader.read_json_string()?;
                    reader.expect_byte(b':')?;
                    if key == "data" {
                        found_tables = true;
                        break;
                    }
                    reader.skip_raw_value()?;
                }
                _ => return Err("Invalid 'data' object in Dexie collection JSON".into()),
            }
        }
        if !found_tables {
            return Err("Missing 'data.data' tables array in Dexie collection JSON".into());
        }

        let decode_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 8);

        conn.execute_batch("BEGIN").map_err(io_msg)?;
        let mut total_imported: u64 = 0;

        reader.expect_byte(b'[')?;
        let mut first_table = true;
        loop {
            match reader.skip_ws()? {
                Some(b']') => {
                    reader.next_byte()?;
                    break;
                }
                Some(b',') if !first_table => {
                    reader.next_byte()?;
                }
                _ if !first_table => return Err("Expected ',' or ']' in tables array".into()),
                _ => {}
            }
            first_table = false;

            // Parse table header fields until "rows": [
            reader.expect_byte(b'{')?;
            let mut table_name = String::new();
            let mut inbound = false;
            loop {
                match reader.skip_ws()? {
                    Some(b'}') => {
                        reader.next_byte()?;
                        break;
                    }
                    Some(b',') => {
                        reader.next_byte()?;
                    }
                    Some(b'"') => {
                        let key = reader.read_json_string()?;
                        reader.expect_byte(b':')?;
                        match key.as_str() {
                            "tableName" => table_name = reader.read_json_string()?,
                            "inbound" => {
                                let mut lit = Vec::new();
                                reader.read_raw_value_into(&mut lit)?;
                                inbound = lit == b"true";
                            }
                            "rows" => {
                                let store_meta = stores.get(&table_name).cloned();
                                if let Some(store) = store_meta {
                                    log(&format!("Importing {table_name}..."));
                                    let count = import_table_rows(
                                        &mut reader,
                                        &conn,
                                        &store,
                                        inbound,
                                        decode_workers,
                                        &mut total_imported,
                                        log,
                                    )?;
                                    log(&format!("  {table_name}: {count} rows"));
                                } else {
                                    log(&format!("  skipping unknown table {table_name}"));
                                    reader.skip_raw_value()?;
                                }
                            }
                            _ => reader.skip_raw_value()?,
                        }
                    }
                    _ => return Err("Invalid table object in Dexie collection JSON".into()),
                }
            }
        }

        conn.execute_batch("COMMIT;").map_err(io_msg)?;
        for sql in post_ddl {
            conn.execute_batch(&sql).map_err(io_msg)?;
        }
        // Switch back to WAL mode to match Firefox IndexedDB defaults cleanly.
        let _ = conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;");
        drop(conn);

        // Remove any stale WAL/SHM files before replacing the main SQLite file.
        for suffix in ["-wal", "-shm"] {
            let p = sqlite_path.with_file_name(format!(
                "{}{suffix}",
                sqlite_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
            let _ = fs::remove_file(p);
        }
        fs::rename(&tmp_path, sqlite_path).map_err(io_msg)?;
        log(&format!("Done. Imported {total_imported} rows into {}.", sqlite_path.display()));
        Ok(())
    })();

    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

fn import_table_rows(
    reader: &mut StreamReader<File>,
    conn: &Connection,
    store: &StoreMeta,
    inbound: bool,
    workers: usize,
    total_imported: &mut u64,
    log: Logger,
) -> Result<u64, String> {
    reader.expect_byte(b'[')?;
    const BATCH_ROWS: usize = 1024;
    const BATCH_SLAB_LIMIT: usize = 1024 * 1024;

    let (raw_tx, raw_rx) = mpsc::sync_channel::<RawRowBatch>(workers * 2);
    let raw_rx = Mutex::new(raw_rx);
    let (enc_tx, enc_rx) = mpsc::sync_channel::<Vec<EncodedRow>>(workers * 2);
    let first_err: Mutex<Option<String>> = Mutex::new(None);
    let first_err_ref = &first_err;
    let raw_rx_ref = &raw_rx;

    let mut table_count: u64 = 0;

    let scope_res: Result<(), String> = std::thread::scope(|scope| {
        for _ in 0..workers {
            let enc_tx = enc_tx.clone();
            let store = store.clone();
            scope.spawn(move || {
                let mut raw_buf = Vec::with_capacity(4 * 1024);
                let mut comp_buf = Vec::with_capacity(4 * 1024);
                let mut key_buf = Vec::with_capacity(64);
                let mut idx_key_buf = Vec::with_capacity(64);
                let mut snap_enc = snap::raw::Encoder::new();
                let mut fallback_id: u64 = 1;
                loop {
                    if first_err_ref.lock().unwrap().is_some() {
                        break;
                    }
                    let batch = {
                        let g = raw_rx_ref.lock().unwrap();
                        g.recv()
                    };
                    let Ok(batch) = batch else {
                        break;
                    };
                    let mut out_rows = Vec::with_capacity(batch.ranges.len());
                    for (s, e) in batch.ranges {
                        let row_bytes = &batch.slab[s..e];
                        let (key, val) = match parse_dexie_row(
                            row_bytes,
                            inbound,
                            store.key_path.as_deref(),
                            fallback_id,
                        ) {
                            Ok(pair) => pair,
                            Err(err) => {
                                let mut slot = first_err_ref.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(err);
                                }
                                return;
                            }
                        };
                        fallback_id += 1;
                        if let Err(err) = gecko::encode_key_into(&key, &mut key_buf) {
                            let mut slot = first_err_ref.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(err);
                            }
                            return;
                        }
                        if let Err(err) = gecko::encode_value_with_scratch(
                            &val,
                            &mut raw_buf,
                            &mut snap_enc,
                            &mut comp_buf,
                        ) {
                            let mut slot = first_err_ref.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(err);
                            }
                            return;
                        }
                        let (idv, idx_entries) = build_indexes(&store, &val, &mut idx_key_buf);
                        out_rows.push(EncodedRow {
                            store_id: store.id,
                            key: key_buf.clone(),
                            data: comp_buf.clone(),
                            index_data_values: idv,
                            index_entries: idx_entries,
                        });
                    }
                    if enc_tx.send(out_rows).is_err() {
                        break;
                    }
                }
            });
        }
        drop(enc_tx);

        // Writer runs on this scope thread concurrently? No — spawn a tiny reader thread
        // so this thread owns `&Connection` (rusqlite::Connection is !Sync).
        let read_handle = scope.spawn(move || -> Result<(), String> {
            let mut slab = Vec::with_capacity(256 * 1024);
            let mut ranges = Vec::with_capacity(BATCH_ROWS);
            let mut first = true;
            loop {
                match reader.skip_ws()? {
                    Some(b']') => {
                        reader.next_byte()?;
                        break;
                    }
                    Some(b',') if !first => {
                        reader.next_byte()?;
                    }
                    _ if !first => return Err("Expected ',' or ']' in rows array".into()),
                    _ => {}
                }
                first = false;
                let s = slab.len();
                reader.read_raw_value_into(&mut slab)?;
                let e = slab.len();
                ranges.push((s, e));
                if ranges.len() >= BATCH_ROWS || slab.len() >= BATCH_SLAB_LIMIT {
                    let batch = RawRowBatch {
                        slab: std::mem::replace(&mut slab, Vec::with_capacity(256 * 1024)),
                        ranges: std::mem::replace(&mut ranges, Vec::with_capacity(BATCH_ROWS)),
                    };
                    if raw_tx.send(batch).is_err() {
                        break;
                    }
                }
            }
            if !ranges.is_empty() {
                let _ = raw_tx.send(RawRowBatch { slab, ranges });
            }
            drop(raw_tx);
            Ok(())
        });

        let mut ins_obj = conn
            .prepare_cached(
                "INSERT INTO object_data (object_store_id, key, index_data_values, file_ids, data) VALUES (?, ?, ?, NULL, ?)",
            )
            .map_err(io_msg)?;
        let mut ins_idx = conn
            .prepare_cached(
                "INSERT INTO index_data (index_id, value, object_data_key, object_store_id, value_locale) VALUES (?, ?, ?, ?, NULL)",
            )
            .map_err(io_msg)?;
        let mut ins_uniq = conn
            .prepare_cached(
                "INSERT OR REPLACE INTO unique_index_data (index_id, value, object_store_id, object_data_key, value_locale) VALUES (?, ?, ?, ?, NULL)",
            )
            .map_err(io_msg)?;

        for batch in enc_rx {
            for row in batch {
                ins_obj
                    .execute(params![
                        row.store_id,
                        row.key,
                        row.index_data_values,
                        row.data
                    ])
                    .map_err(io_msg)?;
                for (index_id, val_bytes, is_unique) in row.index_entries {
                    if is_unique {
                        ins_uniq
                            .execute(params![index_id, val_bytes, row.store_id, row.key])
                            .map_err(io_msg)?;
                    } else {
                        ins_idx
                            .execute(params![index_id, val_bytes, row.key, row.store_id])
                            .map_err(io_msg)?;
                    }
                }
                table_count += 1;
                *total_imported += 1;
                if *total_imported % 50_000 == 0 {
                    log(&format!("  imported {total_imported} rows..."));
                }
            }
        }

        read_handle
            .join()
            .map_err(|_| "Reader thread panicked".to_string())??;
        Ok(())
    });

    scope_res?;
    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }
    Ok(table_count)
}
