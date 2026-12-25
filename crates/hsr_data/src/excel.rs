//! Official `ExcelOutput/*.json` & GlobalConfig loaders and helpers.

use crate::store::{normalize_rel_path, DataSource, MemoryDataStore};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

static GLOBAL_EXCEL_ROWS: OnceLock<RwLock<FxHashMap<PathBuf, Arc<[Value]>>>> = OnceLock::new();
static GLOBAL_REL_JSON: OnceLock<RwLock<FxHashMap<PathBuf, Arc<Value>>>> = OnceLock::new();

/// Exact `.NET` 32-bit interleaved 5381 string hash (matches `hsr_kernel::expr::dotnet_hash`).
#[inline]
pub fn dotnet_hash(s: &str) -> i32 {
    let mut h1: u32 = 5381;
    let mut h2: u32 = 5381;
    let mut iter = s.chars();
    while let Some(c1) = iter.next() {
        h1 = (h1.wrapping_shl(5).wrapping_add(h1)) ^ (c1 as u32);
        if let Some(c2) = iter.next() {
            h2 = (h2.wrapping_shl(5).wrapping_add(h2)) ^ (c2 as u32);
        }
    }
    h1.wrapping_add(h2.wrapping_mul(1566083941)) as i32
}

/// Extract an `f64` from either a raw JSON number or official `{"Value": <num>}` wrapper.
#[inline]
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
#[inline]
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
    arr.iter()
        .map(|item| unwrap_excel_f64(Some(item), 0.0))
        .collect()
}

/// Recover exact rational product when `modify_ratio` is a 6-digit truncated fraction
/// (matches `stage_data_loader.py::_snap_rational_base`).
pub fn snap_rational_base(base_value: f64, modify_ratio: f64) -> f64 {
    if (modify_ratio - 1.0).abs() < 1e-12 {
        return base_value;
    }
    // Find best rational num/den with den <= 64 within 1e-6
    let mut best_num = 0i64;
    let mut best_den = 1i64;
    let mut best_err = f64::INFINITY;
    for den in 1..=64i64 {
        let num = (modify_ratio * den as f64).round() as i64;
        let err = ((num as f64 / den as f64) - modify_ratio).abs();
        if err < best_err {
            best_err = err;
            best_num = num;
            best_den = den;
        }
    }
    if best_err <= 1e-6 {
        let scaled = base_value * best_num as f64;
        let rounded = scaled.round();
        if (scaled - rounded).abs() < 1e-9 && (rounded as i64) % best_den == 0 {
            return ((rounded as i64) / best_den) as f64;
        }
    }
    base_value * modify_ratio
}

#[inline]
pub fn normalize_element(raw: &str) -> &'static str {
    match raw {
        "Physical" => "Physical",
        "Fire" => "Fire",
        "Ice" => "Ice",
        "Thunder" | "Lightning" => "Lightning",
        "Wind" => "Wind",
        "Quantum" => "Quantum",
        "Imaginary" => "Imaginary",
        _ => "",
    }
}

#[inline]
pub fn normalize_path(raw: &str) -> &'static str {
    match raw {
        "Warrior" => "Destruction",
        "Rogue" => "Hunt",
        "Mage" => "Erudition",
        "Shaman" => "Harmony",
        "Warlock" => "Nihility",
        "Knight" => "Preservation",
        "Priest" => "Abundance",
        "Memory" => "Remembrance",
        "Elation" => "Elation",
        _ => "Destruction",
    }
}

#[inline]
pub fn element_cn(raw: &str) -> &'static str {
    match raw {
        "Physical" => "物理",
        "Fire" => "火",
        "Ice" => "冰",
        "Thunder" | "Lightning" => "雷",
        "Wind" => "风",
        "Quantum" => "量子",
        "Imaginary" => "虚数",
        _ => "无",
    }
}

#[inline]
pub fn path_cn(raw: &str) -> &'static str {
    match raw {
        "Warrior" | "Destruction" => "毁灭",
        "Rogue" | "Hunt" => "巡猎",
        "Mage" | "Erudition" => "智识",
        "Shaman" | "Harmony" => "同谐",
        "Warlock" | "Nihility" => "虚无",
        "Knight" | "Preservation" => "存护",
        "Priest" | "Abundance" => "丰饶",
        "Memory" | "Remembrance" => "记忆",
        "Elation" => "欢愉",
        _ => "未知",
    }
}

#[derive(Debug, Default)]
pub struct CommonSkillDef {
    pub skill_id: i64,
    pub skill_name: String,
    pub skill_type: String,
    pub entry_ability: String,
    pub ability_list: Vec<String>,
    pub target_type: String,
    pub usable_conditions: Vec<Value>,
}

/// Cached ExcelOutput & GlobalConfig tables under `TurnBasedGameData`.
#[derive(Debug)]
pub struct ExcelTables {
    source: DataSource,
    raw_excel_cache: FxHashMap<String, Arc<[Value]>>,
    json_cache: FxHashMap<String, Arc<Value>>,

    pub avatars: Option<FxHashMap<i64, Value>>,
    pub enhanced_avatars: Option<FxHashMap<i64, Value>>,
    pub avatar_promotions: Option<FxHashMap<(i64, i64), Value>>,
    pub avatar_skills: Option<FxHashMap<(i64, i64), Value>>,
    pub avatar_skill_max_lv: Option<FxHashMap<i64, i64>>,
    pub avatar_trees: Option<FxHashMap<(i64, i64), FxHashMap<String, Vec<Value>>>>,
    pub avatar_tree_points: Option<FxHashMap<(i64, i64), FxHashMap<i64, Value>>>,
    pub ranks: Option<FxHashMap<i64, Value>>,
    pub ex_ranks: Option<FxHashMap<i64, Vec<Value>>>,
    pub servants: Option<FxHashMap<i64, Value>>,
    pub servant_skills: Option<FxHashMap<(i64, i64), Value>>,
    pub servant_skill_max_lv: Option<FxHashMap<i64, i64>>,
    pub equipments: Option<FxHashMap<i64, Value>>,
    pub equipment_promotions: Option<FxHashMap<(i64, i64), Value>>,
    pub equipment_skills: Option<FxHashMap<(i64, i64), Value>>,
    pub relic_skills: Option<FxHashMap<(i64, i64), Value>>,

    pub status_type_by_mod: Option<FxHashMap<String, String>>,
    pub can_dispel_by_mod: Option<FxHashMap<String, bool>>,
    pub elation_level_dmg: Option<FxHashMap<i64, f64>>,
    pub elation_skill_priority: Option<FxHashMap<i64, i64>>,
    pub break_base_dmg: Option<FxHashMap<u32, f64>>,
    pub character_id_groups: Option<FxHashMap<String, Vec<i64>>>,
    pub common_skill_pools: Option<FxHashMap<String, Vec<CommonSkillDef>>>,

    pub stages: Option<FxHashMap<i64, Value>>,
    pub monsters: Option<FxHashMap<i64, Value>>,
    pub monster_templates: Option<FxHashMap<i64, Value>>,
    pub monster_skills: Option<FxHashMap<i64, Value>>,
    pub hard_level_groups: Option<FxHashMap<(i64, i64), Value>>,
    pub elite_groups: Option<FxHashMap<i64, Value>>,
    pub infinite_elite_groups: Option<FxHashMap<i64, Value>>,
    pub battle_events: Option<FxHashMap<i64, Value>>,
    pub battle_event_data: Option<FxHashMap<i64, Value>>,
    pub infinite_groups: Option<FxHashMap<i64, Value>>,
    pub infinite_waves: Option<FxHashMap<i64, Value>>,
    pub infinite_monster_groups: Option<FxHashMap<i64, Value>>,
    pub maze_buffs: Option<FxHashMap<i64, Value>>,
    pub avatar_maze_buffs: Option<FxHashMap<i64, Value>>,
    pub challenge_mode_by_stage: Option<FxHashMap<i64, String>>,
}

impl ExcelTables {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_source(DataSource::FileSystem(root.into()))
    }

    pub fn from_memory(store: MemoryDataStore) -> Self {
        Self::with_source(DataSource::Memory(store))
    }

    pub fn with_source(source: DataSource) -> Self {
        Self {
            source,
            raw_excel_cache: FxHashMap::default(),
            json_cache: FxHashMap::default(),
            avatars: None,
            enhanced_avatars: None,
            avatar_promotions: None,
            avatar_skills: None,
            avatar_skill_max_lv: None,
            avatar_trees: None,
            avatar_tree_points: None,
            ranks: None,
            ex_ranks: None,
            servants: None,
            servant_skills: None,
            servant_skill_max_lv: None,
            equipments: None,
            equipment_promotions: None,
            equipment_skills: None,
            relic_skills: None,
            status_type_by_mod: None,
            can_dispel_by_mod: None,
            elation_level_dmg: None,
            elation_skill_priority: None,
            break_base_dmg: None,
            character_id_groups: None,
            common_skill_pools: None,
            stages: None,
            monsters: None,
            monster_templates: None,
            monster_skills: None,
            hard_level_groups: None,
            elite_groups: None,
            infinite_elite_groups: None,
            battle_events: None,
            battle_event_data: None,
            infinite_groups: None,
            infinite_waves: None,
            infinite_monster_groups: None,
            maze_buffs: None,
            avatar_maze_buffs: None,
            challenge_mode_by_stage: None,
        }
    }

    pub fn root(&self) -> &Path {
        match &self.source {
            DataSource::FileSystem(root) => root.as_path(),
            DataSource::Memory(_) => Path::new(""),
        }
    }

    #[inline]
    pub fn is_memory(&self) -> bool {
        self.source.is_memory()
    }

    pub fn memory_store(&self) -> Option<&MemoryDataStore> {
        match &self.source {
            DataSource::Memory(store) => Some(store),
            DataSource::FileSystem(_) => None,
        }
    }

    pub fn memory_store_mut(&mut self) -> Option<&mut MemoryDataStore> {
        match &mut self.source {
            DataSource::Memory(store) => Some(store),
            DataSource::FileSystem(_) => None,
        }
    }

    /// Clear all lazily-indexed table caches (call after merging new web chunks into memory).
    pub fn invalidate_caches(&mut self) {
        self.raw_excel_cache.clear();
        self.json_cache.clear();
        self.avatars = None;
        self.enhanced_avatars = None;
        self.avatar_promotions = None;
        self.avatar_skills = None;
        self.avatar_skill_max_lv = None;
        self.avatar_trees = None;
        self.avatar_tree_points = None;
        self.ranks = None;
        self.servants = None;
        self.servant_skills = None;
        self.servant_skill_max_lv = None;
        self.equipments = None;
        self.equipment_promotions = None;
        self.equipment_skills = None;
        self.relic_skills = None;
        self.status_type_by_mod = None;
        self.can_dispel_by_mod = None;
        self.elation_level_dmg = None;
        self.elation_skill_priority = None;
        self.break_base_dmg = None;
        self.character_id_groups = None;
        self.common_skill_pools = None;
        self.stages = None;
        self.monsters = None;
        self.monster_templates = None;
        self.monster_skills = None;
        self.hard_level_groups = None;
        self.elite_groups = None;
        self.infinite_elite_groups = None;
        self.battle_events = None;
        self.battle_event_data = None;
        self.infinite_groups = None;
        self.infinite_waves = None;
        self.infinite_monster_groups = None;
        self.maze_buffs = None;
        self.avatar_maze_buffs = None;
        self.challenge_mode_by_stage = None;
    }

    /// Check whether a relative file path exists in the backing data source.
    pub fn has_rel_file(&self, rel_path: &str) -> bool {
        if rel_path.is_empty() {
            return false;
        }
        match &self.source {
            DataSource::FileSystem(root) => root.join(rel_path).is_file(),
            DataSource::Memory(store) => store.has_file(rel_path),
        }
    }

    pub fn read_excel_rows(&mut self, filename: &str) -> io::Result<&[Value]> {
        if !self.raw_excel_cache.contains_key(filename) {
            let rows = match &self.source {
                DataSource::Memory(store) => {
                    let vec = store.get_excel_rows(filename).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::NotFound,
                            format!("ExcelOutput/{filename} not found in memory store"),
                        )
                    })?;
                    Arc::from(vec)
                }
                DataSource::FileSystem(root) => {
                    let path = root.join("ExcelOutput").join(filename);
                    let cache =
                        GLOBAL_EXCEL_ROWS.get_or_init(|| RwLock::new(FxHashMap::default()));
                    let cached = cache.read().ok().and_then(|m| m.get(&path).cloned());
                    if let Some(r) = cached {
                        r
                    } else {
                        let raw = fs::read_to_string(&path)?;
                        let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
                            io::Error::new(io::ErrorKind::InvalidData, format!("{filename}: {e}"))
                        })?;
                        let vec = match parsed {
                            Value::Array(arr) => arr,
                            Value::Object(map) => map.into_values().collect(),
                            _ => Vec::new(),
                        };
                        let arc: Arc<[Value]> = Arc::from(vec);
                        if let Ok(mut w) = cache.write() {
                            w.insert(path, Arc::clone(&arc));
                        }
                        arc
                    }
                }
            };
            self.raw_excel_cache.insert(filename.to_string(), rows);
        }
        Ok(self
            .raw_excel_cache
            .get(filename)
            .map(Arc::as_ref)
            .unwrap_or(&[]))
    }

    pub fn try_read_excel_rows(&mut self, filename: &str) -> &[Value] {
        if !self.raw_excel_cache.contains_key(filename) {
            let rows = match &self.source {
                DataSource::Memory(store) => match store.get_excel_rows(filename) {
                    Some(vec) => Arc::from(vec),
                    None => Arc::from([]),
                },
                DataSource::FileSystem(root) => {
                    let path = root.join("ExcelOutput").join(filename);
                    let cache =
                        GLOBAL_EXCEL_ROWS.get_or_init(|| RwLock::new(FxHashMap::default()));
                    let cached = cache.read().ok().and_then(|m| m.get(&path).cloned());
                    if let Some(r) = cached {
                        r
                    } else if !path.is_file() {
                        let arc: Arc<[Value]> = Arc::from([]);
                        if let Ok(mut w) = cache.write() {
                            w.insert(path, Arc::clone(&arc));
                        }
                        arc
                    } else if let Ok(raw) = fs::read_to_string(&path) {
                        let vec = match serde_json::from_str::<Value>(&raw) {
                            Ok(Value::Array(arr)) => arr,
                            Ok(Value::Object(map)) => map.into_values().collect(),
                            _ => Vec::new(),
                        };
                        let arc: Arc<[Value]> = Arc::from(vec);
                        if let Ok(mut w) = cache.write() {
                            w.insert(path, Arc::clone(&arc));
                        }
                        arc
                    } else {
                        Arc::from([])
                    }
                }
            };
            self.raw_excel_cache.insert(filename.to_string(), rows);
        }
        self.raw_excel_cache
            .get(filename)
            .map(Arc::as_ref)
            .unwrap_or(&[])
    }

    pub fn read_rel_json(&mut self, rel_path: &str) -> io::Result<&Value> {
        let key = normalize_rel_path(rel_path);
        if !self.json_cache.contains_key(&key) {
            let val = match &self.source {
                DataSource::Memory(store) => store.get_file(&key).cloned().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("{key} not found in memory store"),
                    )
                })?,
                DataSource::FileSystem(root) => {
                    let path = root.join(&key);
                    let cache = GLOBAL_REL_JSON.get_or_init(|| RwLock::new(FxHashMap::default()));
                    let cached = cache.read().ok().and_then(|m| m.get(&path).cloned());
                    if let Some(v) = cached {
                        v
                    } else {
                        let raw = fs::read_to_string(&path)?;
                        let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
                            io::Error::new(io::ErrorKind::InvalidData, format!("{key}: {e}"))
                        })?;
                        let arc = Arc::new(parsed);
                        if let Ok(mut w) = cache.write() {
                            w.insert(path, Arc::clone(&arc));
                        }
                        arc
                    }
                }
            };
            self.json_cache.insert(key.clone(), val);
        }
        Ok(self.json_cache.get(&key).unwrap().as_ref())
    }

    pub fn ensure_avatars(&mut self) -> io::Result<()> {
        if self.avatars.is_some() {
            return Ok(());
        }
        let rows = self.read_excel_rows("AvatarConfig.json")?.to_vec();
        let mut map = FxHashMap::default();
        for r in rows {
            let id = unwrap_excel_i64(r.get("AvatarID"), 0);
            if id > 0 {
                map.insert(id, r);
            }
        }
        for r in self.try_read_excel_rows("AvatarConfigLD.json").to_vec() {
            let id = unwrap_excel_i64(r.get("AvatarID"), 0);
            if id > 0 {
                map.entry(id).or_insert(r);
            }
        }
        self.avatars = Some(map);
        Ok(())
    }

    pub fn ensure_enhanced_avatars(&mut self) {
        if self.enhanced_avatars.is_some() {
            return;
        }
        let rows = self.try_read_excel_rows("AvatarConfigEnhanced.json").to_vec();
        let mut map = FxHashMap::default();
        for r in rows {
            let id = unwrap_excel_i64(r.get("AvatarID"), 0);
            if id > 0 {
                map.insert(id, r);
            }
        }
        self.enhanced_avatars = Some(map);
    }

    pub fn get_avatar_config(&mut self, avatar_id: i64, enhanced: bool) -> io::Result<Option<Value>> {
        self.ensure_avatars()?;
        let base = self.avatars.as_ref().and_then(|m| m.get(&avatar_id)).cloned();
        let Some(mut row) = base else {
            return Ok(None);
        };
        if enhanced {
            self.ensure_enhanced_avatars();
            if let Some(enh) = self
                .enhanced_avatars
                .as_ref()
                .and_then(|m| m.get(&avatar_id))
            {
                if let (Some(base_obj), Some(enh_obj)) = (row.as_object_mut(), enh.as_object()) {
                    for (k, v) in enh_obj {
                        base_obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        Ok(Some(row))
    }

    pub fn ensure_avatar_promotions(&mut self) -> io::Result<()> {
        if self.avatar_promotions.is_some() {
            return Ok(());
        }
        let rows = self.read_excel_rows("AvatarPromotionConfig.json")?.to_vec();
        let mut map = FxHashMap::default();
        for r in rows {
            let aid = unwrap_excel_i64(r.get("AvatarID"), 0);
            let promo = unwrap_excel_i64(r.get("Promotion"), 0);
            if aid > 0 {
                map.insert((aid, promo), r);
            }
        }
        for r in self.try_read_excel_rows("AvatarPromotionConfigLD.json").to_vec() {
            let aid = unwrap_excel_i64(r.get("AvatarID"), 0);
            let promo = unwrap_excel_i64(r.get("Promotion"), 0);
            if aid > 0 {
                map.entry((aid, promo)).or_insert(r);
            }
        }
        self.avatar_promotions = Some(map);
        Ok(())
    }

    pub fn ensure_avatar_skills(&mut self) -> io::Result<()> {
        if self.avatar_skills.is_some() {
            return Ok(());
        }
        let mut rows = self.read_excel_rows("AvatarSkillConfig.json")?.to_vec();
        rows.extend(self.try_read_excel_rows("AvatarSkillConfigLD.json").to_vec());
        let mut map = FxHashMap::default();
        let mut max_lv = FxHashMap::default();
        for r in rows {
            let sid = unwrap_excel_i64(r.get("SkillID"), 0);
            let lv = unwrap_excel_i64(r.get("Level"), 1);
            let mlv = unwrap_excel_i64(r.get("MaxLevel"), lv);
            if sid > 0 {
                let prev = max_lv.get(&sid).copied().unwrap_or(1);
                max_lv.insert(sid, prev.max(mlv));
                map.insert((sid, lv), r);
            }
        }
        self.avatar_skills = Some(map);
        self.avatar_skill_max_lv = Some(max_lv);
        Ok(())
    }

    pub fn ensure_avatar_trees(&mut self) -> io::Result<()> {
        if self.avatar_trees.is_some() {
            return Ok(());
        }
        let mut rows = self.read_excel_rows("AvatarSkillTreeConfig.json")?.to_vec();
        rows.extend(self.try_read_excel_rows("AvatarSkillTreeConfigLD.json").to_vec());
        let mut by_key: FxHashMap<(i64, i64), FxHashMap<String, Vec<Value>>> = FxHashMap::default();
        let mut by_pid: FxHashMap<(i64, i64), FxHashMap<i64, Value>> = FxHashMap::default();
        for r in rows {
            let aid = unwrap_excel_i64(r.get("AvatarID"), 0);
            let enh_id = unwrap_excel_i64(r.get("EnhancedID"), 0);
            let lv = unwrap_excel_i64(r.get("Level"), 1);
            let pid = unwrap_excel_i64(r.get("PointID"), 0);
            if lv == 1 && pid > 0 {
                by_pid
                    .entry((aid, enh_id))
                    .or_default()
                    .entry(pid)
                    .or_insert_with(|| r.clone());
            }
            let tk = r
                .get("PointTriggerKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !tk.is_empty() {
                by_key
                    .entry((aid, enh_id))
                    .or_default()
                    .entry(tk.to_string())
                    .or_default()
                    .push(r);
            }
        }
        for map in by_key.values_mut() {
            for lst in map.values_mut() {
                lst.sort_by_key(|x| unwrap_excel_i64(x.get("Level"), 1));
            }
        }
        self.avatar_trees = Some(by_key);
        self.avatar_tree_points = Some(by_pid);
        Ok(())
    }

    pub fn ensure_ranks(&mut self) -> io::Result<()> {
        if self.ranks.is_some() {
            return Ok(());
        }
        let mut map = FxHashMap::default();
        for r in self.read_excel_rows("AvatarRankConfig.json")?.to_vec() {
            let rid = unwrap_excel_i64(r.get("RankID"), 0);
            if rid > 0 {
                map.insert(rid, r);
            }
        }
        for r in self.try_read_excel_rows("AvatarRankConfigLD.json").to_vec() {
            let rid = unwrap_excel_i64(r.get("RankID"), 0);
            if rid > 0 {
                map.entry(rid).or_insert(r);
            }
        }
        self.ranks = Some(map);
        Ok(())
    }

    pub fn ensure_ex_ranks(&mut self) -> io::Result<()> {
        if self.ex_ranks.is_some() {
            return Ok(());
        }
        let mut map: FxHashMap<i64, Vec<Value>> = FxHashMap::default();
        for r in self.try_read_excel_rows("AvatarExRankConfig.json").to_vec() {
            let aid = unwrap_excel_i64(r.get("ACCJKGEKHKP"), 0);
            if aid > 0 {
                map.entry(aid).or_default().push(r);
            }
        }
        for rows in map.values_mut() {
            rows.sort_by_key(|r| unwrap_excel_i64(r.get("PHFMCACHFIJ"), 0));
        }
        self.ex_ranks = Some(map);
        Ok(())
    }

    pub fn ensure_servants(&mut self) -> io::Result<()> {
        if self.servants.is_some() {
            return Ok(());
        }
        let rows = self.try_read_excel_rows("AvatarServantConfig.json").to_vec();
        let mut map = FxHashMap::default();
        for r in rows {
            let sid = unwrap_excel_i64(r.get("ServantID"), 0);
            if sid > 0 {
                map.insert(sid, r);
            }
        }
        self.servants = Some(map);
        Ok(())
    }

    pub fn ensure_servant_skills(&mut self) -> io::Result<()> {
        if self.servant_skills.is_some() {
            return Ok(());
        }
        let rows = self
            .try_read_excel_rows("AvatarServantSkillConfig.json")
            .to_vec();
        let mut map = FxHashMap::default();
        let mut max_lv = FxHashMap::default();
        for r in rows {
            let sid = unwrap_excel_i64(r.get("SkillID"), 0);
            let lv = unwrap_excel_i64(r.get("Level"), 1);
            let mlv = unwrap_excel_i64(r.get("MaxLevel"), lv);
            if sid > 0 {
                let prev = max_lv.get(&sid).copied().unwrap_or(1);
                max_lv.insert(sid, prev.max(mlv));
                map.insert((sid, lv), r);
            }
        }
        self.servant_skills = Some(map);
        self.servant_skill_max_lv = Some(max_lv);
        Ok(())
    }

    pub fn ensure_equipments(&mut self) -> io::Result<()> {
        if self.equipments.is_some() {
            return Ok(());
        }
        let mut eq = FxHashMap::default();
        for r in self.read_excel_rows("EquipmentConfig.json")?.to_vec() {
            let eid = unwrap_excel_i64(r.get("EquipmentID"), 0);
            if eid > 0 {
                eq.insert(eid, r);
            }
        }
        let mut ep = FxHashMap::default();
        for r in self.try_read_excel_rows("EquipmentPromotionConfig.json").to_vec() {
            let eid = unwrap_excel_i64(r.get("EquipmentID"), 0);
            let p = unwrap_excel_i64(r.get("Promotion"), 0);
            if eid > 0 {
                ep.insert((eid, p), r);
            }
        }
        let mut es = FxHashMap::default();
        for r in self.read_excel_rows("EquipmentSkillConfig.json")?.to_vec() {
            let sid = unwrap_excel_i64(r.get("SkillID"), 0);
            let lv = unwrap_excel_i64(r.get("Level"), 1);
            if sid > 0 {
                es.insert((sid, lv), r);
            }
        }
        self.equipments = Some(eq);
        self.equipment_promotions = Some(ep);
        self.equipment_skills = Some(es);
        Ok(())
    }

    pub fn ensure_relics(&mut self) -> io::Result<()> {
        if self.relic_skills.is_some() {
            return Ok(());
        }
        let mut rs = FxHashMap::default();
        for r in self.read_excel_rows("RelicSetSkillConfig.json")?.to_vec() {
            let sid = unwrap_excel_i64(r.get("SetID"), 0);
            let req = unwrap_excel_i64(r.get("RequireNum"), 0);
            if sid > 0 && req > 0 {
                rs.insert((sid, req), r);
            }
        }
        self.relic_skills = Some(rs);
        Ok(())
    }

    pub fn ensure_status_config_tables(&mut self) {
        if self.status_type_by_mod.is_some() {
            return;
        }
        let mut st_map = FxHashMap::default();
        let mut dispel_map = FxHashMap::default();
        for fn_name in [
            "AvatarStatusConfig.json",
            "MonsterStatusConfig.json",
            "StatusConfig.json",
            "StatusConfigLD.json",
        ] {
            let rows = self.try_read_excel_rows(fn_name).to_vec();
            for row in rows {
                let mn = row
                    .get("ModifierName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if mn.is_empty() {
                    continue;
                }
                if let Some(st) = row.get("StatusType").and_then(Value::as_str) {
                    if !st.is_empty() {
                        st_map.entry(mn.to_string()).or_insert_with(|| st.to_string());
                    }
                }
                dispel_map
                    .entry(mn.to_string())
                    .or_insert_with(|| row.get("CanDispel").and_then(Value::as_bool).unwrap_or(false));
            }
        }
        self.status_type_by_mod = Some(st_map);
        self.can_dispel_by_mod = Some(dispel_map);
    }

    pub fn ensure_elation_tables(&mut self) {
        if self.elation_level_dmg.is_none() {
            let mut tbl = FxHashMap::default();
            for row in self.try_read_excel_rows("ElationBasicLevelDamage.json").to_vec() {
                let lv = unwrap_excel_i64(row.get("Level"), 0);
                if lv > 0 {
                    let val = unwrap_excel_f64(row.get("ElationBasicLevelDamage"), 0.0);
                    tbl.insert(lv, val);
                }
            }
            self.elation_level_dmg = Some(tbl);
        }
        if self.elation_skill_priority.is_none() {
            let mut prio = FxHashMap::default();
            for row in self.try_read_excel_rows("ElationSkill.json").to_vec() {
                let sid = unwrap_excel_i64(row.get("ElationSkillID"), 0);
                if sid > 0 {
                    let pv = row
                        .get("PriorityValue")
                        .and_then(Value::as_i64)
                        .unwrap_or(9999);
                    prio.insert(sid, pv);
                }
            }
            self.elation_skill_priority = Some(prio);
        }
    }

    pub fn get_elation_skill_priority(&mut self, skill_id: i64) -> i64 {
        self.ensure_elation_tables();
        self.elation_skill_priority
            .as_ref()
            .and_then(|m| m.get(&skill_id).copied())
            .unwrap_or(9999)
    }

    pub fn load_break_base_damage_table(&mut self) -> io::Result<FxHashMap<u32, f64>> {
        if let Some(tbl) = &self.break_base_dmg {
            return Ok(tbl.clone());
        }
        let rows = self.read_excel_rows("AvatarBreakDamage.json")?.to_vec();
        let mut map = FxHashMap::default();
        for row in rows {
            let lv = unwrap_excel_i64(row.get("Level"), 0);
            if lv > 0 {
                map.insert(lv as u32, unwrap_excel_f64(row.get("BreakBaseDamage"), 0.0));
            }
        }
        self.break_base_dmg = Some(map.clone());
        Ok(map)
    }

    pub fn ensure_character_id_groups(&mut self) {
        if self.character_id_groups.is_some() {
            return;
        }
        let mut groups = FxHashMap::default();
        if let Ok(data) = self.read_rel_json("Config/GlobalConfig/GameCoreConstValue.json") {
            if let Some(arr) = data.get("CharacterIDGroups").and_then(Value::as_array) {
                for entry in arr {
                    if let Some(gname) = entry.get("Group").and_then(Value::as_str) {
                        let ids: Vec<i64> = entry
                            .get("IDList")
                            .and_then(Value::as_array)
                            .map(|l| l.iter().filter_map(Value::as_i64).collect())
                            .unwrap_or_default();
                        groups.insert(gname.to_string(), ids);
                    }
                }
            }
        }
        self.character_id_groups = Some(groups);
    }

    pub fn ensure_common_skill_pools(&mut self) {
        if self.common_skill_pools.is_some() {
            return;
        }
        let mut pools: FxHashMap<String, Vec<CommonSkillDef>> = FxHashMap::default();
        let mut docs: Vec<Value> = Vec::new();
        match &self.source {
            DataSource::Memory(store) => {
                for key in store.list_prefix("Config/ConfigCommonSkillPool") {
                    if key.ends_with(".json") && !key.ends_with(".layout.json") {
                        if let Some(v) = store.get_file(&key) {
                            docs.push((**v).clone());
                        }
                    }
                }
            }
            DataSource::FileSystem(root) => {
                let pool_dir = root.join("Config").join("ConfigCommonSkillPool");
                if pool_dir.is_dir() {
                    let mut paths = Vec::new();
                    let mut stack = vec![pool_dir];
                    while let Some(cur) = stack.pop() {
                        if let Ok(entries) = fs::read_dir(&cur) {
                            for entry in entries.flatten() {
                                let p = entry.path();
                                if p.is_dir() {
                                    stack.push(p);
                                } else if p.is_file() {
                                    if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                                        if n.ends_with(".json") && !n.ends_with(".layout.json") {
                                            paths.push(p);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    paths.sort();
                    for p in paths {
                        if let Ok(raw) = fs::read_to_string(&p) {
                            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                                docs.push(v);
                            }
                        }
                    }
                }
            }
        }
        for doc_val in docs {
            let Some(doc) = doc_val.as_object() else {
                continue;
            };
            let Some(Value::Array(plist)) = doc.get("PoolList") else {
                continue;
            };
                for item in plist {
                    let uname = item
                        .get("UniqueName")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if uname.is_empty() || pools.contains_key(uname) {
                        continue;
                    }
                    let mut defs = Vec::new();
                    if let Some(Value::Array(slist)) = item.get("SkillList") {
                        for sk in slist {
                            let cfg = sk.get("Config");
                            let sk_ab = sk.get("SkillAbility");
                            let sk_name = cfg
                                .and_then(|c| c.get("Name"))
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    sk_ab.and_then(|s| s.get("Skill")).and_then(Value::as_str)
                                })
                                .or_else(|| sk.get("Name").and_then(Value::as_str))
                                .unwrap_or("");
                            if sk_name.is_empty() {
                                continue;
                            }
                            let mut entry_ab = cfg
                                .and_then(|c| c.get("EntryAbility"))
                                .and_then(Value::as_str)
                                .or_else(|| sk.get("EntryAbility").and_then(Value::as_str))
                                .unwrap_or("")
                                .to_string();
                            let ab_list: Vec<String> = sk_ab
                                .and_then(|s| s.get("AbilityList"))
                                .and_then(Value::as_array)
                                .or_else(|| sk.get("AbilityList").and_then(Value::as_array))
                                .map(|a| {
                                    a.iter()
                                        .filter_map(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                        .map(|s| s.to_string())
                                        .collect()
                                })
                                .unwrap_or_default();
                            if entry_ab.is_empty() {
                                if let Some(first) = ab_list.first() {
                                    entry_ab = first.clone();
                                }
                            }
                            let target_type = cfg
                                .and_then(|c| c.get("TargetInfo"))
                                .or_else(|| sk.get("TargetInfo"))
                                .and_then(|t| t.get("TargetType"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let skill_type = cfg
                                .and_then(|c| c.get("SkillType"))
                                .and_then(Value::as_str)
                                .or_else(|| sk.get("SkillType").and_then(Value::as_str))
                                .unwrap_or("Ultra")
                                .to_string();
                            let usable = cfg
                                .and_then(|c| c.get("UsableConditions"))
                                .and_then(Value::as_array)
                                .or_else(|| sk.get("UsableConditions").and_then(Value::as_array))
                                .cloned()
                                .unwrap_or_default();
                            defs.push(CommonSkillDef {
                                skill_id: unwrap_excel_i64(sk.get("SkillID"), 0),
                                skill_name: sk_name.to_string(),
                                skill_type,
                                entry_ability: entry_ab,
                                ability_list: ab_list,
                                target_type,
                                usable_conditions: usable,
                            });
                        }
                    }
                    pools.insert(uname.to_string(), defs);
                }
        }
        self.common_skill_pools = Some(pools);
    }

    pub fn ensure_stage_tables(&mut self) -> io::Result<()> {
        if self.stages.is_none() {
            let mut m = FxHashMap::default();
            for r in self.read_excel_rows("StageConfig.json")?.to_vec() {
                let id = unwrap_excel_i64(r.get("StageID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.stages = Some(m);
        }
        if self.monsters.is_none() {
            let mut m = FxHashMap::default();
            for r in self.read_excel_rows("MonsterConfig.json")?.to_vec() {
                let id = unwrap_excel_i64(r.get("MonsterID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.monsters = Some(m);
        }
        if self.monster_templates.is_none() {
            let mut m = FxHashMap::default();
            for r in self.read_excel_rows("MonsterTemplateConfig.json")?.to_vec() {
                let id = unwrap_excel_i64(r.get("MonsterTemplateID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.monster_templates = Some(m);
        }
        if self.monster_skills.is_none() {
            let mut m = FxHashMap::default();
            for r in self.read_excel_rows("MonsterSkillConfig.json")?.to_vec() {
                let id = unwrap_excel_i64(r.get("SkillID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.monster_skills = Some(m);
        }
        if self.hard_level_groups.is_none() {
            let mut m = FxHashMap::default();
            for r in self.read_excel_rows("HardLevelGroup.json")?.to_vec() {
                let g = unwrap_excel_i64(r.get("HardLevelGroup"), 0);
                let lv = unwrap_excel_i64(r.get("Level"), 0);
                if g > 0 && lv > 0 {
                    m.insert((g, lv), r);
                }
            }
            self.hard_level_groups = Some(m);
        }
        if self.elite_groups.is_none() {
            let mut m = FxHashMap::default();
            for r in self.read_excel_rows("EliteGroup.json")?.to_vec() {
                let g = unwrap_excel_i64(r.get("EliteGroup"), 0);
                if g > 0 {
                    m.insert(g, r);
                }
            }
            self.elite_groups = Some(m);
        }
        if self.infinite_elite_groups.is_none() {
            let mut m = FxHashMap::default();
            for r in self.try_read_excel_rows("InfiniteEliteGroup.json").to_vec() {
                let g = unwrap_excel_i64(r.get("EliteGroup"), 0);
                if g > 0 {
                    m.insert(g, r);
                }
            }
            self.infinite_elite_groups = Some(m);
        }
        if self.battle_events.is_none() {
            let mut m = FxHashMap::default();
            for r in self.read_excel_rows("BattleEventConfig.json")?.to_vec() {
                let id = unwrap_excel_i64(r.get("BattleEventID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.battle_events = Some(m);
        }
        if self.battle_event_data.is_none() {
            let mut m = FxHashMap::default();
            for r in self.try_read_excel_rows("BattleEventData.json").to_vec() {
                let id = unwrap_excel_i64(r.get("BattleEventID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.battle_event_data = Some(m);
        }
        if self.infinite_groups.is_none() {
            let mut m = FxHashMap::default();
            for r in self.try_read_excel_rows("StageInfiniteGroup.json").to_vec() {
                let id = unwrap_excel_i64(r.get("WaveGroupID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.infinite_groups = Some(m);
        }
        if self.infinite_waves.is_none() {
            let mut m = FxHashMap::default();
            for r in self.try_read_excel_rows("StageInfiniteWaveConfig.json").to_vec() {
                let id = unwrap_excel_i64(r.get("InfiniteWaveID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.infinite_waves = Some(m);
        }
        if self.infinite_monster_groups.is_none() {
            let mut m = FxHashMap::default();
            for r in self
                .try_read_excel_rows("StageInfiniteMonsterGroup.json")
                .to_vec()
            {
                let id = unwrap_excel_i64(r.get("InfiniteMonsterGroupID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.infinite_monster_groups = Some(m);
        }
        if self.maze_buffs.is_none() {
            let mut m = FxHashMap::default();
            for r in self.try_read_excel_rows("MazeBuff.json").to_vec() {
                let id = unwrap_excel_i64(r.get("ID"), 0);
                if id > 0 {
                    m.insert(id, r);
                }
            }
            self.maze_buffs = Some(m);
        }
        if self.avatar_maze_buffs.is_none() {
            let mut m = FxHashMap::default();
            for fname in ["AvatarMazeBuff.json", "AvatarMazeBuffLD.json"] {
                for r in self.try_read_excel_rows(fname).to_vec() {
                    let id = unwrap_excel_i64(r.get("ID"), 0);
                    if id <= 0 {
                        continue;
                    }
                    let lv = unwrap_excel_i64(r.get("Lv"), 0);
                    if !m.contains_key(&id) || lv == 1 {
                        m.insert(id, r);
                    }
                }
            }
            self.avatar_maze_buffs = Some(m);
        }
        Ok(())
    }

    pub fn detect_challenge_mode(&mut self, stage_id: i64) -> String {
        if stage_id <= 0 {
            return "Other".to_string();
        }
        if self.challenge_mode_by_stage.is_none() {
            let specs: &[(&str, &[&str], &str)] = &[
                ("ChallengeMazeConfig.json", &["EventIDList1", "EventIDList2"], "MoC"),
                ("ChallengeMazeTierce.json", &["HFIAAGAKFMD"], "MoC"),
                ("ChallengeStoryMazeConfig.json", &["EventIDList1", "EventIDList2"], "PF"),
                ("ChallengeStoryMazeTierce.json", &["HFIAAGAKFMD"], "PF"),
                ("ChallengeBossMazeConfig.json", &["EventIDList1", "EventIDList2"], "AS"),
                ("ChallengeBossMazeTierce.json", &["HFIAAGAKFMD"], "AS"),
                ("ChallengePeakConfig.json", &["EventIDList"], "Peak"),
                ("ChallengePeakBossConfig.json", &["EventIDList", "HardEventIDList"], "Peak"),
            ];
            let mut mode_map = FxHashMap::default();
            for (fn_name, ev_keys, mode) in specs {
                let rows = self.try_read_excel_rows(fn_name).to_vec();
                for row in rows {
                    for ek in *ev_keys {
                        if let Some(Value::Array(arr)) = row.get(*ek) {
                            for raw_id in arr {
                                let val = unwrap_excel_i64(Some(raw_id), 0);
                                if val > 0 {
                                    mode_map.entry(val).or_insert_with(|| (*mode).to_string());
                                }
                            }
                        }
                    }
                }
            }
            self.challenge_mode_by_stage = Some(mode_map);
        }
        if let Some(m) = self
            .challenge_mode_by_stage
            .as_ref()
            .and_then(|map| map.get(&stage_id))
        {
            return m.clone();
        }
        let _ = self.ensure_stage_tables();
        if let Some(srow) = self.stages.as_ref().and_then(|m| m.get(&stage_id)) {
            if srow.get("StageType").and_then(Value::as_str) == Some("Challenge") {
                let has_inf = srow
                    .get("StageConfigData")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter().any(|e| {
                            e.get("BFLIFKBEOPJ").and_then(Value::as_str)
                                == Some("_StageInfiniteGroup")
                                && !e
                                    .get("MNDFOPKBHKP")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim()
                                    .is_empty()
                        })
                    })
                    .unwrap_or(false);
                if !has_inf {
                    return "MoC".to_string();
                }
            }
        }
        "Other".to_string()
    }

    /// Returns `{avatar_id -> set(enhanced-only SkillID)}` to detect enhanced avatars from V2 logs.
    pub fn get_enhanced_skill_ids(&mut self) -> io::Result<FxHashMap<i64, FxHashSet<i64>>> {
        self.ensure_avatars()?;
        self.ensure_enhanced_avatars();
        let mut out: FxHashMap<i64, FxHashSet<i64>> = FxHashMap::default();
        let avatars = self.avatars.as_ref().unwrap();
        let enhanced = self.enhanced_avatars.as_ref().unwrap();
        for (aid, enh_row) in enhanced {
            let base_sids: FxHashSet<i64> = avatars
                .get(aid)
                .and_then(|r| r.get("SkillList"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(|v| unwrap_excel_i64(Some(v), 0).into()).collect())
                .unwrap_or_default();
            let enh_sids: FxHashSet<i64> = enh_row
                .get("SkillList")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(|v| unwrap_excel_i64(Some(v), 0).into()).collect())
                .unwrap_or_default();
            let diff: FxHashSet<i64> = enh_sids.difference(&base_sids).copied().collect();
            if !diff.is_empty() {
                out.insert(*aid, diff);
            }
        }
        Ok(out)
    }

    pub fn get_rank_trigger_hashes(&mut self, rank: i64) -> io::Result<Vec<i32>> {
        self.ensure_ranks()?;
        let mut out = Vec::new();
        let mut seen = FxHashSet::default();
        for row in self.ranks.as_ref().unwrap().values() {
            if unwrap_excel_i64(row.get("Rank"), 0) == rank {
                if let Some(h) = row
                    .get("Trigger")
                    .and_then(|t| t.get("Hash"))
                    .and_then(Value::as_i64)
                {
                    let hi = h as i32;
                    if seen.insert(hi) {
                        out.push(hi);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Resolve a servant's localized display name from `AvatarServantConfig.json` + `TextMap/TextMapCHS.json`.
    /// Cached process-wide via `OnceLock` and streamed line-by-line to avoid loading the full 54MB TextMap into memory.
    pub fn get_servant_name(&self, servant_id: i64) -> String {
        if let DataSource::Memory(store) = &self.source {
            return store
                .servant_names
                .get(&servant_id)
                .cloned()
                .unwrap_or_else(|| format!("Servant_{servant_id}"));
        }
        let root = self.root();
        static SERVANT_NAMES: std::sync::OnceLock<FxHashMap<i64, String>> = std::sync::OnceLock::new();
        let map = SERVANT_NAMES.get_or_init(|| {
            let mut hash_to_sid: FxHashMap<String, Vec<i64>> = FxHashMap::default();
            let sv_path = root.join("ExcelOutput").join("AvatarServantConfig.json");
            if let Ok(raw) = std::fs::read_to_string(&sv_path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let rows: Vec<&Value> = match &val {
                        Value::Array(arr) => arr.iter().collect(),
                        Value::Object(obj) => obj.values().collect(),
                        _ => Vec::new(),
                    };
                    for row in rows {
                        let sid = unwrap_excel_i64(row.get("ServantID"), 0);
                        if sid <= 0 {
                            continue;
                        }
                        if let Some(hv) = row.get("ServantName").and_then(|v| v.get("Hash")) {
                            let hstr = hv
                                .as_u64()
                                .map(|u| u.to_string())
                                .or_else(|| hv.as_i64().map(|i| i.to_string()))
                                .or_else(|| hv.as_str().map(str::to_string));
                            if let Some(hs) = hstr {
                                hash_to_sid.entry(hs).or_default().push(sid);
                            }
                        }
                    }
                }
            }
            let mut out: FxHashMap<i64, String> = FxHashMap::default();
            if hash_to_sid.is_empty() {
                return out;
            }
            let tm_path = root.join("TextMap").join("TextMapCHS.json");
            let Ok(file) = std::fs::File::open(&tm_path) else {
                return out;
            };
            let mut remaining = hash_to_sid.len();
            let reader = std::io::BufReader::new(file);
            for line in std::io::BufRead::lines(reader).map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.starts_with('"') {
                    continue;
                }
                let Some(colon_idx) = trimmed.find("\":") else {
                    continue;
                };
                let key = &trimmed[1..colon_idx];
                if let Some(sids) = hash_to_sid.get(key) {
                    let val_part = trimmed[colon_idx + 2..].trim().trim_end_matches(',');
                    if let Ok(text) = serde_json::from_str::<String>(val_part) {
                        for &sid in sids {
                            out.insert(sid, text.clone());
                        }
                        remaining = remaining.saturating_sub(1);
                        if remaining == 0 {
                            break;
                        }
                    }
                }
            }
            out
        });
        map.get(&servant_id)
            .cloned()
            .unwrap_or_else(|| format!("Servant_{servant_id}"))
    }

    /// Resolve a monster's localized display name from `MonsterConfig.json` + `MonsterTemplateConfig.json` + `TextMap/TextMapCHS.json`.
    /// Cached process-wide via `OnceLock` and streamed line-by-line to avoid loading the full 54MB TextMap into memory.
    pub fn get_monster_name(&self, monster_id: i64) -> String {
        if let DataSource::Memory(store) = &self.source {
            return store
                .monster_names
                .get(&monster_id)
                .cloned()
                .unwrap_or_else(|| format!("Monster_{monster_id}"));
        }
        let root = self.root();
        static MONSTER_NAMES: std::sync::OnceLock<FxHashMap<i64, String>> =
            std::sync::OnceLock::new();
        let map = MONSTER_NAMES.get_or_init(|| {
            let mut template_hashes: FxHashMap<i64, String> = FxHashMap::default();
            let mt_path = root.join("ExcelOutput").join("MonsterTemplateConfig.json");
            if let Ok(raw) = std::fs::read_to_string(&mt_path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let rows: Vec<&Value> = match &val {
                        Value::Array(arr) => arr.iter().collect(),
                        Value::Object(obj) => obj.values().collect(),
                        _ => Vec::new(),
                    };
                    for row in rows {
                        let tid = unwrap_excel_i64(row.get("MonsterTemplateID"), 0);
                        if tid <= 0 {
                            continue;
                        }
                        if let Some(hv) = row.get("MonsterName").and_then(|v| v.get("Hash")) {
                            let hstr = hv
                                .as_u64()
                                .map(|u| u.to_string())
                                .or_else(|| hv.as_i64().map(|i| i.to_string()))
                                .or_else(|| hv.as_str().map(str::to_string));
                            if let Some(hs) = hstr {
                                template_hashes.insert(tid, hs);
                            }
                        }
                    }
                }
            }

            let mut hash_to_mid: FxHashMap<String, Vec<i64>> = FxHashMap::default();
            let m_path = root.join("ExcelOutput").join("MonsterConfig.json");
            if let Ok(raw) = std::fs::read_to_string(&m_path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let rows: Vec<&Value> = match &val {
                        Value::Array(arr) => arr.iter().collect(),
                        Value::Object(obj) => obj.values().collect(),
                        _ => Vec::new(),
                    };
                    for row in rows {
                        let mid = unwrap_excel_i64(row.get("MonsterID"), 0);
                        if mid <= 0 {
                            continue;
                        }
                        let mut hstr = row
                            .get("MonsterName")
                            .and_then(|v| v.get("Hash"))
                            .and_then(|hv| {
                                hv.as_u64()
                                    .map(|u| u.to_string())
                                    .or_else(|| hv.as_i64().map(|i| i.to_string()))
                                    .or_else(|| hv.as_str().map(str::to_string))
                            });
                        if hstr.is_none() {
                            let tid = unwrap_excel_i64(row.get("MonsterTemplateID"), 0);
                            hstr = template_hashes.get(&tid).cloned();
                        }
                        if let Some(hs) = hstr {
                            hash_to_mid.entry(hs).or_default().push(mid);
                        }
                    }
                }
            }

            let mut out: FxHashMap<i64, String> = FxHashMap::default();
            if hash_to_mid.is_empty() {
                return out;
            }
            let tm_path = root.join("TextMap").join("TextMapCHS.json");
            let Ok(file) = std::fs::File::open(&tm_path) else {
                return out;
            };
            let mut remaining = hash_to_mid.len();
            let reader = std::io::BufReader::new(file);
            for line in std::io::BufRead::lines(reader).map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.starts_with('"') {
                    continue;
                }
                let Some(colon_idx) = trimmed.find("\":") else {
                    continue;
                };
                let key = &trimmed[1..colon_idx];
                if let Some(mids) = hash_to_mid.get(key) {
                    let val_part = trimmed[colon_idx + 2..].trim().trim_end_matches(',');
                    if let Ok(text) = serde_json::from_str::<String>(val_part) {
                        for &mid in mids {
                            out.insert(mid, text.clone());
                        }
                        remaining = remaining.saturating_sub(1);
                        if remaining == 0 {
                            break;
                        }
                    }
                }
            }
            out
        });
        map.get(&monster_id)
            .cloned()
            .unwrap_or_else(|| format!("Monster_{monster_id}"))
    }

    fn resolve_text_map_by_hashes(
        root: &Path,
        hash_to_ids: &FxHashMap<String, Vec<i64>>,
    ) -> FxHashMap<i64, String> {
        let mut out: FxHashMap<i64, String> = FxHashMap::default();
        if hash_to_ids.is_empty() {
            return out;
        }
        let tm_path = root.join("TextMap").join("TextMapCHS.json");
        let Ok(file) = std::fs::File::open(&tm_path) else {
            return out;
        };
        let mut remaining = hash_to_ids.len();
        let reader = std::io::BufReader::new(file);
        for line in std::io::BufRead::lines(reader).map_while(Result::ok) {
            let trimmed = line.trim();
            if !trimmed.starts_with('"') {
                continue;
            }
            let Some(colon_idx) = trimmed.find("\":") else {
                continue;
            };
            let key = &trimmed[1..colon_idx];
            if let Some(ids) = hash_to_ids.get(key) {
                let val_part = trimmed[colon_idx + 2..].trim().trim_end_matches(',');
                if let Ok(text) = serde_json::from_str::<String>(val_part) {
                    for &id in ids {
                        out.insert(id, text.clone());
                    }
                    remaining = remaining.saturating_sub(1);
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
        out
    }

    /// Resolve a light cone's localized Chinese name from `EquipmentConfig.json` + `TextMapCHS.json`.
    pub fn get_equipment_name(&self, equip_id: i64) -> String {
        if equip_id <= 0 {
            return String::new();
        }
        let root = self.root();
        static EQUIP_NAMES: std::sync::OnceLock<FxHashMap<i64, String>> =
            std::sync::OnceLock::new();
        let map = EQUIP_NAMES.get_or_init(|| {
            let mut hash_to_ids: FxHashMap<String, Vec<i64>> = FxHashMap::default();
            let path = root.join("ExcelOutput").join("EquipmentConfig.json");
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let rows: Vec<&Value> = match &val {
                        Value::Array(arr) => arr.iter().collect(),
                        Value::Object(obj) => obj.values().collect(),
                        _ => Vec::new(),
                    };
                    for row in rows {
                        let eid = unwrap_excel_i64(row.get("EquipmentID"), 0);
                        if eid <= 0 {
                            continue;
                        }
                        if let Some(hv) = row.get("EquipmentName").and_then(|v| v.get("Hash")) {
                            let hstr = hv
                                .as_u64()
                                .map(|u| u.to_string())
                                .or_else(|| hv.as_i64().map(|i| i.to_string()))
                                .or_else(|| hv.as_str().map(str::to_string));
                            if let Some(hs) = hstr {
                                hash_to_ids.entry(hs).or_default().push(eid);
                            }
                        }
                    }
                }
            }
            Self::resolve_text_map_by_hashes(root, &hash_to_ids)
        });
        map.get(&equip_id)
            .cloned()
            .unwrap_or_else(|| format!("光锥 {equip_id}"))
    }

    /// Resolve a relic set's localized Chinese name from `RelicSetConfig.json` + `TextMapCHS.json`.
    pub fn get_relic_set_name(&self, set_id: i64) -> String {
        if set_id <= 0 {
            return String::new();
        }
        let root = self.root();
        static RELIC_SET_NAMES: std::sync::OnceLock<FxHashMap<i64, String>> =
            std::sync::OnceLock::new();
        let map = RELIC_SET_NAMES.get_or_init(|| {
            let mut hash_to_ids: FxHashMap<String, Vec<i64>> = FxHashMap::default();
            let path = root.join("ExcelOutput").join("RelicSetConfig.json");
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    let rows: Vec<&Value> = match &val {
                        Value::Array(arr) => arr.iter().collect(),
                        Value::Object(obj) => obj.values().collect(),
                        _ => Vec::new(),
                    };
                    for row in rows {
                        let sid = unwrap_excel_i64(row.get("SetID"), 0);
                        if sid <= 0 {
                            continue;
                        }
                        if let Some(hv) = row.get("SetName").and_then(|v| v.get("Hash")) {
                            let hstr = hv
                                .as_u64()
                                .map(|u| u.to_string())
                                .or_else(|| hv.as_i64().map(|i| i.to_string()))
                                .or_else(|| hv.as_str().map(str::to_string));
                            if let Some(hs) = hstr {
                                hash_to_ids.entry(hs).or_default().push(sid);
                            }
                        }
                    }
                }
            }
            Self::resolve_text_map_by_hashes(root, &hash_to_ids)
        });
        map.get(&set_id)
            .cloned()
            .unwrap_or_else(|| format!("遗器 {set_id}"))
    }

    /// Compute exact light cone base stats `(hp, atk, def)` for `(equip_id, level, promotion)`.
    pub fn get_equipment_base_stats(
        &mut self,
        equip_id: i64,
        level: i64,
        promotion: i64,
    ) -> Option<(f64, f64, f64)> {
        if equip_id <= 0 {
            return None;
        }
        let _ = self.ensure_equipments();
        let ep = self.equipment_promotions.as_ref()?;
        let row = ep.get(&(equip_id, promotion))?;
        let lv = (level - 1).max(0) as f64;
        let hp = unwrap_excel_f64(row.get("BaseHP"), 0.0)
            + unwrap_excel_f64(row.get("BaseHPAdd"), 0.0) * lv;
        let atk = unwrap_excel_f64(row.get("BaseAttack"), 0.0)
            + unwrap_excel_f64(row.get("BaseAttackAdd"), 0.0) * lv;
        let def = unwrap_excel_f64(row.get("BaseDefence"), 0.0)
            + unwrap_excel_f64(row.get("BaseDefenceAdd"), 0.0) * lv;
        Some((hp, atk, def))
    }

    /// List released light cones `(id, name_cn, path, rarity)` sorted by rarity desc then id desc.
    pub fn list_catalog_light_cones(&mut self) -> Vec<(i64, String, String, i64)> {
        let _ = self.ensure_equipments();
        let mut out = Vec::new();
        if let Some(ref eq) = self.equipments {
            for (&eid, row) in eq {
                let released = row
                    .get("Release")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !released || eid < 20000 {
                    continue;
                }
                let path = row
                    .get("AvatarBaseType")
                    .and_then(Value::as_str)
                    .map(normalize_path)
                    .unwrap_or("Destruction")
                    .to_string();
                let rarity = match row.get("Rarity").and_then(Value::as_str).unwrap_or("") {
                    "CombatPowerLightconeRarity5" => 5,
                    "CombatPowerLightconeRarity4" => 4,
                    _ => 3,
                };
                out.push((eid, self.get_equipment_name(eid), path, rarity));
            }
        }
        out.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| b.0.cmp(&a.0)));
        out
    }

    /// List released relic sets `(id, name_cn, is_planar)` sorted by cavern-first then id desc.
    pub fn list_catalog_relic_sets(&mut self) -> Vec<(i64, String, bool)> {
        let mut out = Vec::new();
        if let Ok(rows) = self.read_excel_rows("RelicSetConfig.json") {
            let owned = rows.to_vec();
            for row in owned {
                let sid = unwrap_excel_i64(row.get("SetID"), 0);
                if sid <= 0 {
                    continue;
                }
                let released = row
                    .get("Release")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if !released {
                    continue;
                }
                out.push((sid, self.get_relic_set_name(sid), sid >= 300));
            }
        }
        out.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| b.0.cmp(&a.0)));
        out
    }

    /// Resolve localized Chinese status name, description, type (`Buff`/`Debuff`/`Other`),
    /// and dispel flag for a `ModifierName` from the official `*StatusConfig*.json` tables
    /// + `TextMap/TextMapCHS.json`. Returns `None` for hidden internal VM modifiers.
    pub fn get_modifier_status_display(
        &self,
        modifier_name: &str,
    ) -> Option<&'static ModifierStatusDisplay> {
        if modifier_name.is_empty() {
            return None;
        }
        let root = self.root();
        static MODIFIER_STATUS_DISPLAY: std::sync::OnceLock<
            FxHashMap<String, ModifierStatusDisplay>,
        > = std::sync::OnceLock::new();
        let map = MODIFIER_STATUS_DISPLAY.get_or_init(|| {
            let mut hash_to_ids: FxHashMap<String, Vec<i64>> = FxHashMap::default();
            let mut meta: Vec<(String, String, bool, bool)> = Vec::new();
            let mut seen: FxHashMap<String, usize> = FxHashMap::default();
            let parse_hash = |v: Option<&Value>| -> Option<String> {
                let hv = v?.get("Hash")?;
                hv.as_u64()
                    .map(|u| u.to_string())
                    .or_else(|| hv.as_i64().map(|i| i.to_string()))
                    .or_else(|| hv.as_str().map(str::to_string))
            };
            for fn_name in [
                "AvatarStatusConfig.json",
                "AvatarStatusConfigLD.json",
                "MonsterStatusConfig.json",
                "StatusConfig.json",
                "StatusConfigLD.json",
            ] {
                let path = root.join("ExcelOutput").join(fn_name);
                let Ok(raw) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let rows: Vec<&Value> = match &val {
                    Value::Array(arr) => arr.iter().collect(),
                    Value::Object(obj) => obj.values().collect(),
                    _ => Vec::new(),
                };
                for row in rows {
                    let mn = row
                        .get("ModifierName")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if mn.is_empty() || seen.contains_key(mn) {
                        continue;
                    }
                    let idx = meta.len();
                    let st = row
                        .get("StatusType")
                        .and_then(Value::as_str)
                        .unwrap_or("Other")
                        .to_string();
                    let can_dispel = row
                        .get("CanDispel")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let icon_path = row
                        .get("StatusIconPath")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let is_skill_icon = icon_path.contains("Inlevel/Avatar/")
                        && (icon_path.ends_with("BP.png") || icon_path.contains("Skill02"));
                    seen.insert(mn.to_string(), idx);
                    meta.push((mn.to_string(), st, can_dispel, is_skill_icon));
                    if let Some(nh) = parse_hash(row.get("StatusName")) {
                        hash_to_ids.entry(nh).or_default().push((idx * 2) as i64);
                    }
                    if let Some(dh) = parse_hash(row.get("StatusDesc")) {
                        hash_to_ids
                            .entry(dh)
                            .or_default()
                            .push((idx * 2 + 1) as i64);
                    }
                }
            }
            let resolved = Self::resolve_text_map_by_hashes(root, &hash_to_ids);
            let mut out: FxHashMap<String, ModifierStatusDisplay> = FxHashMap::default();
            for (idx, (mn, status_type, can_dispel, is_skill_icon)) in meta.into_iter().enumerate() {
                let name = resolved
                    .get(&((idx * 2) as i64))
                    .map(|s| strip_rich_text_tags(s))
                    .unwrap_or_default();
                if name.trim().is_empty() {
                    continue;
                }
                let desc = resolved
                    .get(&((idx * 2 + 1) as i64))
                    .map(|s| strip_rich_text_tags(s))
                    .unwrap_or_default();
                out.insert(
                    mn,
                    ModifierStatusDisplay {
                        name: name.trim().to_string(),
                        desc: desc.trim().to_string(),
                        status_type,
                        can_dispel,
                        is_skill_icon,
                    },
                );
            }
            out
        });
        map.get(modifier_name)
    }

    /// Resolve localized Chinese in-game skill name from `AvatarSkillConfig*` /
    /// `AvatarServantSkillConfig` / `MonsterSkillConfig` + `TextMap/TextMapCHS.json`.
    pub fn get_skill_display_name(
        &self,
        avatar_id: i32,
        monster_template_id: i32,
        ability_name: &str,
        action_kind: &str,
    ) -> Option<String> {
        let root = self.root();
        static SKILL_DISPLAY_NAMES: std::sync::OnceLock<SkillDisplayIndex> =
            std::sync::OnceLock::new();
        let idx = SKILL_DISPLAY_NAMES.get_or_init(|| {
            let mut hash_to_ids: FxHashMap<String, Vec<i64>> = FxHashMap::default();
            let mut entries: Vec<(bool, i32, String)> = Vec::new(); // (is_monster, owner_id, trigger_key)
            let mut seen_avatar: FxHashMap<(i32, String), usize> = FxHashMap::default();
            let mut seen_monster: FxHashMap<(i32, String), usize> = FxHashMap::default();
            let parse_hash = |v: Option<&Value>| -> Option<String> {
                let hv = v?.get("Hash")?;
                hv.as_u64()
                    .map(|u| u.to_string())
                    .or_else(|| hv.as_i64().map(|i| i.to_string()))
                    .or_else(|| hv.as_str().map(str::to_string))
            };
            let load_file = |fn_name: &str,
                             is_monster: bool,
                             hash_to_ids: &mut FxHashMap<String, Vec<i64>>,
                             entries: &mut Vec<(bool, i32, String)>,
                             seen: &mut FxHashMap<(i32, String), usize>| {
                let path = root.join("ExcelOutput").join(fn_name);
                let Ok(raw) = std::fs::read_to_string(&path) else {
                    return;
                };
                let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                    return;
                };
                let rows: Vec<&Value> = match &val {
                    Value::Array(arr) => arr.iter().collect(),
                    Value::Object(obj) => obj.values().collect(),
                    _ => Vec::new(),
                };
                for row in rows {
                    let sid = unwrap_excel_i64(row.get("SkillID"), 0);
                    if sid <= 0 {
                        continue;
                    }
                    let owner_id = (sid / 100) as i32;
                    let mut tk = row
                        .get("SkillTriggerKey")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !is_monster && tk.is_empty() && sid % 100 == 20 {
                        tk = "Elation".to_string();
                    }
                    if tk.is_empty() {
                        continue;
                    }
                    let key = (owner_id, tk.clone());
                    if seen.contains_key(&key) {
                        continue;
                    }
                    let Some(nh) = parse_hash(row.get("SkillName")) else {
                        continue;
                    };
                    let eidx = entries.len();
                    seen.insert(key, eidx);
                    entries.push((is_monster, owner_id, tk.clone()));
                    hash_to_ids.entry(nh.clone()).or_default().push(eidx as i64);
                    // Also index Skill20 / SkillAha under "Elation" for avatar fallback lookup.
                    if !is_monster && (tk == "Skill20" || tk == "SkillAha" || sid % 100 == 20) {
                        let ekey = (owner_id, "Elation".to_string());
                        if !seen.contains_key(&ekey) {
                            let eidx2 = entries.len();
                            seen.insert(ekey, eidx2);
                            entries.push((false, owner_id, "Elation".to_string()));
                            hash_to_ids.entry(nh).or_default().push(eidx2 as i64);
                        }
                    }
                }
            };
            for fn_name in [
                "AvatarSkillConfig.json",
                "AvatarSkillConfigLD.json",
                "AvatarServantSkillConfig.json",
            ] {
                load_file(
                    fn_name,
                    false,
                    &mut hash_to_ids,
                    &mut entries,
                    &mut seen_avatar,
                );
            }
            load_file(
                "MonsterSkillConfig.json",
                true,
                &mut hash_to_ids,
                &mut entries,
                &mut seen_monster,
            );
            let resolved = Self::resolve_text_map_by_hashes(root, &hash_to_ids);
            let mut avatar_map = FxHashMap::default();
            let mut monster_map = FxHashMap::default();
            for (eidx, (is_monster, owner_id, tk)) in entries.into_iter().enumerate() {
                let Some(raw_name) = resolved.get(&(eidx as i64)) else {
                    continue;
                };
                let cleaned = strip_rich_text_tags(raw_name).trim().to_string();
                if cleaned.is_empty() {
                    continue;
                }
                if is_monster {
                    monster_map.insert((owner_id, tk), cleaned);
                } else {
                    avatar_map.insert((owner_id, tk), cleaned);
                }
            }
            SkillDisplayIndex {
                avatar: avatar_map,
                monster: monster_map,
            }
        });

        let mut token_key: Option<&str> = ability_name
            .split('_')
            .find(|tok| tok.starts_with("Skill") && tok.len() >= 6);
        if token_key.is_none() {
            token_key = match action_kind {
                "Basic" => Some("Skill01"),
                "Skill" => Some("Skill02"),
                "Ultimate" => Some("Skill03"),
                "Elation" => Some("Elation"),
                _ => None,
            };
        }
        let tk = token_key?;
        if avatar_id > 0 {
            if let Some(s) = idx.avatar.get(&(avatar_id, tk.to_string())) {
                return Some(s.clone());
            }
            if action_kind == "Elation" || tk == "Skill20" || tk == "SkillAha" {
                if let Some(s) = idx.avatar.get(&(avatar_id, "Elation".to_string())) {
                    return Some(s.clone());
                }
            }
        }
        if monster_template_id > 0 {
            if let Some(s) = idx.monster.get(&(monster_template_id, tk.to_string())) {
                return Some(s.clone());
            }
        }
        None
    }

    /// Resolve localized display name and Elation flag for a `BattleEventID` from
    /// `ExcelOutput/BattleEventConfig.json`.
    pub fn get_battle_event_meta(&self, event_id: i64) -> Option<(&'static str, bool)> {
        let root = self.root();
        static BATTLE_EVENT_META: std::sync::OnceLock<FxHashMap<i64, (&'static str, bool)>> =
            std::sync::OnceLock::new();
        let map = BATTLE_EVENT_META.get_or_init(|| {
            let mut out: FxHashMap<i64, (&'static str, bool)> = FxHashMap::default();
            let path = root.join("ExcelOutput").join("BattleEventConfig.json");
            let Ok(raw) = std::fs::read_to_string(&path) else {
                return out;
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                return out;
            };
            let rows: Vec<&Value> = match &val {
                Value::Array(arr) => arr.iter().collect(),
                Value::Object(obj) => obj.values().collect(),
                _ => Vec::new(),
            };
            for row in rows {
                let id = unwrap_excel_i64(row.get("BattleEventID"), 0);
                if id <= 0 {
                    continue;
                }
                let sub = row
                    .get("EventSubType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if sub == "Elation" {
                    out.insert(id, ("阿哈", true));
                    continue;
                }
                let has_countdown = row
                    .get("AbilityList")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|v| {
                            v.as_str()
                                .is_some_and(|s| s.to_ascii_lowercase().contains("countdown"))
                        })
                    });
                if has_countdown {
                    out.insert(id, ("轮次倒计时", false));
                } else if sub.contains("Warning") || sub.contains("Versus") {
                    out.insert(id, ("场地倒计时", false));
                }
            }
            out
        });
        map.get(&event_id).copied()
    }
}

struct SkillDisplayIndex {
    avatar: FxHashMap<(i32, String), String>,
    monster: FxHashMap<(i32, String), String>,
}

/// Localized in-game display metadata for a visible modifier status.
#[derive(Debug, Clone)]
pub struct ModifierStatusDisplay {
    pub name: String,
    pub desc: String,
    pub status_type: String,
    pub can_dispel: bool,
    pub is_skill_icon: bool,
}

fn strip_rich_text_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("\\n", "\n")
}
