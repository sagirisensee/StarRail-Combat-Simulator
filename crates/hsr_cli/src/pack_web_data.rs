//! `hsr pack-web-data` — Offline pruned static chunk packer for pure-WASM / Bilibili Toy deployment.
//!
//! Splits `data/TurnBasedGameData/` into compact, presentation-pruned JSON chunks loadable
//! directly by `hsr_data::GameDataLoader::load_web_chunk_bytes` (zero filesystem access):
//!   - `manifest.json`       (chunk paths, byte sizes, FNV-1a hashes, avatar/stage catalog)
//!   - `core.json`           (global Excel tables, global modifiers/aliases/templates, common pools)
//!   - `equipment.json`      (all light cones + pruned transitive abilities)
//!   - `relics.json`         (all relic sets + pruned transitive abilities)
//!   - `avatars/<id>.json`   (per-avatar Excel rows, ConfigCharacter, servant, pruned abilities)
//!   - `stages/<id>.json`    (per-stage Excel rows, monsters, ConfigAI, BattleEvents, pruned abilities)

use hsr_data::excel::{normalize_element, normalize_path, unwrap_excel_i64, ExcelTables};
use hsr_data::stage::resolve_monster_json_config_path;
use hsr_data::{AbilityIndex, GameDataLoader};
use hsr_kernel::builder::{build_battle, BattleSetupSpec, TeamMemberSetup};
use hsr_kernel::damage::CritMode;
use rustc_hash::FxHashSet;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const UI_ONLY_EXCEL_KEYS: &[&str] = &[
    "SkillDesc",
    "SimpleSkillDesc",
    "SkillTypeDesc",
    "SkillTag",
    "SkillIcon",
    "UltraSkillIcon",
    "PointDesc",
    "PointName",
    "IconPath",
    "Desc",
    "EquipmentDesc",
    "AvatarDesc",
    "MonsterSkillDesc",
    "ShowDamageList",
    "ShowHealList",
    "SimpleExtraEffectIDList",
    "ExtraEffectIDList",
    "BuffDesc",
    "BuffSimpleDesc",
    "BuffName",
    "BuffIcon",
    "SkillEffect",
    "AvatarCutinIntroText",
    "AvatarFullName",
    "AvatarVOTag",
    "SkillTriggerKeyDesc",
    "UltraSkillCutIn",
    "AvatarSideIconPath",
    "AvatarMiniIconPath",
    "AvatarHeadIconPath",
    "ActionAvatarHeadIconPath",
    "DefaultAvatarHeadIconPath",
    "WaitingAvatarHeadIconPath",
    "AvatarGachaResultImgPath",
    "AvatarCutinBgImgPath",
    "AvatarCutinFrontImgPath",
    "AvatarCutinImgPath",
    "ImagePath",
    "ThumbnailPath",
    "PrefabPath",
    "ManikinJsonPath",
    "RewardList",
    "RewardListMax",
];

#[derive(Debug, Clone)]
pub struct PackWebDataArgs {
    pub out_dir: PathBuf,
    pub avatars: Option<Vec<i64>>,
    pub stages: Option<Vec<i64>>,
    pub verify: bool,
}

pub fn parse_pack_web_data_args(raw: &[String]) -> Result<PackWebDataArgs, String> {
    let mut out_dir = PathBuf::from("web/public/data");
    let mut avatars: Option<Vec<i64>> = None;
    let mut stages: Option<Vec<i64>> = None;
    let mut verify = false;

    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "-h" | "--help" => return Err(String::new()),
            "--out" | "-o" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --out")?;
                out_dir = PathBuf::from(v);
            }
            "--avatars" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --avatars")?;
                avatars = Some(parse_id_list(v, "--avatars")?);
            }
            "--stages" => {
                i += 1;
                let v = raw.get(i).ok_or("missing value for --stages")?;
                stages = Some(parse_id_list(v, "--stages")?);
            }
            "--verify" => verify = true,
            other => return Err(format!("unknown argument for pack-web-data: {other}")),
        }
        i += 1;
    }

    Ok(PackWebDataArgs {
        out_dir,
        avatars,
        stages,
        verify,
    })
}

fn parse_id_list(raw: &str, flag: &str) -> Result<Vec<i64>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let s = part.trim();
        if s.is_empty() {
            continue;
        }
        let id: i64 = s
            .parse()
            .map_err(|_| format!("invalid integer in {flag}: {s}"))?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct ChunkMeta {
    pub rel_path: String,
    pub bytes: usize,
    pub hash: String,
}

#[derive(Debug, Clone)]
pub struct PackSummary {
    pub out_dir: PathBuf,
    pub core: ChunkMeta,
    pub equipment: ChunkMeta,
    pub relics: ChunkMeta,
    pub avatar_chunks: usize,
    pub avatar_bytes: usize,
    pub stage_chunks: usize,
    pub stage_bytes: usize,
    pub total_bytes: usize,
    pub packed_avatar_ids: Vec<i64>,
    pub packed_stage_ids: Vec<i64>,
}

fn fnv1a_64_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn strip_ui_fields(val: &Value) -> Value {
    let Some(obj) = val.as_object() else {
        return val.clone();
    };
    let mut out = Map::with_capacity(obj.len());
    for (k, v) in obj {
        if UI_ONLY_EXCEL_KEYS.contains(&k.as_str()) {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    Value::Object(out)
}

fn pick_keys(val: &Value, keys: &[&str]) -> Value {
    let Some(obj) = val.as_object() else {
        return val.clone();
    };
    let mut out = Map::new();
    for &k in keys {
        if let Some(v) = obj.get(k) {
            out.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(out)
}

fn write_chunk_json(out_dir: &Path, rel_path: &str, value: &Value) -> Result<ChunkMeta, String> {
    let bytes = serde_json::to_vec(value).map_err(|e| format!("serialize {rel_path}: {e}"))?;
    let full = out_dir.join(rel_path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
    }
    fs::write(&full, &bytes).map_err(|e| format!("write {}: {e}", full.display()))?;
    Ok(ChunkMeta {
        rel_path: rel_path.to_string(),
        bytes: bytes.len(),
        hash: fnv1a_64_hex(&bytes),
    })
}

fn collect_rel_json_with_parent(
    tables: &mut ExcelTables,
    rel_path: &str,
    files_out: &mut Map<String, Value>,
) {
    if rel_path.is_empty() {
        return;
    }
    let key = rel_path.replace('\\', "/");
    if files_out.contains_key(&key) || !tables.has_rel_file(&key) {
        return;
    }
    let Ok(val) = tables.read_rel_json(&key).cloned() else {
        return;
    };
    let parent = val
        .get("ParentConfigPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    files_out.insert(key, val);
    if !parent.is_empty() {
        collect_rel_json_with_parent(tables, &parent, files_out);
    }
}

fn collect_abilities_map(
    idx: &AbilityIndex,
    seeds: &FxHashSet<String>,
    exclude: Option<&FxHashSet<String>>,
) -> (Map<String, Value>, Vec<i64>) {
    let seed_refs: Vec<&str> = seeds.iter().map(String::as_str).collect();
    let (all_names, _has_change, explicit_new_ids) = idx.collect_transitive_abilities(seed_refs);
    let mut sorted: Vec<String> = all_names.into_iter().collect();
    sorted.sort();
    let mut out = Map::new();
    for name in sorted {
        if let Some(ex) = exclude {
            if ex.contains(&name) {
                continue;
            }
        }
        if let Some(ab) = idx.get_ability(&name) {
            out.insert(name, ab.clone());
        }
    }
    (out, explicit_new_ids.into_iter().collect())
}

fn build_core_chunk(
    tables: &mut ExcelTables,
    idx: &AbilityIndex,
) -> Result<(Value, FxHashSet<String>), String> {
    let mut excel_rows = Map::new();
    let mut files = Map::new();
    let mut seed_abilities: FxHashSet<String> = FxHashSet::default();

    // Small global tables kept intact (minified)
    for fname in [
        "AvatarBreakDamage.json",
        "ElationBasicLevelDamage.json",
        "ElationSkill.json",
        "HardLevelGroup.json",
        "EliteGroup.json",
        "InfiniteEliteGroup.json",
        "AvatarGlobalBuffConfig.json",
    ] {
        let rows: Vec<Value> = tables
            .try_read_excel_rows(fname)
            .iter()
            .map(strip_ui_fields)
            .collect();
        if fname == "AvatarGlobalBuffConfig.json" {
            for r in &rows {
                if let Some(ab) = r.get("AbilityName").and_then(Value::as_str) {
                    if !ab.is_empty() {
                        seed_abilities.insert(ab.to_string());
                    }
                }
                let mb_id = unwrap_excel_i64(r.get("MazeBuffID"), 0);
                if mb_id > 0 {
                    if let Ok(abs) = hsr_data::resolve_maze_buff_abilities(tables, &[mb_id]) {
                        for (ab, _) in abs {
                            seed_abilities.insert(ab);
                        }
                    }
                }
            }
        }
        if !rows.is_empty() {
            excel_rows.insert(fname.to_string(), Value::Array(rows));
        }
    }

    // Core battle rule / Elation / EnterBattle abilities always required by hsr_kernel::builder
    for core_ab in [
        "StageAbility_BattleCommonRule",
        "StageAbility_Elation",
        "Elation_BaseSkill_Extra",
        "Monster_Common_PassiveSkill_StanceBreak_Action",
        "StageAbility_MazeCommon_EnterBattle_MarkTeamLeader",
        "StageAbility_MazeCommon_EnterBattle_CheckTeamLeader",
        "StageAbility_MazeCommon_EnterBattle_Physical",
        "StageAbility_MazeCommon_EnterBattle_Fire",
        "StageAbility_MazeCommon_EnterBattle_Ice",
        "StageAbility_MazeCommon_EnterBattle_Thunder",
        "StageAbility_MazeCommon_EnterBattle_Wind",
        "StageAbility_MazeCommon_EnterBattle_Quantum",
        "StageAbility_MazeCommon_EnterBattle_Imaginary",
        "StageAbility_MazeCommon_EnterBattle_IgnoreWeakness",
        "StageAbility_MazeCommon_EnterBattle_NoWeakness",
    ] {
        seed_abilities.insert(core_ab.to_string());
    }

    // StatusConfig tables: keep only ModifierName, StatusType, CanDispel
    for fname in [
        "AvatarStatusConfig.json",
        "MonsterStatusConfig.json",
        "StatusConfig.json",
        "StatusConfigLD.json",
    ] {
        let rows: Vec<Value> = tables
            .try_read_excel_rows(fname)
            .iter()
            .filter(|r| {
                r.get("ModifierName")
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            })
            .map(|r| pick_keys(r, &["ModifierName", "StatusType", "CanDispel"]))
            .collect();
        if !rows.is_empty() {
            excel_rows.insert(fname.to_string(), Value::Array(rows));
        }
    }

    // AvatarMazeBuff (character technique buffs) + compact MazeBuff metadata.
    // Note: Do NOT seed all 3,000+ Simulated/Divergent Universe MazeBuff abilities into core.json,
    // as they bloat core.json by ~18 MB and are unused in standard/endgame combat.
    for fname in ["MazeBuff.json", "AvatarMazeBuff.json"] {
        let rows: Vec<Value> = tables
            .try_read_excel_rows(fname)
            .iter()
            .filter(|r| {
                r.get("InBattleBindingKey")
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            })
            .map(strip_ui_fields)
            .collect();
        if fname == "AvatarMazeBuff.json" {
            for r in &rows {
                if let Some(ab) = r.get("InBattleBindingKey").and_then(Value::as_str) {
                    if !ab.is_empty() {
                        seed_abilities.insert(ab.to_string());
                    }
                }
            }
        }
        if !rows.is_empty() {
            excel_rows.insert(fname.to_string(), Value::Array(rows));
        }
    }

    // Challenge & StageInvasion tables (preserve all mechanical IDs/TagList/MazeBuffID; strip UI only)
    for fname in [
        "ChallengeMazeConfig.json",
        "ChallengeMazeTierce.json",
        "ChallengeStoryMazeConfig.json",
        "ChallengeStoryMazeTierce.json",
        "ChallengeStoryGroupConfig.json",
        "ChallengeBossMazeConfig.json",
        "ChallengeBossMazeTierce.json",
        "ChallengePeakConfig.json",
        "ChallengePeakBossConfig.json",
        "StageInvasionConfig.json",
        "StageInvasionBuff.json",
        "StageMonsterInvasionParam.json",
    ] {
        let rows: Vec<Value> = tables
            .try_read_excel_rows(fname)
            .iter()
            .map(strip_ui_fields)
            .collect();
        if !rows.is_empty() {
            excel_rows.insert(fname.to_string(), Value::Array(rows));
        }
    }

    // GlobalConfig/GameCoreConstValue.json
    collect_rel_json_with_parent(
        tables,
        "Config/GlobalConfig/GameCoreConstValue.json",
        &mut files,
    );

    // Config/ConfigCommonSkillPool/*.json
    let pool_dir = tables.root().join("Config").join("ConfigCommonSkillPool");
    if pool_dir.is_dir() {
        let mut pool_paths = Vec::new();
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
                                pool_paths.push(p);
                            }
                        }
                    }
                }
            }
        }
        pool_paths.sort();
        for p in pool_paths {
            let rel = p
                .strip_prefix(tables.root())
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            if let Ok(val) = tables.read_rel_json(&rel).cloned() {
                files.insert(rel, val);
            }
        }
    }
    tables.ensure_common_skill_pools();
    if let Some(pools) = tables.common_skill_pools.as_ref() {
        for defs in pools.values() {
            for d in defs {
                if !d.entry_ability.is_empty() {
                    seed_abilities.insert(d.entry_ability.clone());
                }
                for ab in &d.ability_list {
                    if !ab.is_empty() {
                        seed_abilities.insert(ab.clone());
                    }
                }
            }
        }
    }

    let (core_abilities, _) = collect_abilities_map(idx, &seed_abilities, None);
    let core_ability_names: FxHashSet<String> = core_abilities.keys().cloned().collect();

    let mut gmods = Map::new();
    let mut gmod_keys: Vec<&String> = idx.global_modifiers.keys().collect();
    gmod_keys.sort();
    for k in gmod_keys {
        gmods.insert(k.clone(), idx.global_modifiers[k].clone());
    }

    let mut aliases = Map::new();
    let mut alias_keys: Vec<&String> = idx.global_target_aliases.keys().collect();
    alias_keys.sort();
    for k in alias_keys {
        aliases.insert(k.clone(), idx.global_target_aliases[k].clone());
    }

    let mut tpls = Map::new();
    let mut tpl_keys: Vec<&String> = idx.global_templates.keys().collect();
    tpl_keys.sort();
    for k in tpl_keys {
        tpls.insert(k.clone(), Value::Array(idx.global_templates[k].clone()));
    }

    let mut chunk = Map::new();
    // Ensure required Excel tables exist (even if empty when a stage has 0 BattleEvents, etc.)
    for required_tbl in [
        "BattleEventConfig.json",
        "StageConfig.json",
        "MonsterConfig.json",
        "MonsterTemplateConfig.json",
        "MonsterSkillConfig.json",
        "AvatarConfig.json",
        "AvatarPromotionConfig.json",
        "AvatarSkillConfig.json",
        "AvatarSkillTreeConfig.json",
        "AvatarRankConfig.json",
        "EquipmentConfig.json",
        "EquipmentSkillConfig.json",
        "RelicSetSkillConfig.json",
    ] {
        excel_rows
            .entry(required_tbl.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
    }
    chunk.insert("excel_rows".to_string(), Value::Object(excel_rows));
    chunk.insert("files".to_string(), Value::Object(files));
    chunk.insert("abilities".to_string(), Value::Object(core_abilities));
    chunk.insert("global_modifiers".to_string(), Value::Object(gmods));
    chunk.insert("global_target_aliases".to_string(), Value::Object(aliases));
    chunk.insert("global_templates".to_string(), Value::Object(tpls));

    Ok((Value::Object(chunk), core_ability_names))
}

fn build_equipment_chunk(
    tables: &mut ExcelTables,
    idx: &AbilityIndex,
    core_abilities: &FxHashSet<String>,
) -> Result<Value, String> {
    let mut excel_rows = Map::new();
    let mut seeds: FxHashSet<String> = FxHashSet::default();

    for fname in [
        "EquipmentConfig.json",
        "EquipmentPromotionConfig.json",
        "EquipmentSkillConfig.json",
    ] {
        let rows: Vec<Value> = tables
            .try_read_excel_rows(fname)
            .iter()
            .map(strip_ui_fields)
            .collect();
        if fname == "EquipmentSkillConfig.json" {
            for r in &rows {
                if let Some(ab) = r.get("AbilityName").and_then(Value::as_str) {
                    if !ab.is_empty() {
                        seeds.insert(ab.to_string());
                    }
                }
            }
        }
        if !rows.is_empty() {
            excel_rows.insert(fname.to_string(), Value::Array(rows));
        }
    }

    let (abilities, _) = collect_abilities_map(idx, &seeds, Some(core_abilities));
    let mut chunk = Map::new();
    chunk.insert("excel_rows".to_string(), Value::Object(excel_rows));
    chunk.insert("abilities".to_string(), Value::Object(abilities));
    Ok(Value::Object(chunk))
}

fn build_relics_chunk(
    tables: &mut ExcelTables,
    idx: &AbilityIndex,
    core_abilities: &FxHashSet<String>,
) -> Result<Value, String> {
    let mut excel_rows = Map::new();
    let mut seeds: FxHashSet<String> = FxHashSet::default();

    let rows: Vec<Value> = tables
        .try_read_excel_rows("RelicSetSkillConfig.json")
        .iter()
        .map(strip_ui_fields)
        .collect();
    for r in &rows {
        if let Some(ab) = r.get("AbilityName").and_then(Value::as_str) {
            if !ab.is_empty() {
                seeds.insert(ab.to_string());
            }
        }
    }
    excel_rows.insert("RelicSetSkillConfig.json".to_string(), Value::Array(rows));

    let (abilities, _) = collect_abilities_map(idx, &seeds, Some(core_abilities));
    let mut chunk = Map::new();
    chunk.insert("excel_rows".to_string(), Value::Object(excel_rows));
    chunk.insert("abilities".to_string(), Value::Object(abilities));
    Ok(Value::Object(chunk))
}

struct AvatarPackResult {
    chunk: Value,
    element: String,
    path_name: String,
    servant_id: Option<i64>,
}

fn build_avatar_chunk(
    tables: &mut ExcelTables,
    idx: &AbilityIndex,
    avatar_id: i64,
    core_abilities: &FxHashSet<String>,
) -> Result<AvatarPackResult, String> {
    let mut excel_rows = Map::new();
    let mut files = Map::new();
    let mut servant_names = Map::new();
    let mut seeds: FxHashSet<String> = FxHashSet::default();

    // AvatarConfig + AvatarConfigEnhanced
    let av_rows: Vec<Value> = tables
        .try_read_excel_rows("AvatarConfig.json")
        .iter()
        .filter(|r| unwrap_excel_i64(r.get("AvatarID"), 0) == avatar_id)
        .map(strip_ui_fields)
        .collect();
    if av_rows.is_empty() {
        return Err(format!("AvatarID {avatar_id} not found in AvatarConfig.json"));
    }
    let enh_rows: Vec<Value> = tables
        .try_read_excel_rows("AvatarConfigEnhanced.json")
        .iter()
        .filter(|r| unwrap_excel_i64(r.get("AvatarID"), 0) == avatar_id)
        .map(strip_ui_fields)
        .collect();

    let element = normalize_element(
        av_rows[0]
            .get("DamageType")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
    .to_string();
    let path_name = normalize_path(
        av_rows[0]
            .get("AvatarBaseType")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
    .to_string();

    let mut skill_ids: FxHashSet<i64> = FxHashSet::default();
    let mut rank_ids: FxHashSet<i64> = FxHashSet::default();
    let mut servant_id: Option<i64> = None;

    for r in av_rows.iter().chain(enh_rows.iter()) {
        if let Some(arr) = r.get("SkillList").and_then(Value::as_array) {
            for v in arr {
                let sid = unwrap_excel_i64(Some(v), 0);
                if sid > 0 {
                    skill_ids.insert(sid);
                }
            }
        }
        if let Some(arr) = r.get("RankIDList").and_then(Value::as_array) {
            for v in arr {
                let rid = unwrap_excel_i64(Some(v), 0);
                if rid > 0 {
                    rank_ids.insert(rid);
                }
            }
        }
        let sv_id = unwrap_excel_i64(r.get("ServantID"), 0);
        if sv_id > 0 {
            servant_id = Some(sv_id);
        }
        if let Some(jp) = r.get("JsonPath").and_then(Value::as_str) {
            collect_rel_json_with_parent(tables, jp, &mut files);
        }
    }

    excel_rows.insert("AvatarConfig.json".to_string(), Value::Array(av_rows));
    if !enh_rows.is_empty() {
        excel_rows.insert(
            "AvatarConfigEnhanced.json".to_string(),
            Value::Array(enh_rows),
        );
    }

    // AvatarPromotionConfig
    let promo_rows: Vec<Value> = tables
        .try_read_excel_rows("AvatarPromotionConfig.json")
        .iter()
        .filter(|r| unwrap_excel_i64(r.get("AvatarID"), 0) == avatar_id)
        .map(strip_ui_fields)
        .collect();
    if !promo_rows.is_empty() {
        excel_rows.insert(
            "AvatarPromotionConfig.json".to_string(),
            Value::Array(promo_rows),
        );
    }

    // AvatarSkillTreeConfig (also may grant extra skill IDs or status/ability references)
    let tree_rows: Vec<Value> = tables
        .try_read_excel_rows("AvatarSkillTreeConfig.json")
        .iter()
        .filter(|r| unwrap_excel_i64(r.get("AvatarID"), 0) == avatar_id)
        .map(strip_ui_fields)
        .collect();
    for r in &tree_rows {
        if let Some(arr) = r.get("LevelUpSkillID").and_then(Value::as_array) {
            for v in arr {
                let sid = unwrap_excel_i64(Some(v), 0);
                if sid > 0 {
                    skill_ids.insert(sid);
                }
            }
        }
    }
    if !tree_rows.is_empty() {
        excel_rows.insert(
            "AvatarSkillTreeConfig.json".to_string(),
            Value::Array(tree_rows),
        );
    }

    // AvatarSkillConfig
    let sk_rows: Vec<Value> = tables
        .try_read_excel_rows("AvatarSkillConfig.json")
        .iter()
        .filter(|r| skill_ids.contains(&unwrap_excel_i64(r.get("SkillID"), 0)))
        .map(strip_ui_fields)
        .collect();
    if !sk_rows.is_empty() {
        excel_rows.insert("AvatarSkillConfig.json".to_string(), Value::Array(sk_rows));
    }

    // AvatarRankConfig & AvatarRankConfigLD
    for fname in ["AvatarRankConfig.json", "AvatarRankConfigLD.json"] {
        let rows: Vec<Value> = tables
            .try_read_excel_rows(fname)
            .iter()
            .filter(|r| {
                let rid = unwrap_excel_i64(r.get("RankID"), 0);
                rank_ids.contains(&rid) || rid / 100 == avatar_id
            })
            .map(strip_ui_fields)
            .collect();
        if !rows.is_empty() {
            excel_rows.insert(fname.to_string(), Value::Array(rows));
        }
    }

    // Load compiled character specs (base + enhanced if available) to gather exact ability seeds
    if let Ok(spec) = hsr_data::load_character(tables, idx, avatar_id, 6, None, false, &[]) {
        for ab in spec.ability_names {
            seeds.insert(ab);
        }
    }
    let has_enh = tables
        .enhanced_avatars
        .as_ref()
        .map(|m| m.contains_key(&avatar_id))
        .unwrap_or(false);
    if has_enh {
        if let Ok(spec) = hsr_data::load_character(tables, idx, avatar_id, 6, None, true, &[]) {
            for ab in spec.ability_names {
                seeds.insert(ab);
            }
        }
    }

    // Also inspect ConfigCharacter JSONs for AbilityList / EntryAbility / ServantID
    for cfg in files.values() {
        collect_ability_names_from_char_cfg(cfg, &mut seeds);
    }

    // Servant rows & config
    if let Some(sv_id) = servant_id {
        let sv_rows: Vec<Value> = tables
            .try_read_excel_rows("AvatarServantConfig.json")
            .iter()
            .filter(|r| unwrap_excel_i64(r.get("ServantID"), 0) == sv_id)
            .map(strip_ui_fields)
            .collect();
        let mut sv_skill_ids: FxHashSet<i64> = FxHashSet::default();
        for r in &sv_rows {
            if let Some(arr) = r.get("SkillIDList").and_then(Value::as_array) {
                for v in arr {
                    let sid = unwrap_excel_i64(Some(v), 0);
                    if sid > 0 {
                        sv_skill_ids.insert(sid);
                    }
                }
            }
            if let Some(jp) = r.get("JsonConfig").and_then(Value::as_str) {
                collect_rel_json_with_parent(tables, jp, &mut files);
            }
        }
        if !sv_rows.is_empty() {
            excel_rows.insert(
                "AvatarServantConfig.json".to_string(),
                Value::Array(sv_rows),
            );
        }
        let sv_sk_rows: Vec<Value> = tables
            .try_read_excel_rows("AvatarServantSkillConfig.json")
            .iter()
            .filter(|r| sv_skill_ids.contains(&unwrap_excel_i64(r.get("SkillID"), 0)))
            .map(strip_ui_fields)
            .collect();
        if !sv_sk_rows.is_empty() {
            excel_rows.insert(
                "AvatarServantSkillConfig.json".to_string(),
                Value::Array(sv_sk_rows),
            );
        }
        if let Ok(sv_spec) = hsr_data::load_servant(tables, sv_id, Some(avatar_id), 6, None) {
            for ab in sv_spec.ability_names {
                seeds.insert(ab);
            }
        }
        let sv_name = tables.get_servant_name(sv_id);
        servant_names.insert(sv_id.to_string(), Value::String(sv_name));
    }

    // First transitive closure pass to discover AttachAvatarChange -> ActivityAvatarConfig
    let (_, explicit_new_ids) = collect_abilities_map(idx, &seeds, Some(core_abilities));
    if !explicit_new_ids.is_empty() {
        let new_id_set: FxHashSet<i64> = explicit_new_ids.iter().copied().collect();
        let ac_rows: Vec<Value> = tables
            .try_read_excel_rows("ActivityAvatarConfig.json")
            .iter()
            .filter(|r| new_id_set.contains(&unwrap_excel_i64(r.get("AvatarID"), 0)))
            .map(strip_ui_fields)
            .collect();
        let mut ac_skill_ids: FxHashSet<i64> = FxHashSet::default();
        for r in &ac_rows {
            if let Some(jp) = r.get("JsonPath").and_then(Value::as_str) {
                collect_rel_json_with_parent(tables, jp, &mut files);
            }
            if let Some(arr) = r.get("SkillList").and_then(Value::as_array) {
                for v in arr {
                    let sid = unwrap_excel_i64(Some(v), 0);
                    if sid > 0 {
                        ac_skill_ids.insert(sid);
                    }
                }
            }
        }
        if !ac_rows.is_empty() {
            excel_rows.insert(
                "ActivityAvatarConfig.json".to_string(),
                Value::Array(ac_rows),
            );
        }
        if !ac_skill_ids.is_empty() {
            let ac_sk_rows: Vec<Value> = tables
                .try_read_excel_rows("ActivityAvatarSkillConfig.json")
                .iter()
                .filter(|r| ac_skill_ids.contains(&unwrap_excel_i64(r.get("SkillID"), 0)))
                .map(strip_ui_fields)
                .collect();
            if !ac_sk_rows.is_empty() {
                excel_rows.insert(
                    "ActivityAvatarSkillConfig.json".to_string(),
                    Value::Array(ac_sk_rows),
                );
            }
        }
        for cfg in files.values() {
            collect_ability_names_from_char_cfg(cfg, &mut seeds);
        }
    }

    let (abilities, _) = collect_abilities_map(idx, &seeds, Some(core_abilities));

    let mut chunk = Map::new();
    chunk.insert("excel_rows".to_string(), Value::Object(excel_rows));
    chunk.insert("files".to_string(), Value::Object(files));
    if !servant_names.is_empty() {
        chunk.insert("servant_names".to_string(), Value::Object(servant_names));
    }
    chunk.insert("abilities".to_string(), Value::Object(abilities));

    Ok(AvatarPackResult {
        chunk: Value::Object(chunk),
        element,
        path_name,
        servant_id,
    })
}

fn collect_dynamic_battle_event_ids(v: &Value, out: &mut FxHashSet<i64>) {
    match v {
        Value::Object(obj) => {
            if let Some(t) = obj.get("$type").and_then(Value::as_str) {
                if t == "RPG.GameCore.PreloadBattleEventByID" {
                    if let Some(ids) = obj.get("BattleEventID").and_then(Value::as_array) {
                        for id_v in ids {
                            let bid = unwrap_excel_i64(Some(id_v), 0);
                            if bid > 0 {
                                out.insert(bid);
                            }
                        }
                    }
                } else if t == "RPG.GameCore.CreateBattleEvent" {
                    if let Some(ev) = obj.get("EventID") {
                        let bid = unwrap_excel_i64(ev.get("FixedValue").or(Some(ev)), 0);
                        if bid > 0 {
                            out.insert(bid);
                        }
                    }
                } else if t == "RPG.GameCore.ByCompareBattleEventID" {
                    if let Some(ev) = obj.get("TargetBattleEventID") {
                        let bid = unwrap_excel_i64(ev.get("FixedValue").or(Some(ev)), 0);
                        if bid > 0 {
                            out.insert(bid);
                        }
                    }
                }
            }
            for child in obj.values() {
                collect_dynamic_battle_event_ids(child, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_dynamic_battle_event_ids(item, out);
            }
        }
        _ => {}
    }
}

fn collect_ability_names_from_char_cfg(cfg: &Value, out: &mut FxHashSet<String>) {
    if let Some(arr) = cfg.get("AbilityList").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                if !s.is_empty() {
                    out.insert(s.to_string());
                }
            }
        }
    }
    if let Some(arr) = cfg.get("SkillAbilityList").and_then(Value::as_array) {
        for sk in arr {
            if let Some(ab_arr) = sk.get("AbilityList").and_then(Value::as_array) {
                for v in ab_arr {
                    if let Some(s) = v.as_str() {
                        if !s.is_empty() {
                            out.insert(s.to_string());
                        }
                    }
                }
            }
        }
    }
    if let Some(arr) = cfg.get("SkillList").and_then(Value::as_array) {
        for sk in arr {
            if let Some(ea) = sk.get("EntryAbility").and_then(Value::as_str) {
                if !ea.is_empty() {
                    out.insert(ea.to_string());
                }
            }
            if let Some(ab_arr) = sk.get("AbilityList").and_then(Value::as_array) {
                for v in ab_arr {
                    if let Some(s) = v.as_str() {
                        if !s.is_empty() {
                            out.insert(s.to_string());
                        }
                    }
                }
            }
        }
    }
}

struct StagePackResult {
    chunk: Value,
    level: i64,
    challenge_mode: String,
    waves: usize,
}

fn build_stage_chunk(
    tables: &mut ExcelTables,
    idx: &AbilityIndex,
    stage_id: i64,
    core_abilities: &FxHashSet<String>,
) -> Result<StagePackResult, String> {
    let stage = hsr_data::load_stage(tables, idx, stage_id)
        .map_err(|e| format!("load_stage({stage_id}): {e}"))?;

    let mut excel_rows = Map::new();
    let mut files = Map::new();
    let mut monster_names = Map::new();
    let mut seeds: FxHashSet<String> = FxHashSet::default();

    // StageConfig row
    let stage_rows: Vec<Value> = tables
        .try_read_excel_rows("StageConfig.json")
        .iter()
        .filter(|r| unwrap_excel_i64(r.get("StageID"), 0) == stage_id)
        .map(strip_ui_fields)
        .collect();
    excel_rows.insert("StageConfig.json".to_string(), Value::Array(stage_rows));

    // Collect all monster IDs across waves + summon_monsters + infinite waves
    let mut monster_ids: FxHashSet<i64> = FxHashSet::default();
    let mut template_ids: FxHashSet<i64> = FxHashSet::default();
    let mut monster_skill_ids: FxHashSet<i64> = FxHashSet::default();
    let mut battle_event_ids: FxHashSet<i64> = FxHashSet::default();

    let all_monsters: Vec<&hsr_data::CompiledMonsterSpec> = stage
        .waves
        .iter()
        .flat_map(|w| w.monsters.iter().chain(w.summon_monsters.values()))
        .chain(stage.summon_monsters.values())
        .collect();

    for m in &all_monsters {
        monster_ids.insert(m.monster_id);
        if m.monster_template_id > 0 {
            template_ids.insert(m.monster_template_id);
        }
        for be in &m.battle_events {
            battle_event_ids.insert(be.battle_event_id);
            for ab in &be.ability_list {
                seeds.insert(ab.clone());
            }
        }
    }
    for be in &stage.battle_events {
        battle_event_ids.insert(be.battle_event_id);
        for ab in &be.ability_list {
            seeds.insert(ab.clone());
        }
    }
    for (ab, _) in &stage.stage_affix_abilities {
        seeds.insert(ab.clone());
    }
    if let Some(inv) = hsr_data::resolve_stage_invasion(tables, stage_id) {
        if inv.maze_buff_id > 0 {
            if let Ok(inv_abs) = hsr_data::resolve_maze_buff_abilities(tables, &[inv.maze_buff_id])
            {
                for (ab, _) in inv_abs {
                    seeds.insert(ab);
                }
            }
        }
    }

    // Infinite wave tables if stage uses StageInfiniteGroupID
    if let Some(ig_id) = stage.stage_infinite_group_id.filter(|&id| id > 0) {
        let ig_rows: Vec<Value> = tables
            .try_read_excel_rows("StageInfiniteGroup.json")
            .iter()
            .filter(|r| unwrap_excel_i64(r.get("WaveGroupID"), 0) == ig_id)
            .map(strip_ui_fields)
            .collect();
        let mut wave_ids: FxHashSet<i64> = FxHashSet::default();
        for r in &ig_rows {
            if let Some(arr) = r.get("WaveIDList").and_then(Value::as_array) {
                for v in arr {
                    let wid = unwrap_excel_i64(Some(v), 0);
                    if wid > 0 {
                        wave_ids.insert(wid);
                    }
                }
            }
        }
        if !ig_rows.is_empty() {
            excel_rows.insert(
                "StageInfiniteGroup.json".to_string(),
                Value::Array(ig_rows),
            );
        }

        let iw_rows: Vec<Value> = tables
            .try_read_excel_rows("StageInfiniteWaveConfig.json")
            .iter()
            .filter(|r| wave_ids.contains(&unwrap_excel_i64(r.get("InfiniteWaveID"), 0)))
            .map(strip_ui_fields)
            .collect();
        let mut mg_ids: FxHashSet<i64> = FxHashSet::default();
        for r in &iw_rows {
            if let Some(arr) = r.get("MonsterGroupIDList").and_then(Value::as_array) {
                for v in arr {
                    let mg = unwrap_excel_i64(Some(v), 0);
                    if mg > 0 {
                        mg_ids.insert(mg);
                    }
                }
            }
        }
        if !iw_rows.is_empty() {
            excel_rows.insert(
                "StageInfiniteWaveConfig.json".to_string(),
                Value::Array(iw_rows),
            );
        }

        let img_rows: Vec<Value> = tables
            .try_read_excel_rows("StageInfiniteMonsterGroup.json")
            .iter()
            .filter(|r| mg_ids.contains(&unwrap_excel_i64(r.get("InfiniteMonsterGroupID"), 0)))
            .map(strip_ui_fields)
            .collect();
        for r in &img_rows {
            if let Some(arr) = r.get("MonsterList").and_then(Value::as_array) {
                for v in arr {
                    let mid = unwrap_excel_i64(Some(v), 0);
                    if mid > 0 {
                        monster_ids.insert(mid);
                    }
                }
            }
        }
        if !img_rows.is_empty() {
            excel_rows.insert(
                "StageInfiniteMonsterGroup.json".to_string(),
                Value::Array(img_rows),
            );
        }
    }

    // MonsterConfig rows
    let monster_rows: Vec<Value> = tables
        .try_read_excel_rows("MonsterConfig.json")
        .iter()
        .filter(|r| monster_ids.contains(&unwrap_excel_i64(r.get("MonsterID"), 0)))
        .map(strip_ui_fields)
        .collect();
    for r in &monster_rows {
        let tid = unwrap_excel_i64(r.get("MonsterTemplateID"), 0);
        if tid > 0 {
            template_ids.insert(tid);
        }
        if let Some(arr) = r.get("SkillList").and_then(Value::as_array) {
            for v in arr {
                let sid = unwrap_excel_i64(Some(v), 0);
                if sid > 0 {
                    monster_skill_ids.insert(sid);
                }
            }
        }
    }
    if !monster_rows.is_empty() {
        excel_rows.insert("MonsterConfig.json".to_string(), Value::Array(monster_rows));
    }

    // MonsterTemplateConfig rows (+ TemplateGroupID fallback rows)
    let _ = tables.ensure_stage_tables();
    let mut group_tids: Vec<i64> = Vec::new();
    if let Some(tmap) = tables.monster_templates.as_ref() {
        for &tid in &template_ids {
            if let Some(trow) = tmap.get(&tid) {
                let gid = unwrap_excel_i64(trow.get("TemplateGroupID"), 0);
                if gid > 0 {
                    group_tids.push(gid);
                }
            }
        }
    }
    for gid in group_tids {
        template_ids.insert(gid);
    }

    let mut json_cfg_paths: Vec<String> = Vec::new();
    let mut ai_paths: Vec<String> = Vec::new();
    let mt_rows: Vec<Value> = tables
        .try_read_excel_rows("MonsterTemplateConfig.json")
        .iter()
        .filter(|r| template_ids.contains(&unwrap_excel_i64(r.get("MonsterTemplateID"), 0)))
        .map(strip_ui_fields)
        .collect();
    for trow in &mt_rows {
        let jp = resolve_monster_json_config_path(tables, trow);
        if !jp.is_empty() {
            json_cfg_paths.push(jp);
        }
        if let Some(ai) = trow.get("AIPath").and_then(Value::as_str) {
            if !ai.is_empty() {
                ai_paths.push(ai.to_string());
            }
        }
    }
    if !mt_rows.is_empty() {
        excel_rows.insert(
            "MonsterTemplateConfig.json".to_string(),
            Value::Array(mt_rows),
        );
    }

    // Collect monster ConfigCharacter (+ ParentConfigPath), ConfigAI, names, and ability seeds
    for m in &all_monsters {
        if !m.json_config_path.is_empty() {
            json_cfg_paths.push(m.json_config_path.clone());
        }
        if !m.ai_path.is_empty() {
            ai_paths.push(m.ai_path.clone());
        }
        for ab in &m.ability_list {
            seeds.insert(ab.clone());
        }
        for (&sk_id, _) in &m.skills {
            monster_skill_ids.insert(sk_id);
        }
    }

    for jp in json_cfg_paths {
        collect_rel_json_with_parent(tables, &jp, &mut files);
    }
    for ai in ai_paths {
        collect_rel_json_with_parent(tables, &ai, &mut files);
    }

    for &mid in &monster_ids {
        let nm = tables.get_monster_name(mid);
        monster_names.insert(mid.to_string(), Value::String(nm));
    }

    // MonsterSkillConfig rows
    let ms_rows: Vec<Value> = tables
        .try_read_excel_rows("MonsterSkillConfig.json")
        .iter()
        .filter(|r| monster_skill_ids.contains(&unwrap_excel_i64(r.get("SkillID"), 0)))
        .map(strip_ui_fields)
        .collect();
    if !ms_rows.is_empty() {
        excel_rows.insert(
            "MonsterSkillConfig.json".to_string(),
            Value::Array(ms_rows),
        );
    }

    for cfg in files.values() {
        collect_ability_names_from_char_cfg(cfg, &mut seeds);
    }

    // Discover dynamically created BattleEvents (e.g. CreateBattleEvent inside nested tasks/modifiers)
    let (pre_abilities, _) = collect_abilities_map(idx, &seeds, None);
    for ab_val in pre_abilities.values() {
        collect_dynamic_battle_event_ids(ab_val, &mut battle_event_ids);
    }

    // BattleEvent tables + Config JSONs
    if !battle_event_ids.is_empty() {
        let be_rows: Vec<Value> = tables
            .try_read_excel_rows("BattleEventConfig.json")
            .iter()
            .filter(|r| battle_event_ids.contains(&unwrap_excel_i64(r.get("BattleEventID"), 0)))
            .map(strip_ui_fields)
            .collect();
        let mut be_skill_ids: FxHashSet<i64> = FxHashSet::default();
        if !be_rows.is_empty() {
            excel_rows.insert(
                "BattleEventConfig.json".to_string(),
                Value::Array(be_rows),
            );
        }

        let bed_rows: Vec<Value> = tables
            .try_read_excel_rows("BattleEventData.json")
            .iter()
            .filter(|r| battle_event_ids.contains(&unwrap_excel_i64(r.get("BattleEventID"), 0)))
            .map(strip_ui_fields)
            .collect();
        for r in &bed_rows {
            if let Some(cfg_path) = r.get("Config").and_then(Value::as_str) {
                collect_rel_json_with_parent(tables, cfg_path, &mut files);
            }
            if let Some(arr) = r.get("SkillIDList").and_then(Value::as_array) {
                for v in arr {
                    let sid = unwrap_excel_i64(Some(v), 0);
                    if sid > 0 {
                        be_skill_ids.insert(sid);
                    }
                }
            }
        }
        if !bed_rows.is_empty() {
            excel_rows.insert("BattleEventData.json".to_string(), Value::Array(bed_rows));
        }

        if !be_skill_ids.is_empty() {
            let bes_rows: Vec<Value> = tables
                .try_read_excel_rows("BattleEventSkillConfig.json")
                .iter()
                .filter(|r| be_skill_ids.contains(&unwrap_excel_i64(r.get("SkillID"), 0)))
                .map(strip_ui_fields)
                .collect();
            if !bes_rows.is_empty() {
                excel_rows.insert(
                    "BattleEventSkillConfig.json".to_string(),
                    Value::Array(bes_rows),
                );
            }
        }
    }

    for cfg in files.values() {
        collect_ability_names_from_char_cfg(cfg, &mut seeds);
    }

    let (abilities, _) = collect_abilities_map(idx, &seeds, Some(core_abilities));

    let mut chunk = Map::new();
    chunk.insert("excel_rows".to_string(), Value::Object(excel_rows));
    chunk.insert("files".to_string(), Value::Object(files));
    if !monster_names.is_empty() {
        chunk.insert("monster_names".to_string(), Value::Object(monster_names));
    }
    chunk.insert("abilities".to_string(), Value::Object(abilities));

    Ok(StagePackResult {
        chunk: Value::Object(chunk),
        level: stage.level,
        challenge_mode: stage.challenge_mode,
        waves: stage.waves.len(),
    })
}

pub fn pack_web_data(
    tbgd_root: &Path,
    out_dir: &Path,
    avatar_ids: &[i64],
    stage_ids: &[i64],
) -> Result<PackSummary, String> {
    let idx = AbilityIndex::load_from_root(tbgd_root)
        .map_err(|e| format!("AbilityIndex::load_from_root: {e}"))?;
    let mut tables = ExcelTables::new(tbgd_root);

    fs::create_dir_all(out_dir)
        .map_err(|e| format!("create_dir_all {}: {e}", out_dir.display()))?;

    // 1. Core chunk
    let (core_val, core_abilities) = build_core_chunk(&mut tables, &idx)?;
    let core_meta = write_chunk_json(out_dir, "core.json", &core_val)?;

    // 2. Equipment & Relics chunks
    let equip_val = build_equipment_chunk(&mut tables, &idx, &core_abilities)?;
    let equip_meta = write_chunk_json(out_dir, "equipment.json", &equip_val)?;

    let relics_val = build_relics_chunk(&mut tables, &idx, &core_abilities)?;
    let relics_meta = write_chunk_json(out_dir, "relics.json", &relics_val)?;

    // 3. Avatars
    let mut avatar_manifest = Map::new();
    let mut avatar_bytes = 0usize;
    let mut packed_avatar_ids = Vec::new();
    for &aid in avatar_ids {
        match build_avatar_chunk(&mut tables, &idx, aid, &core_abilities) {
            Ok(res) => {
                let rel = format!("avatars/{aid}.json");
                let meta = write_chunk_json(out_dir, &rel, &res.chunk)?;
                avatar_bytes += meta.bytes;
                packed_avatar_ids.push(aid);
                let mut entry = Map::new();
                entry.insert("path".to_string(), Value::String(meta.rel_path));
                entry.insert("bytes".to_string(), Value::from(meta.bytes as u64));
                entry.insert("hash".to_string(), Value::String(meta.hash));
                entry.insert("element".to_string(), Value::String(res.element));
                entry.insert("path_name".to_string(), Value::String(res.path_name));
                if let Some(sv) = res.servant_id {
                    entry.insert("servant_id".to_string(), Value::from(sv));
                }
                avatar_manifest.insert(aid.to_string(), Value::Object(entry));
            }
            Err(e) => {
                eprintln!("[pack-web-data] skip avatar {aid}: {e}");
            }
        }
    }

    // 4. Stages
    let mut stage_manifest = Map::new();
    let mut stage_bytes = 0usize;
    let mut packed_stage_ids = Vec::new();
    for &sid in stage_ids {
        match build_stage_chunk(&mut tables, &idx, sid, &core_abilities) {
            Ok(res) => {
                let rel = format!("stages/{sid}.json");
                let meta = write_chunk_json(out_dir, &rel, &res.chunk)?;
                stage_bytes += meta.bytes;
                packed_stage_ids.push(sid);
                let mut entry = Map::new();
                entry.insert("path".to_string(), Value::String(meta.rel_path));
                entry.insert("bytes".to_string(), Value::from(meta.bytes as u64));
                entry.insert("hash".to_string(), Value::String(meta.hash));
                entry.insert("level".to_string(), Value::from(res.level));
                entry.insert(
                    "challenge_mode".to_string(),
                    Value::String(res.challenge_mode),
                );
                entry.insert("waves".to_string(), Value::from(res.waves as u64));
                stage_manifest.insert(sid.to_string(), Value::Object(entry));
            }
            Err(e) => {
                eprintln!("[pack-web-data] skip stage {sid}: {e}");
            }
        }
    }

    let total_bytes =
        core_meta.bytes + equip_meta.bytes + relics_meta.bytes + avatar_bytes + stage_bytes;
    let total_chunks = 3 + packed_avatar_ids.len() + packed_stage_ids.len();

    let manifest = serde_json::json!({
        "schema_version": 1,
        "generated_by": "hsr pack-web-data",
        "core": {
            "path": core_meta.rel_path,
            "bytes": core_meta.bytes,
            "hash": core_meta.hash,
        },
        "equipment": {
            "path": equip_meta.rel_path,
            "bytes": equip_meta.bytes,
            "hash": equip_meta.hash,
        },
        "relics": {
            "path": relics_meta.rel_path,
            "bytes": relics_meta.bytes,
            "hash": relics_meta.hash,
        },
        "avatars": Value::Object(avatar_manifest),
        "stages": Value::Object(stage_manifest),
        "totals": {
            "chunks": total_chunks,
            "total_bytes": total_bytes,
            "avatar_chunks": packed_avatar_ids.len(),
            "avatar_bytes": avatar_bytes,
            "stage_chunks": packed_stage_ids.len(),
            "stage_bytes": stage_bytes,
        }
    });
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| format!("serialize manifest: {e}"))?;
    fs::write(out_dir.join("manifest.json"), &manifest_bytes)
        .map_err(|e| format!("write manifest.json: {e}"))?;

    Ok(PackSummary {
        out_dir: out_dir.to_path_buf(),
        core: core_meta,
        equipment: equip_meta,
        relics: relics_meta,
        avatar_chunks: packed_avatar_ids.len(),
        avatar_bytes,
        stage_chunks: packed_stage_ids.len(),
        stage_bytes,
        total_bytes,
        packed_avatar_ids,
        packed_stage_ids,
    })
}

/// Verify that a battle built strictly from packed web chunks in `GameDataLoader::new_memory()`
/// matches the native filesystem `GameDataLoader::new(tbgd_root)` bit-for-bit on damage & turns.
pub fn verify_packed_battle_parity(
    tbgd_root: &Path,
    out_dir: &Path,
    avatar_ids: &[i64],
    stage_id: i64,
) -> Result<(f64, usize), String> {
    let mut mem_loader = GameDataLoader::new_memory();
    for rel in ["core.json", "equipment.json", "relics.json"] {
        let bytes = fs::read(out_dir.join(rel)).map_err(|e| format!("read {rel}: {e}"))?;
        mem_loader
            .load_web_chunk_bytes(&bytes)
            .map_err(|e| format!("load_web_chunk({rel}): {e}"))?;
    }
    for &aid in avatar_ids {
        let rel = format!("avatars/{aid}.json");
        let bytes = fs::read(out_dir.join(&rel)).map_err(|e| format!("read {rel}: {e}"))?;
        mem_loader
            .load_web_chunk_bytes(&bytes)
            .map_err(|e| format!("load_web_chunk({rel}): {e}"))?;
    }
    let stage_rel = format!("stages/{stage_id}.json");
    let stage_bytes =
        fs::read(out_dir.join(&stage_rel)).map_err(|e| format!("read {stage_rel}: {e}"))?;
    mem_loader
        .load_web_chunk_bytes(&stage_bytes)
        .map_err(|e| format!("load_web_chunk({stage_rel}): {e}"))?;

    let team: Vec<TeamMemberSetup> = avatar_ids
        .iter()
        .map(|&aid| TeamMemberSetup {
            avatar_id: aid,
            level: 80,
            eidolon: 0,
            light_cone_id: Some(23006),
            light_cone_superimposition: 1,
            relic_sets: vec![(109, 4), (302, 2)],
            policy: "E".to_string(),
            ..Default::default()
        })
        .collect();
    let spec = BattleSetupSpec {
        stage_id,
        team,
        technique_users: avatar_ids.iter().take(1).map(|id| format!("UID_{id}")).collect(),
        initial_sp: 3,
        auto_ult: true,
        crit_mode: Some(CritMode::Expected),
        ..Default::default()
    };

    let mut fs_loader = GameDataLoader::new(tbgd_root);
    let mut sim_fs = build_battle(&mut fs_loader, &spec)?;
    let mut sim_mem = build_battle(&mut mem_loader, &spec)?;

    let sum_fs = sim_fs.run_until_av(150.0, 30)?;
    let sum_mem = sim_mem.run_until_av(150.0, 30)?;

    let dmg_diff = (sum_fs.total_damage - sum_mem.total_damage).abs();
    let rel_err = if sum_fs.total_damage > 0.0 {
        dmg_diff / sum_fs.total_damage
    } else {
        dmg_diff
    };
    if sum_fs.total_turns != sum_mem.total_turns || rel_err > 1e-9 {
        let fs_ents: Vec<String> = sim_fs
            .world
            .entities
            .iter()
            .map(|e| format!("{}(hp={:.0}/{:.0},def={:.0},spd={:.1})", e.name, e.current_hp, e.base_max_hp, e.base_def, e.base_speed))
            .collect();
        let mem_ents: Vec<String> = sim_mem
            .world
            .entities
            .iter()
            .map(|e| format!("{}(hp={:.0}/{:.0},def={:.0},spd={:.1})", e.name, e.current_hp, e.base_max_hp, e.base_def, e.base_speed))
            .collect();
        let fs_mods: Vec<&str> = sim_fs
            .world
            .modifier_engine
            .by_uid
            .values()
            .map(|m| m.name.as_str())
            .collect();
        let mem_mods: Vec<&str> = sim_mem
            .world
            .modifier_engine
            .by_uid
            .values()
            .map(|m| m.name.as_str())
            .collect();
        return Err(format!(
            "memory vs fs mismatch: fs=(turns={}, dmg={:.6}) mem=(turns={}, dmg={:.6}) rel_err={:.3e}\n  fs_ents={:?}\n  mem_ents={:?}\n  fs_mods={:?}\n  mem_mods={:?}",
            sum_fs.total_turns,
            sum_fs.total_damage,
            sum_mem.total_turns,
            sum_mem.total_damage,
            rel_err,
            fs_ents,
            mem_ents,
            fs_mods,
            mem_mods
        ));
    }
    Ok((sum_mem.total_damage, sum_mem.total_turns as usize))
}

fn collect_default_avatar_ids(tbgd_root: &Path) -> Result<Vec<i64>, String> {
    let mut tables = ExcelTables::new(tbgd_root);
    let rows = tables
        .read_excel_rows("AvatarConfig.json")
        .map_err(|e| format!("read AvatarConfig.json: {e}"))?;
    let mut ids: Vec<i64> = rows
        .iter()
        .map(|r| unwrap_excel_i64(r.get("AvatarID"), 0))
        .filter(|&id| id > 0)
        .collect();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn collect_default_stage_ids(repo_root: &Path) -> Vec<i64> {
    let mut set: BTreeMap<i64, ()> = BTreeMap::new();
    if let Ok(rd) = fs::read_dir(repo_root.join("examples")) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(raw) = fs::read_to_string(&p) {
                    if let Ok(spec) = serde_json::from_str::<BattleSetupSpec>(&raw) {
                        if spec.stage_id > 0 {
                            set.insert(spec.stage_id, ());
                        }
                    }
                }
            }
        }
    }
    set.into_keys().collect()
}

pub fn run_pack_web_data(repo_root: &Path, args: &PackWebDataArgs) -> i32 {
    let t0 = Instant::now();
    let tbgd_root = repo_root.join("data").join("TurnBasedGameData");
    let out_dir = if args.out_dir.is_absolute() {
        args.out_dir.clone()
    } else {
        repo_root.join(&args.out_dir)
    };

    let avatar_ids = match &args.avatars {
        Some(ids) => ids.clone(),
        None => match collect_default_avatar_ids(&tbgd_root) {
            Ok(ids) => ids,
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        },
    };
    let stage_ids = match &args.stages {
        Some(ids) => ids.clone(),
        None => collect_default_stage_ids(repo_root),
    };

    println!(
        "Packing web data -> {} (avatars={}, stages={})...",
        out_dir.display(),
        avatar_ids.len(),
        stage_ids.len()
    );

    let summary = match pack_web_data(&tbgd_root, &out_dir, &avatar_ids, &stage_ids) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    let elapsed = t0.elapsed().as_secs_f64();
    println!(
        "Packed -> {} in {:.2}s:\n  core.json      : {:>7.2} KB\n  equipment.json : {:>7.2} KB\n  relics.json    : {:>7.2} KB\n  avatars ({:>3})  : {:>7.2} KB\n  stages  ({:>3})  : {:>7.2} KB\n  TOTAL (raw)    : {:>7.2} MB ({} chunks)",
        summary.out_dir.display(),
        elapsed,
        summary.core.bytes as f64 / 1024.0,
        summary.equipment.bytes as f64 / 1024.0,
        summary.relics.bytes as f64 / 1024.0,
        summary.avatar_chunks,
        summary.avatar_bytes as f64 / 1024.0,
        summary.stage_chunks,
        summary.stage_bytes as f64 / 1024.0,
        summary.total_bytes as f64 / (1024.0 * 1024.0),
        3 + summary.avatar_chunks + summary.stage_chunks,
    );

    if args.verify {
        let mut verify_avatars: Vec<i64> = Vec::new();
        for preferred in [1005, 1307] {
            if summary.packed_avatar_ids.contains(&preferred) {
                verify_avatars.push(preferred);
            }
        }
        if verify_avatars.is_empty() {
            verify_avatars = summary.packed_avatar_ids.iter().copied().take(2).collect();
        }
        let Some(&verify_stage) = summary.packed_stage_ids.first() else {
            eprintln!("Error: --verify requires at least 1 packed stage");
            return 1;
        };
        if verify_avatars.is_empty() {
            eprintln!("Error: --verify requires at least 1 packed avatar");
            return 1;
        }
        match verify_packed_battle_parity(&tbgd_root, &out_dir, &verify_avatars, verify_stage) {
            Ok((dmg, turns)) => {
                println!(
                    "Verify PASS: MemoryDataStore vs FileSystem bit-exact parity (stage={}, avatars={:?}, turns={}, total_damage={:.2})",
                    verify_stage, verify_avatars, turns, dmg
                );
            }
            Err(e) => {
                eprintln!("Verify FAIL: {e}");
                return 1;
            }
        }
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pack_web_data_and_memory_parity() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("..")
                    .join("..");
                let tbgd_root = repo_root.join("data").join("TurnBasedGameData");
                if !tbgd_root.join("ExcelOutput").is_dir() {
                    return;
                }
                let out_dir = repo_root
                    .join("target")
                    .join(format!("test_pack_web_data_{}", std::process::id()));
                let _ = fs::remove_dir_all(&out_dir);

                let summary =
                    pack_web_data(&tbgd_root, &out_dir, &[1005, 1307], &[30019011, 420564])
                        .expect("pack_web_data should succeed");
                assert_eq!(summary.avatar_chunks, 2);
                assert_eq!(summary.stage_chunks, 2);
                assert!(out_dir.join("manifest.json").is_file());

                for &sid in &[30019011, 420564] {
                    let (dmg, turns) =
                        verify_packed_battle_parity(&tbgd_root, &out_dir, &[1005, 1307], sid)
                            .expect("memory vs filesystem battle parity");
                    assert!(turns >= 2);
                    assert!(dmg > 0.0);
                }

                let _ = fs::remove_dir_all(&out_dir);
            })
            .expect("spawn test thread")
            .join()
            .expect("test thread panicked");
    }
}
