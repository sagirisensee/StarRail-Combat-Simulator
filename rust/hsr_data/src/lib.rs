//! Pure Rust loader and indexer for official `TurnBasedGameData`.
//!
//! Replaces Python `GameDataLoader` (`simulator/vm/loader.py`) as part of the
//! standalone Rust architecture (M3), with zero Python dependencies.

use rustc_hash::FxHashMap;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Extract an `f64` from either a raw JSON number or official `{"Value": <num>}` wrapper.
pub fn unwrap_excel_f64(v: Option<&Value>, default: f64) -> f64 {
    let Some(val) = v else {
        return default;
    };
    if let Some(n) = val.as_f64() {
        return n;
    }
    if let Some(obj) = val.as_object() {
        if let Some(n) = obj.get("Value").and_then(Value::as_f64) {
            return n;
        }
    }
    default
}

/// Extract an `i64` from either a raw JSON integer or official `{"Value": <num>}` wrapper.
pub fn unwrap_excel_i64(v: Option<&Value>, default: i64) -> i64 {
    let Some(val) = v else {
        return default;
    };
    if let Some(n) = val.as_i64() {
        return n;
    }
    if let Some(n) = val.as_f64() {
        return n.round() as i64;
    }
    if let Some(obj) = val.as_object() {
        if let Some(n) = obj.get("Value").and_then(Value::as_i64) {
            return n;
        }
        if let Some(n) = obj.get("Value").and_then(Value::as_f64) {
            return n.round() as i64;
        }
    }
    default
}

/// Extract a list of `f64` from an official `ParamList` array (`[{"Value": ...}, ...]`).
pub fn unwrap_param_list(v: Option<&Value>) -> Vec<f64> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter().map(|item| unwrap_excel_f64(Some(item), 0.0)).collect()
}

/// In-memory index over `Config/ConfigAbility`, `Config/ConfigGlobalModifier`,
/// and `Config/ConfigGlobalTaskListTemplate`.
#[derive(Debug, Default)]
pub struct AbilityIndex {
    pub abilities: FxHashMap<String, Value>,
    pub global_modifiers: FxHashMap<String, Value>,
    pub global_target_aliases: FxHashMap<String, Value>,
    pub global_templates: FxHashMap<String, Vec<Value>>,
    /// Maps `inner_modifier_name -> (ability_name, rel_path)`.
    pub ability_modifier_sources: FxHashMap<String, (String, String)>,
    /// Maps `symbol_name -> rel_path`.
    pub symbol_sources: FxHashMap<String, String>,
    pub files_scanned: usize,
}

impl AbilityIndex {
    /// Scan and index all non-layout JSON files under the official Config directories.
    pub fn load_from_root(data_root: &Path) -> io::Result<Self> {
        let mut idx = Self::default();
        let subdirs = [
            "ConfigAbility",
            "ConfigGlobalModifier",
            "ConfigGlobalTaskListTemplate",
        ];
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        for sub in subdirs {
            let base = data_root.join("Config").join(sub);
            if base.is_dir() {
                collect_json_files(data_root, &base, &mut files)?;
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));

        for (rel_path, path) in files {
            idx.ingest_file(&rel_path, &path)?;
            idx.files_scanned += 1;
        }
        Ok(idx)
    }

    fn ingest_file(&mut self, rel_path: &str, path: &Path) -> io::Result<()> {
        let raw = fs::read_to_string(path)?;
        let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&raw) else {
            return Ok(());
        };

        if let Some(Value::Array(list)) = data.get("AbilityList") {
            for ab in list {
                let Some(name) = ab.get("Name").and_then(Value::as_str) else {
                    continue;
                };
                if name.is_empty() || self.abilities.contains_key(name) {
                    continue;
                }
                if let Some(Value::Object(mods)) = ab.get("Modifiers") {
                    for inner_name in mods.keys() {
                        if !inner_name.is_empty()
                            && !self.ability_modifier_sources.contains_key(inner_name)
                        {
                            self.ability_modifier_sources.insert(
                                inner_name.clone(),
                                (name.to_string(), rel_path.to_string()),
                            );
                        }
                    }
                }
                self.abilities.insert(name.to_string(), ab.clone());
                self.symbol_sources
                    .entry(name.to_string())
                    .or_insert_with(|| rel_path.to_string());
            }
        }

        if let Some(Value::Object(gmods)) = data.get("GlobalModifiers") {
            for (mname, mval) in gmods {
                if !mname.is_empty() && mval.is_object() && !self.global_modifiers.contains_key(mname)
                {
                    self.global_modifiers.insert(mname.clone(), mval.clone());
                    self.symbol_sources
                        .entry(mname.clone())
                        .or_insert_with(|| rel_path.to_string());
                }
            }
        }

        if let Some(Value::Object(aliases)) = data.get("GlobalTargetAlias") {
            for (aname, aval) in aliases {
                if !aname.is_empty()
                    && aval.is_object()
                    && !self.global_target_aliases.contains_key(aname)
                {
                    self.global_target_aliases
                        .insert(aname.clone(), aval.clone());
                    self.symbol_sources
                        .entry(aname.clone())
                        .or_insert_with(|| rel_path.to_string());
                }
            }
        }

        if let Some(Value::Array(tpls)) = data.get("GlobalTemplates") {
            for tpl in tpls {
                if let Some(tname) = tpl.get("Name").and_then(Value::as_str) {
                    if !tname.is_empty() && !self.global_templates.contains_key(tname) {
                        let tasks = tpl
                            .get("TaskList")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        self.global_templates.insert(tname.to_string(), tasks);
                        self.symbol_sources
                            .entry(tname.to_string())
                            .or_insert_with(|| rel_path.to_string());
                    }
                }
            }
        }

        // Standalone ConfigGlobalTaskListTemplate file: {"Name": ..., "TaskList": [...]}
        if let (Some(tname), Some(Value::Array(tasks))) = (
            data.get("Name").and_then(Value::as_str),
            data.get("TaskList"),
        ) {
            if !tname.is_empty() && !self.global_templates.contains_key(tname) {
                self.global_templates
                    .insert(tname.to_string(), tasks.clone());
                self.symbol_sources
                    .entry(tname.to_string())
                    .or_insert_with(|| rel_path.to_string());
            }
        }

        if let Some(Value::Array(tpls)) = data.get("TaskListTemplate") {
            for tpl in tpls {
                if let Some(tname) = tpl.get("Name").and_then(Value::as_str) {
                    if !tname.is_empty() && !self.global_templates.contains_key(tname) {
                        let tasks = tpl
                            .get("TaskList")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        self.global_templates.insert(tname.to_string(), tasks);
                        self.symbol_sources
                            .entry(tname.to_string())
                            .or_insert_with(|| rel_path.to_string());
                    }
                }
            }
        }

        // Standalone ConfigGlobalModifier file: {"ModifierMap": {...}}
        if let Some(Value::Object(mmap)) = data.get("ModifierMap") {
            for (mname, mval) in mmap {
                if !mname.is_empty() && mval.is_object() && !self.global_modifiers.contains_key(mname)
                {
                    self.global_modifiers.insert(mname.clone(), mval.clone());
                    self.symbol_sources
                        .entry(mname.clone())
                        .or_insert_with(|| rel_path.to_string());
                }
            }
        }

        Ok(())
    }

    pub fn get_ability(&self, name: &str) -> Option<&Value> {
        self.abilities.get(name)
    }

    pub fn get_global_modifier(&self, name: &str) -> Option<&Value> {
        self.global_modifiers.get(name)
    }

    pub fn get_global_template(&self, name: &str) -> Option<&[Value]> {
        self.global_templates.get(name).map(Vec::as_slice)
    }

    pub fn get_global_target_alias(&self, name: &str) -> Option<&Value> {
        self.global_target_aliases.get(name)
    }
}

fn collect_json_files(
    data_root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> io::Result<()> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if fname.ends_with(".json") && !fname.ends_with(".layout.json") {
                    let rel = path
                        .strip_prefix(data_root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((rel, path));
                }
            }
        }
    }
    Ok(())
}

/// Pure-Rust entry point for `data/TurnBasedGameData/`.
#[derive(Debug, Clone)]
pub struct GameDataLoader {
    root: PathBuf,
}

impl GameDataLoader {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn excel_path(&self, filename: &str) -> PathBuf {
        self.root.join("ExcelOutput").join(filename)
    }

    /// Read an `ExcelOutput/*.json` table as a JSON array of rows (supporting both array and dict-keyed tables).
    pub fn read_excel_rows(&self, filename: &str) -> io::Result<Vec<Value>> {
        let path = self.excel_path(filename);
        let raw = fs::read_to_string(&path)?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{filename}: {e}")))?;
        match parsed {
            Value::Array(rows) => Ok(rows),
            Value::Object(map) => Ok(map.into_values().collect()),
            _ => Ok(Vec::new()),
        }
    }

    /// Load `AvatarBreakDamage.json` keyed by character level (`Level -> BreakBaseDamage`).
    pub fn load_break_base_damage_table(&self) -> io::Result<FxHashMap<u32, f64>> {
        let rows = self.read_excel_rows("AvatarBreakDamage.json")?;
        let mut map = FxHashMap::default();
        for row in rows {
            let lv = unwrap_excel_i64(row.get("Level"), 0);
            if lv > 0 {
                let dmg = unwrap_excel_f64(row.get("BreakBaseDamage"), 0.0);
                map.insert(lv as u32, dmg);
            }
        }
        Ok(map)
    }

    /// Load `MazeBuff.json` indexed by `(ID, Lv)`.
    pub fn load_maze_buffs(&self) -> io::Result<FxHashMap<(i64, i64), Value>> {
        let rows = self.read_excel_rows("MazeBuff.json")?;
        let mut map = FxHashMap::default();
        for row in rows {
            let id = unwrap_excel_i64(row.get("ID"), 0);
            let lv = unwrap_excel_i64(row.get("Lv"), 1);
            if id > 0 {
                map.insert((id, lv), row);
            }
        }
        Ok(map)
    }

    /// Load `StageConfig.json` indexed by `StageID`.
    pub fn load_stages(&self) -> io::Result<FxHashMap<i64, Value>> {
        let rows = self.read_excel_rows("StageConfig.json")?;
        let mut map = FxHashMap::default();
        for row in rows {
            let id = unwrap_excel_i64(row.get("StageID"), 0);
            if id > 0 {
                map.insert(id, row);
            }
        }
        Ok(map)
    }

    /// Load `MonsterConfig.json` indexed by `MonsterID`.
    pub fn load_monsters(&self) -> io::Result<FxHashMap<i64, Value>> {
        let rows = self.read_excel_rows("MonsterConfig.json")?;
        let mut map = FxHashMap::default();
        for row in rows {
            let id = unwrap_excel_i64(row.get("MonsterID"), 0);
            if id > 0 {
                map.insert(id, row);
            }
        }
        Ok(map)
    }

    /// Build the full `AbilityIndex` from `Config/ConfigAbility`, `ConfigGlobalModifier`, and `ConfigGlobalTaskListTemplate`.
    pub fn load_ability_index(&self) -> io::Result<AbilityIndex> {
        AbilityIndex::load_from_root(&self.root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_tbgd_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("data")
            .join("TurnBasedGameData")
    }

    #[test]
    fn test_unwrap_excel_helpers() {
        let wrapped = serde_json::json!({"Value": 3767.5535});
        assert!((unwrap_excel_f64(Some(&wrapped), 0.0) - 3767.5535).abs() < 1e-9);
        let raw = serde_json::json!(80);
        assert_eq!(unwrap_excel_i64(Some(&raw), 0), 80);
        let params = serde_json::json!([{"Value": 0.12}, {"Value": 0.24}]);
        assert_eq!(unwrap_param_list(Some(&params)), vec![0.12, 0.24]);
    }

    #[test]
    fn test_load_real_excel_tables_if_present() {
        let root = repo_tbgd_root();
        if !root.join("ExcelOutput").is_dir() {
            return;
        }
        let loader = GameDataLoader::new(&root);
        let break_tbl = loader
            .load_break_base_damage_table()
            .expect("load AvatarBreakDamage.json");
        let lv80 = *break_tbl.get(&80).expect("lv80 break base damage");
        assert!((lv80 - 3767.5535).abs() < 1e-3, "lv80={lv80}");

        let stages = loader.load_stages().expect("load StageConfig.json");
        assert!(stages.contains_key(&30511012), "stage 30511012 missing");
    }
}
