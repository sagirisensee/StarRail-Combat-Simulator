//! Data source abstraction (`FileSystem` vs `MemoryDataStore`) for `hsr_data`.
//!
//! Enables zero-filesystem in-memory & chunked loading (required for `wasm32-unknown-unknown`
//! and Bilibili Toy / static CDN web deployment) while keeping zero-overhead filesystem
//! caching for native CLI workloads.

use rustc_hash::FxHashMap;
use serde_json::Value;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// Normalize a relative path under `TurnBasedGameData` to forward slashes with no leading `./` or `/`.
#[inline]
pub fn normalize_rel_path(rel_path: &str) -> String {
    let mut s = rel_path.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    while let Some(stripped) = s.strip_prefix('/') {
        s = stripped.to_string();
    }
    s
}

/// Pure in-memory backing store for `ExcelTables` & `GameDataLoader`.
///
/// Supports incremental chunk loading:
/// - `excel_tables`: accumulated rows per Excel filename (e.g. `"AvatarConfig.json"`),
///   so loading `core` + multiple `avatars/<id>` + `stages/<id>` chunks appends rows seamlessly.
/// - `files`: arbitrary relative JSON configs (e.g. `"Config/ConfigCharacter/..."`,
///   `"Config/ConfigAI/..."`, `"Config/GlobalConfig/GameCoreConstValue.json"`,
///   `"Config/ConfigCommonSkillPool/..."`).
/// - `servant_names` / `monster_names`: pre-extracted localized names so WASM never needs
///   the 54 MB `TextMapCHS.json`.
#[derive(Debug, Default, Clone)]
pub struct MemoryDataStore {
    pub excel_tables: FxHashMap<String, Vec<Value>>,
    pub files: FxHashMap<String, Arc<Value>>,
    pub servant_names: FxHashMap<i64, String>,
    pub monster_names: FxHashMap<i64, String>,
}

impl MemoryDataStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace a relative JSON config file (e.g. `"Config/ConfigCharacter/..."`).
    pub fn insert_json(&mut self, rel_path: impl AsRef<str>, value: Value) {
        let key = normalize_rel_path(rel_path.as_ref());
        self.files.insert(key, Arc::new(value));
    }

    /// Parse raw JSON bytes and insert as a relative config file.
    pub fn insert_json_bytes(&mut self, rel_path: impl AsRef<str>, bytes: &[u8]) -> io::Result<()> {
        let key = normalize_rel_path(rel_path.as_ref());
        let val: Value = serde_json::from_slice(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{key}: {e}")))?;
        self.files.insert(key, Arc::new(val));
        Ok(())
    }

    /// Append rows to an Excel table (e.g. `"AvatarConfig.json"`).
    pub fn append_excel_rows(&mut self, filename: impl Into<String>, rows: Vec<Value>) {
        self.excel_tables
            .entry(filename.into())
            .or_default()
            .extend(rows);
    }

    /// Parse a raw Excel JSON (array or object-of-rows) and append its rows to `filename`.
    pub fn append_excel_bytes(&mut self, filename: impl Into<String>, bytes: &[u8]) -> io::Result<()> {
        let fname = filename.into();
        let val: Value = serde_json::from_slice(bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{fname}: {e}")))?;
        let rows = match val {
            Value::Array(arr) => arr,
            Value::Object(map) => map.into_values().collect(),
            _ => Vec::new(),
        };
        self.append_excel_rows(fname, rows);
        Ok(())
    }

    /// Check whether a relative file exists in memory.
    pub fn has_file(&self, rel_path: &str) -> bool {
        let key = normalize_rel_path(rel_path);
        if self.files.contains_key(&key) {
            return true;
        }
        if let Some(fname) = key.strip_prefix("ExcelOutput/") {
            if self.excel_tables.contains_key(fname) {
                return true;
            }
        }
        false
    }

    /// Get a relative JSON file from memory.
    pub fn get_file(&self, rel_path: &str) -> Option<&Arc<Value>> {
        let key = normalize_rel_path(rel_path);
        self.files.get(&key)
    }

    /// Get Excel rows by filename (`"AvatarConfig.json"`), checking `excel_tables` first
    /// and falling back to `files["ExcelOutput/<filename>"]` if present.
    pub fn get_excel_rows(&self, filename: &str) -> Option<Vec<Value>> {
        if let Some(rows) = self.excel_tables.get(filename) {
            return Some(rows.clone());
        }
        let key = format!("ExcelOutput/{filename}");
        if let Some(val) = self.files.get(&key) {
            let rows = match val.as_ref() {
                Value::Array(arr) => arr.clone(),
                Value::Object(map) => map.values().cloned().collect(),
                _ => Vec::new(),
            };
            return Some(rows);
        }
        None
    }

    /// List all stored relative file paths under `dir_prefix` (sorted).
    pub fn list_prefix(&self, dir_prefix: &str) -> Vec<String> {
        let mut prefix = normalize_rel_path(dir_prefix);
        if !prefix.is_empty() && !prefix.ends_with('/') {
            prefix.push('/');
        }
        let mut out: Vec<String> = self
            .files
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        out.sort();
        out
    }

    /// Merge a web data chunk JSON object into this store.
    ///
    /// Recognized optional fields in `chunk`:
    /// - `"excel_rows"`: `{ "<Filename.json>": [ ...rows... ], ... }`
    /// - `"files"`: `{ "<Config/...json>": { ... }, ... }`
    /// - `"servant_names"`: `{ "<id>": "<name>", ... }`
    /// - `"monster_names"`: `{ "<id>": "<name>", ... }`
    pub fn merge_web_chunk(&mut self, chunk: &Value) -> io::Result<()> {
        let Some(obj) = chunk.as_object() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "web chunk must be a JSON object",
            ));
        };

        if let Some(Value::Object(excel_map)) = obj.get("excel_rows") {
            for (fname, rows_val) in excel_map {
                let rows = match rows_val {
                    Value::Array(arr) => arr.clone(),
                    Value::Object(m) => m.values().cloned().collect(),
                    _ => Vec::new(),
                };
                self.append_excel_rows(fname.clone(), rows);
            }
        }

        if let Some(Value::Object(files_map)) = obj.get("files") {
            for (rel_path, val) in files_map {
                self.insert_json(rel_path, val.clone());
            }
        }

        if let Some(Value::Object(sn_map)) = obj.get("servant_names") {
            for (k, v) in sn_map {
                if let (Ok(id), Some(name)) = (k.parse::<i64>(), v.as_str()) {
                    self.servant_names.insert(id, name.to_string());
                }
            }
        }

        if let Some(Value::Object(mn_map)) = obj.get("monster_names") {
            for (k, v) in mn_map {
                if let (Ok(id), Some(name)) = (k.parse::<i64>(), v.as_str()) {
                    self.monster_names.insert(id, name.to_string());
                }
            }
        }

        Ok(())
    }
}

/// Backing storage for `ExcelTables` and `GameDataLoader`.
#[derive(Debug, Clone)]
pub enum DataSource {
    FileSystem(PathBuf),
    Memory(MemoryDataStore),
}

impl DataSource {
    #[inline]
    pub fn is_memory(&self) -> bool {
        matches!(self, DataSource::Memory(_))
    }
}
