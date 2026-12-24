//! ConfigAbility / ConfigGlobalModifier / ConfigGlobalTaskListTemplate indexer
//! with presentation pruning and zero-dependency binary disk cache.

use crate::prunable::{prune_ability_value, prune_modifier_value, prune_task_list};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const CACHE_MAGIC: &[u8; 8] = b"HSRABI01";
const CACHE_VERSION: u32 = 2;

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
    pub loaded_from_cache: bool,
}

impl AbilityIndex {
    /// Load from binary cache if valid (matching file_count & max_mtime_ns),
    /// otherwise scan & prune all Config JSON files and write the cache atomically.
    pub fn load_from_root(data_root: &Path) -> io::Result<Self> {
        Self::load_with_cache(data_root, default_cache_path(data_root).as_deref())
    }

    pub fn load_with_cache(data_root: &Path, cache_path: Option<&Path>) -> io::Result<Self> {
        let (files, max_mtime_ns) = scan_ability_files(data_root)?;
        let abs_root = fs::canonicalize(data_root).unwrap_or_else(|_| data_root.to_path_buf());
        let abs_root_str = abs_root.to_string_lossy().replace('\\', "/");
        let file_count = files.len() as u64;

        if let Some(cp) = cache_path {
            if cp.is_file() {
                if let Ok(mut idx) = read_binary_cache(cp, &abs_root_str, file_count, max_mtime_ns) {
                    idx.files_scanned = files.len();
                    idx.loaded_from_cache = true;
                    return Ok(idx);
                }
            }
        }

        let mut idx = Self::default();
        for (rel_path, path) in &files {
            idx.ingest_file(rel_path, path)?;
            idx.files_scanned += 1;
        }

        if let Some(cp) = cache_path {
            let _ = write_binary_cache_atomic(cp, &abs_root_str, file_count, max_mtime_ns, &idx);
        }
        Ok(idx)
    }

    fn ingest_file(&mut self, rel_path: &str, path: &Path) -> io::Result<()> {
        let raw = fs::read_to_string(path)?;
        self.ingest_json_str(rel_path, &raw)
    }

    /// Parse a raw ConfigAbility / GlobalModifier / GlobalTemplate JSON string and ingest it.
    pub fn ingest_json_str(&mut self, rel_path: &str, raw: &str) -> io::Result<()> {
        let Ok(val) = serde_json::from_str::<Value>(raw) else {
            return Ok(());
        };
        self.ingest_json_value(rel_path, &val);
        Ok(())
    }

    /// Ingest an already-parsed ConfigAbility / GlobalModifier / GlobalTemplate JSON value
    /// (performing presentation pruning).
    pub fn ingest_json_value(&mut self, rel_path: &str, val: &Value) {
        let Some(data) = val.as_object() else {
            return;
        };

        if let Some(Value::Array(list)) = data.get("AbilityList") {
            for ab in list {
                let Some(name) = ab.get("Name").and_then(Value::as_str) else {
                    continue;
                };
                if name.is_empty() || self.abilities.contains_key(name) {
                    continue;
                }
                let pruned = prune_ability_value(ab);
                if let Some(Value::Object(mods)) = pruned.get("Modifiers") {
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
                self.abilities.insert(name.to_string(), pruned);
                self.symbol_sources
                    .entry(name.to_string())
                    .or_insert_with(|| rel_path.to_string());
            }
        }

        if let Some(Value::Object(gmods)) = data.get("GlobalModifiers") {
            for (mname, mval) in gmods {
                if !mname.is_empty()
                    && mval.is_object()
                    && !self.global_modifiers.contains_key(mname)
                {
                    self.global_modifiers
                        .insert(mname.clone(), prune_modifier_value(mval));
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
                            .map(|a| prune_task_list(a))
                            .unwrap_or_default();
                        self.global_templates.insert(tname.to_string(), tasks);
                        self.symbol_sources
                            .entry(tname.to_string())
                            .or_insert_with(|| rel_path.to_string());
                    }
                }
            }
        }

        if let (Some(tname), Some(Value::Array(tasks))) = (
            data.get("Name").and_then(Value::as_str),
            data.get("TaskList"),
        ) {
            if !tname.is_empty() && !self.global_templates.contains_key(tname) {
                self.global_templates
                    .insert(tname.to_string(), prune_task_list(tasks));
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
                            .map(|a| prune_task_list(a))
                            .unwrap_or_default();
                        self.global_templates.insert(tname.to_string(), tasks);
                        self.symbol_sources
                            .entry(tname.to_string())
                            .or_insert_with(|| rel_path.to_string());
                    }
                }
            }
        }

        if let Some(Value::Object(mmap)) = data.get("ModifierMap") {
            for (mname, mval) in mmap {
                if !mname.is_empty()
                    && mval.is_object()
                    && !self.global_modifiers.contains_key(mname)
                {
                    self.global_modifiers
                        .insert(mname.clone(), prune_modifier_value(mval));
                    self.symbol_sources
                        .entry(mname.clone())
                        .or_insert_with(|| rel_path.to_string());
                }
            }
        }
    }

    /// Merge another `AbilityIndex` into `self` (existing keys are preserved).
    pub fn merge(&mut self, other: AbilityIndex) {
        for (k, v) in other.abilities {
            self.abilities.entry(k).or_insert(v);
        }
        for (k, v) in other.global_modifiers {
            self.global_modifiers.entry(k).or_insert(v);
        }
        for (k, v) in other.global_target_aliases {
            self.global_target_aliases.entry(k).or_insert(v);
        }
        for (k, v) in other.global_templates {
            self.global_templates.entry(k).or_insert(v);
        }
        for (k, v) in other.ability_modifier_sources {
            self.ability_modifier_sources.entry(k).or_insert(v);
        }
        for (k, v) in other.symbol_sources {
            self.symbol_sources.entry(k).or_insert(v);
        }
    }

    /// Merge pre-pruned ability / modifier / alias / template entries from a web data chunk JSON.
    pub fn merge_web_chunk(&mut self, chunk: &Value) -> io::Result<()> {
        let Some(obj) = chunk.as_object() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "web chunk must be a JSON object",
            ));
        };

        if let Some(Value::Object(abs)) = obj.get("abilities") {
            for (name, ab) in abs {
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
                                (name.clone(), "web_chunk".to_string()),
                            );
                        }
                    }
                }
                self.abilities.insert(name.clone(), ab.clone());
            }
        }

        if let Some(Value::Object(gmods)) = obj.get("global_modifiers") {
            for (name, mval) in gmods {
                if !name.is_empty() && !self.global_modifiers.contains_key(name) {
                    self.global_modifiers.insert(name.clone(), mval.clone());
                }
            }
        }

        if let Some(Value::Object(aliases)) = obj.get("global_target_aliases") {
            for (name, aval) in aliases {
                if !name.is_empty() && !self.global_target_aliases.contains_key(name) {
                    self.global_target_aliases.insert(name.clone(), aval.clone());
                }
            }
        }

        if let Some(Value::Object(tpls)) = obj.get("global_templates") {
            for (name, tval) in tpls {
                if !name.is_empty() && !self.global_templates.contains_key(name) {
                    if let Some(arr) = tval.as_array() {
                        self.global_templates.insert(name.clone(), arr.clone());
                    }
                }
            }
        }

        Ok(())
    }

    /// Serialize this `AbilityIndex` to an in-memory binary blob (`HSRABI01` format).
    pub fn to_bytes(&self) -> io::Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(64 * 1024);
        write_index_payload(&mut buf, "", 0, 0, self)?;
        Ok(buf)
    }

    /// Deserialize an `AbilityIndex` from an in-memory binary blob (`HSRABI01` format).
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let mut cursor = io::Cursor::new(bytes);
        read_index_payload(&mut cursor, None)
    }

    #[inline]
    pub fn get_ability(&self, name: &str) -> Option<&Value> {
        self.abilities.get(name)
    }

    #[inline]
    pub fn get_global_modifier(&self, name: &str) -> Option<&Value> {
        self.global_modifiers.get(name)
    }

    #[inline]
    pub fn get_global_template(&self, name: &str) -> Option<&[Value]> {
        self.global_templates.get(name).map(Vec::as_slice)
    }

    #[inline]
    pub fn get_global_target_alias(&self, name: &str) -> Option<&Value> {
        self.global_target_aliases.get(name)
    }

    /// Recursively collect all transitively referenced ability names starting from `seeds`.
    /// Also reports whether `AttachAvatarChange` was encountered and any explicit `NewAvatarID`s.
    pub fn collect_transitive_abilities<'a>(
        &'a self,
        seeds: impl IntoIterator<Item = &'a str>,
    ) -> (Vec<String>, bool, FxHashSet<i64>) {
        let mut loaded: FxHashSet<String> = FxHashSet::default();
        let mut order: Vec<String> = Vec::new();
        let mut queue: VecDeque<String> = seeds
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let mut scanned_gtpls: FxHashSet<String> = FxHashSet::default();
        let mut scanned_gmods: FxHashSet<String> = FxHashSet::default();
        let mut has_avatar_change = false;
        let mut avatar_change_ids = FxHashSet::default();

        while let Some(ab_name) = queue.pop_front() {
            if ab_name.is_empty() || loaded.contains(&ab_name) {
                continue;
            }
            let Some(ab_obj) = self.abilities.get(&ab_name) else {
                continue;
            };
            loaded.insert(ab_name.clone());
            order.push(ab_name);
            self.collect_refs_in_value(
                ab_obj,
                &loaded,
                &mut queue,
                &mut scanned_gtpls,
                &mut scanned_gmods,
                &mut has_avatar_change,
                &mut avatar_change_ids,
            );
        }
        (order, has_avatar_change, avatar_change_ids)
    }

    fn collect_refs_in_value(
        &self,
        node: &Value,
        loaded: &FxHashSet<String>,
        queue: &mut VecDeque<String>,
        scanned_gtpls: &mut FxHashSet<String>,
        scanned_gmods: &mut FxHashSet<String>,
        has_avatar_change: &mut bool,
        avatar_change_ids: &mut FxHashSet<i64>,
    ) {
        match node {
            Value::Object(obj) => {
                let nt = obj.get("$type").and_then(Value::as_str).unwrap_or("");
                match nt {
                    "RPG.GameCore.TriggerAbility"
                    | "RPG.GameCore.TurnInsertAbility"
                    | "RPG.GameCore.TurnInsertAction"
                    | "RPG.GameCore.OwnerEntityAddAbility"
                    | "RPG.GameCore.AddStageAbilityByName" => {
                        if let Some(aval) = extract_str_or_value(obj.get("AbilityName")) {
                            if !loaded.contains(aval) {
                                queue.push_back(aval.to_string());
                            }
                        }
                        if let Some(Value::Array(arr)) = obj.get("AbilityNameList") {
                            for item in arr {
                                if let Some(iv) = extract_str_or_value(Some(item)) {
                                    if !loaded.contains(iv) {
                                        queue.push_back(iv.to_string());
                                    }
                                }
                            }
                        }
                    }
                    "RPG.GameCore.TriggerParallelAbility" => {
                        if let Some(Value::Array(arr)) = obj.get("ParallelAbilityList") {
                            for p_ent in arr {
                                if let Some(aval) = extract_str_or_value(p_ent.get("AbilityName")) {
                                    if !loaded.contains(aval) {
                                        queue.push_back(aval.to_string());
                                    }
                                }
                            }
                        }
                    }
                    "RPG.GameCore.IncludeTaskListTemplate" => {
                        if let Some(tval) = extract_str_or_value(obj.get("Name")) {
                            if scanned_gtpls.insert(tval.to_string()) {
                                if let Some(tasks) = self.global_templates.get(tval) {
                                    for t in tasks {
                                        self.collect_refs_in_value(
                                            t,
                                            loaded,
                                            queue,
                                            scanned_gtpls,
                                            scanned_gmods,
                                            has_avatar_change,
                                            avatar_change_ids,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    "RPG.GameCore.AddModifier" => {
                        if let Some(mval) = extract_str_or_value(obj.get("ModifierName")) {
                            if scanned_gmods.insert(mval.to_string()) {
                                if let Some(gmod) = self.global_modifiers.get(mval) {
                                    self.collect_refs_in_value(
                                        gmod,
                                        loaded,
                                        queue,
                                        scanned_gtpls,
                                        scanned_gmods,
                                        has_avatar_change,
                                        avatar_change_ids,
                                    );
                                }
                            }
                        }
                    }
                    "RPG.GameCore.AttachAvatarChange" => {
                        *has_avatar_change = true;
                        if let Some(nid) = obj.get("NewAvatarID") {
                            if let Some(iv) = extract_fixed_i64(nid) {
                                if iv > 0 {
                                    avatar_change_ids.insert(iv);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                for v in obj.values() {
                    if v.is_object() || v.is_array() {
                        self.collect_refs_in_value(
                            v,
                            loaded,
                            queue,
                            scanned_gtpls,
                            scanned_gmods,
                            has_avatar_change,
                            avatar_change_ids,
                        );
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    if item.is_object() || item.is_array() {
                        self.collect_refs_in_value(
                            item,
                            loaded,
                            queue,
                            scanned_gtpls,
                            scanned_gmods,
                            has_avatar_change,
                            avatar_change_ids,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

#[inline]
fn extract_str_or_value(v: Option<&Value>) -> Option<&str> {
    let v = v?;
    if let Some(s) = v.as_str() {
        return (!s.is_empty()).then_some(s);
    }
    if let Some(s) = v.get("Value").and_then(Value::as_str) {
        return (!s.is_empty()).then_some(s);
    }
    None
}

#[inline]
fn extract_fixed_i64(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(n) = v.as_f64() {
        return Some(n.round() as i64);
    }
    if let Some(fv) = v.get("FixedValue") {
        if let Some(n) = fv.as_f64() {
            return Some(n.round() as i64);
        }
        if let Some(n) = fv.get("Value").and_then(Value::as_f64) {
            return Some(n.round() as i64);
        }
    }
    None
}

fn scan_ability_files(data_root: &Path) -> io::Result<(Vec<(String, PathBuf)>, u64)> {
    let subdirs = [
        "ConfigAbility",
        "ConfigGlobalModifier",
        "ConfigGlobalTaskListTemplate",
    ];
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut max_mtime_ns: u64 = 0;

    for sub in subdirs {
        let base = data_root.join("Config").join(sub);
        if !base.is_dir() {
            continue;
        }
        let mut stack = vec![base];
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
                        if let Ok(meta) = entry.metadata() {
                            if let Ok(mtime) = meta.modified() {
                                if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                                    let ns = dur.as_nanos() as u64;
                                    if ns > max_mtime_ns {
                                        max_mtime_ns = ns;
                                    }
                                }
                            }
                        }
                        let rel = path
                            .strip_prefix(data_root)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        files.push((rel, path));
                    }
                }
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((files, max_mtime_ns))
}

fn fnv1a_64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn default_cache_path(data_root: &Path) -> Option<PathBuf> {
    let abs = fs::canonicalize(data_root).unwrap_or_else(|_| data_root.to_path_buf());
    let abs_str = abs.to_string_lossy().replace('\\', "/");
    // Place under <repo_root>/.cache when data_root is .../data/TurnBasedGameData
    let cache_dir = if abs.file_name().and_then(|s| s.to_str()) == Some("TurnBasedGameData") {
        abs.parent()
            .and_then(|p| p.parent())
            .map(|p| p.join(".cache"))
            .unwrap_or_else(|| abs.join(".cache"))
    } else {
        abs.join(".cache")
    };
    let h = fnv1a_64(&abs_str);
    Some(cache_dir.join(format!("rust_ability_index_v{CACHE_VERSION}_{h:016x}.bin")))
}

fn write_str<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(bytes)
}

fn read_str<R: Read>(r: &mut R) -> io::Result<String> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn write_value_map<W: Write>(w: &mut W, map: &FxHashMap<String, Value>) -> io::Result<()> {
    w.write_all(&(map.len() as u32).to_le_bytes())?;
    for (k, v) in map {
        write_str(w, k)?;
        let json_bytes = serde_json::to_vec(v)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        w.write_all(&(json_bytes.len() as u32).to_le_bytes())?;
        w.write_all(&json_bytes)?;
    }
    Ok(())
}

fn read_value_map<R: Read>(r: &mut R) -> io::Result<FxHashMap<String, Value>> {
    let mut cnt_buf = [0u8; 4];
    r.read_exact(&mut cnt_buf)?;
    let cnt = u32::from_le_bytes(cnt_buf) as usize;
    let mut map = FxHashMap::with_capacity_and_hasher(cnt, Default::default());
    for _ in 0..cnt {
        let k = read_str(r)?;
        r.read_exact(&mut cnt_buf)?;
        let vlen = u32::from_le_bytes(cnt_buf) as usize;
        let mut vbuf = vec![0u8; vlen];
        r.read_exact(&mut vbuf)?;
        let v: Value = serde_json::from_slice(&vbuf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        map.insert(k, v);
    }
    Ok(map)
}

fn write_index_payload<W: Write>(
    w: &mut W,
    abs_root: &str,
    file_count: u64,
    max_mtime_ns: u64,
    idx: &AbilityIndex,
) -> io::Result<()> {
    w.write_all(CACHE_MAGIC)?;
    w.write_all(&CACHE_VERSION.to_le_bytes())?;
    write_str(w, abs_root)?;
    w.write_all(&file_count.to_le_bytes())?;
    w.write_all(&max_mtime_ns.to_le_bytes())?;

    write_value_map(w, &idx.abilities)?;
    write_value_map(w, &idx.global_modifiers)?;
    write_value_map(w, &idx.global_target_aliases)?;

    w.write_all(&(idx.global_templates.len() as u32).to_le_bytes())?;
    for (k, tasks) in &idx.global_templates {
        write_str(w, k)?;
        let json_bytes = serde_json::to_vec(tasks)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        w.write_all(&(json_bytes.len() as u32).to_le_bytes())?;
        w.write_all(&json_bytes)?;
    }

    w.write_all(&(idx.ability_modifier_sources.len() as u32).to_le_bytes())?;
    for (k, (ab, rel)) in &idx.ability_modifier_sources {
        write_str(w, k)?;
        write_str(w, ab)?;
        write_str(w, rel)?;
    }

    w.write_all(&(idx.symbol_sources.len() as u32).to_le_bytes())?;
    for (k, rel) in &idx.symbol_sources {
        write_str(w, k)?;
        write_str(w, rel)?;
    }
    Ok(())
}

fn read_index_payload<R: Read>(
    r: &mut R,
    expected: Option<(&str, u64, u64)>,
) -> io::Result<AbilityIndex> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != CACHE_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
    }
    let mut u32_buf = [0u8; 4];
    r.read_exact(&mut u32_buf)?;
    if u32::from_le_bytes(u32_buf) != CACHE_VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad version"));
    }
    let root = read_str(r)?;
    let mut u64_buf = [0u8; 8];
    r.read_exact(&mut u64_buf)?;
    let count = u64::from_le_bytes(u64_buf);
    r.read_exact(&mut u64_buf)?;
    let mtime = u64::from_le_bytes(u64_buf);
    if let Some((expected_root, expected_count, expected_mtime)) = expected {
        if root != expected_root {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "root mismatch"));
        }
        if count != expected_count {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "count mismatch"));
        }
        if mtime != expected_mtime {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "mtime mismatch"));
        }
    }

    let abilities = read_value_map(r)?;
    let global_modifiers = read_value_map(r)?;
    let global_target_aliases = read_value_map(r)?;

    r.read_exact(&mut u32_buf)?;
    let tpl_cnt = u32::from_le_bytes(u32_buf) as usize;
    let mut global_templates = FxHashMap::with_capacity_and_hasher(tpl_cnt, Default::default());
    for _ in 0..tpl_cnt {
        let k = read_str(r)?;
        r.read_exact(&mut u32_buf)?;
        let vlen = u32::from_le_bytes(u32_buf) as usize;
        let mut vbuf = vec![0u8; vlen];
        r.read_exact(&mut vbuf)?;
        let tasks: Vec<Value> = serde_json::from_slice(&vbuf)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        global_templates.insert(k, tasks);
    }

    r.read_exact(&mut u32_buf)?;
    let am_cnt = u32::from_le_bytes(u32_buf) as usize;
    let mut ability_modifier_sources =
        FxHashMap::with_capacity_and_hasher(am_cnt, Default::default());
    for _ in 0..am_cnt {
        let k = read_str(r)?;
        let ab = read_str(r)?;
        let rel = read_str(r)?;
        ability_modifier_sources.insert(k, (ab, rel));
    }

    r.read_exact(&mut u32_buf)?;
    let sym_cnt = u32::from_le_bytes(u32_buf) as usize;
    let mut symbol_sources = FxHashMap::with_capacity_and_hasher(sym_cnt, Default::default());
    for _ in 0..sym_cnt {
        let k = read_str(r)?;
        let rel = read_str(r)?;
        symbol_sources.insert(k, rel);
    }

    Ok(AbilityIndex {
        abilities,
        global_modifiers,
        global_target_aliases,
        global_templates,
        ability_modifier_sources,
        symbol_sources,
        files_scanned: 0,
        loaded_from_cache: true,
    })
}

fn write_binary_cache_atomic(
    cache_path: &Path,
    abs_root: &str,
    file_count: u64,
    max_mtime_ns: u64,
    idx: &AbilityIndex,
) -> io::Result<()> {
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let pid = std::process::id();
    #[cfg(target_arch = "wasm32")]
    let pid = 0u32;
    let tmp_path = cache_path.with_extension(format!("tmp.{pid}"));
    {
        let file = File::create(&tmp_path)?;
        let mut w = BufWriter::with_capacity(256 * 1024, file);
        write_index_payload(&mut w, abs_root, file_count, max_mtime_ns, idx)?;
        w.flush()?;
    }
    fs::rename(&tmp_path, cache_path)?;
    Ok(())
}

fn read_binary_cache(
    cache_path: &Path,
    expected_root: &str,
    expected_count: u64,
    expected_mtime: u64,
) -> io::Result<AbilityIndex> {
    let file = File::open(cache_path)?;
    let mut r = BufReader::with_capacity(256 * 1024, file);
    read_index_payload(&mut r, Some((expected_root, expected_count, expected_mtime)))
}
