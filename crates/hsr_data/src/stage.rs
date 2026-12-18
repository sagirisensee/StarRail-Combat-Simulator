//! Stage, Wave, Monster, BattleEvent, Invasion, and Enemy AI compilation.

use crate::ability_index::AbilityIndex;
use crate::excel::{
    dotnet_hash, normalize_element, snap_rational_base, unwrap_excel_f64, unwrap_excel_i64,
    ExcelTables,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::io;
use std::path::Path;

const ALL_DAMAGE_TYPES: &[&str] = &[
    "Physical",
    "Fire",
    "Ice",
    "Lightning",
    "Wind",
    "Quantum",
    "Imaginary",
];

#[derive(Debug, Clone)]
pub struct HardLevelCurveSpec {
    pub hard_level_group: i64,
    pub level: i64,
    pub hp_ratio: f64,
    pub atk_ratio: f64,
    pub def_ratio: f64,
    pub speed_ratio: f64,
    pub stance_ratio: f64,
    pub status_probability: f64,
    pub status_resistance: f64,
}

#[derive(Debug, Clone)]
pub struct EliteGroupSpec {
    pub elite_group: i64,
    pub hp_ratio: f64,
    pub atk_ratio: f64,
    pub def_ratio: f64,
    pub speed_ratio: f64,
    pub stance_ratio: f64,
}

impl Default for EliteGroupSpec {
    fn default() -> Self {
        Self {
            elite_group: 0,
            hp_ratio: 1.0,
            atk_ratio: 1.0,
            def_ratio: 1.0,
            speed_ratio: 1.0,
            stance_ratio: 1.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompiledMonsterSkillSpec {
    pub skill_id: i64,
    pub trigger_key: String,
    pub damage_type: Option<String>,
    pub attack_type: Option<String>,
    pub sp_hit_base: f64,
    pub base_params: Vec<f64>,
    pub effective_params: Vec<f64>,
    pub is_passive: bool,
    pub is_blast: bool,
    pub is_aoe: bool,
    pub hit_count: usize,
    pub delay_ratio: f64,
    pub target_type: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompiledMonsterPhaseSpec {
    pub phase_num: i64,
    pub max_hp_multiplier: f64,
    pub max_hp: f64,
    pub raw_max_hp: f64,
    pub stance_multiplier: f64,
    pub max_toughness: f64,
}

#[derive(Debug, Clone)]
pub struct CompiledBattleEventSpec {
    pub battle_event_id: i64,
    pub name: String,
    pub team: String,
    pub event_sub_type: String,
    pub ability_list: Vec<String>,
    pub override_properties: FxHashMap<String, f64>,
    pub base_speed: f64,
    pub hard_level_scaling: bool,
    pub effective_speed: f64,
    pub param_list: Vec<f64>,
}

#[derive(Debug, Clone)]
pub struct CompiledMonsterSpec {
    pub monster_id: i64,
    pub monster_template_id: i64,
    pub name: String,
    pub rank: String,
    pub level: i64,
    pub hard_level_group: i64,
    pub elite_group: i64,
    pub initial_delay_ratio: f64,
    pub initial_distance: f64,
    pub stance_count: i64,
    pub hp: f64,
    pub raw_hp: f64,
    pub atk: f64,
    pub def_: f64,
    pub speed: f64,
    pub toughness: f64,
    pub status_probability: f64,
    pub status_resistance: f64,
    pub weaknesses: Vec<String>,
    pub damage_res: FxHashMap<String, f64>,
    pub debuff_resist: FxHashMap<String, f64>,
    pub max_phase: usize,
    pub phases: Vec<CompiledMonsterPhaseSpec>,
    pub skills: FxHashMap<i64, CompiledMonsterSkillSpec>,
    pub skills_by_key: FxHashMap<String, CompiledMonsterSkillSpec>,
    pub summon_ids: Vec<i64>,
    pub custom_values: FxHashMap<String, Value>,
    pub json_config_path: String,
    pub ai_path: String,
    pub ability_list: Vec<String>,
    pub battle_events: Vec<CompiledBattleEventSpec>,
    pub custom_value_tags: Vec<String>,
    pub override_ai_skill_sequence: Vec<i32>,
}

#[derive(Debug, Clone)]
pub struct CompiledWaveSpec {
    pub wave_index: usize,
    pub monster_ids: Vec<i64>,
    pub monsters: Vec<CompiledMonsterSpec>,
    pub elite_group: i64,
    pub infinite_wave_id: Option<i64>,
    pub max_monster_count: Option<i64>,
    pub max_teammate_count: Option<i64>,
    pub wave_ability: Option<String>,
    pub wave_ability_params: Vec<f64>,
    pub clear_previous_ability: bool,
    pub summon_monsters: FxHashMap<i64, CompiledMonsterSpec>,
}

#[derive(Debug, Clone)]
pub struct CompiledStageSpec {
    pub stage_id: i64,
    pub stage_type: String,
    pub level: i64,
    pub hard_level_group: i64,
    pub default_elite_group: i64,
    pub hard_level_curve: HardLevelCurveSpec,
    pub is_elite_battle: bool,
    pub stage_infinite_group_id: Option<i64>,
    pub stage_config_data: FxHashMap<String, String>,
    pub waves: Vec<CompiledWaveSpec>,
    pub battle_events: Vec<CompiledBattleEventSpec>,
    pub summon_monsters: FxHashMap<i64, CompiledMonsterSpec>,
    pub stage_affix_abilities: Vec<(String, Vec<f64>)>,
    pub challenge_mode: String,
    pub has_cycle_aha_extra_turn: bool,
}

#[derive(Debug, Clone)]
pub struct StageInvasionInfo {
    pub invasion_id: i64,
    pub maze_buff_id: i64,
    pub monster_params: Vec<f64>,
    pub monster_rules: FxHashMap<i64, Vec<bool>>,
}

pub fn get_hard_level_curve(
    tables: &mut ExcelTables,
    hard_level_group: i64,
    level: i64,
) -> io::Result<HardLevelCurveSpec> {
    tables.ensure_stage_tables()?;
    let row = tables
        .hard_level_groups
        .as_ref()
        .unwrap()
        .get(&(hard_level_group, level))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("HardLevelGroup ({hard_level_group}, {level}) not found"),
            )
        })?;
    Ok(HardLevelCurveSpec {
        hard_level_group,
        level,
        hp_ratio: unwrap_excel_f64(row.get("HPRatio"), 1.0),
        atk_ratio: unwrap_excel_f64(row.get("AttackRatio"), 1.0),
        def_ratio: unwrap_excel_f64(row.get("DefenceRatio"), 1.0),
        speed_ratio: unwrap_excel_f64(row.get("SpeedRatio"), 1.0),
        stance_ratio: unwrap_excel_f64(row.get("StanceRatio"), 1.0),
        status_probability: unwrap_excel_f64(row.get("StatusProbability"), 0.0),
        status_resistance: unwrap_excel_f64(row.get("StatusResistance"), 0.0),
    })
}

pub fn get_elite_group(
    tables: &mut ExcelTables,
    elite_group_id: i64,
    prefer_infinite: bool,
) -> io::Result<EliteGroupSpec> {
    if elite_group_id <= 0 {
        return Ok(EliteGroupSpec::default());
    }
    tables.ensure_stage_tables()?;
    let eg = tables.elite_groups.as_ref().unwrap();
    let ieg = tables.infinite_elite_groups.as_ref().unwrap();
    let row = if prefer_infinite {
        ieg.get(&elite_group_id).or_else(|| eg.get(&elite_group_id))
    } else {
        eg.get(&elite_group_id).or_else(|| ieg.get(&elite_group_id))
    };
    let Some(r) = row else {
        return Ok(EliteGroupSpec {
            elite_group: elite_group_id,
            ..Default::default()
        });
    };
    Ok(EliteGroupSpec {
        elite_group: elite_group_id,
        hp_ratio: unwrap_excel_f64(r.get("HPRatio"), 1.0),
        atk_ratio: unwrap_excel_f64(r.get("AttackRatio"), 1.0),
        def_ratio: unwrap_excel_f64(r.get("DefenceRatio"), 1.0),
        speed_ratio: unwrap_excel_f64(r.get("SpeedRatio"), 1.0),
        stance_ratio: unwrap_excel_f64(r.get("StanceRatio"), 1.0),
    })
}

pub fn resolve_monster_json_config_path(tables: &ExcelTables, trow: &Value) -> String {
    let json_path = trow
        .get("JsonConfig")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !json_path.is_empty() && tables.has_rel_file(&json_path) {
        return json_path;
    }
    let group_id = unwrap_excel_i64(trow.get("TemplateGroupID"), 0);
    if group_id > 0 {
        if let Some(tmap) = tables.monster_templates.as_ref() {
            if let Some(gtrow) = tmap.get(&group_id) {
                let fb = gtrow
                    .get("JsonConfig")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !fb.is_empty() && tables.has_rel_file(&fb) {
                    return fb;
                }
            }
        }
    }
    json_path
}

pub fn load_char_config_with_parent(
    tables: &mut ExcelTables,
    rel_path: &str,
) -> io::Result<Value> {
    if rel_path.is_empty() || !tables.has_rel_file(rel_path) {
        return Ok(Value::Object(Map::new()));
    }
    let raw = tables.read_rel_json(rel_path)?.clone();
    let parent = raw
        .get("ParentConfigPath")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !parent.is_empty() && parent != rel_path {
        let mut merged = load_char_config_with_parent(tables, &parent)?
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let Some(raw_obj) = raw.as_object() {
            for (k, v) in raw_obj {
                merged.insert(k.clone(), v.clone());
            }
        }
        Ok(Value::Object(merged))
    } else {
        Ok(raw)
    }
}

pub fn compile_battle_event(
    tables: &mut ExcelTables,
    battle_event_id: i64,
    curve: Option<&HardLevelCurveSpec>,
) -> io::Result<CompiledBattleEventSpec> {
    tables.ensure_stage_tables()?;
    let row = tables
        .battle_events
        .as_ref()
        .unwrap()
        .get(&battle_event_id)
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("BattleEventID {battle_event_id} not found"),
            )
        })?;
    let mut overrides = FxHashMap::default();
    if let Some(arr) = row.get("OverrideProperty").and_then(Value::as_array) {
        for item in arr {
            if let Some(pt) = item.get("PropertyType").and_then(Value::as_str) {
                overrides.insert(pt.to_string(), unwrap_excel_f64(item.get("Value"), 0.0));
            }
        }
    }
    let base_speed = if row.get("Speed").is_some() {
        unwrap_excel_f64(row.get("Speed"), 0.0)
    } else if let Some(&bs) = overrides.get("BaseSpeed") {
        bs
    } else {
        0.0
    };
    let hard_flag = row
        .get("HardLevel")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let eff_speed = if hard_flag && overrides.contains_key("BaseSpeed") {
        if let Some(c) = curve {
            base_speed * c.speed_ratio
        } else {
            base_speed
        }
    } else {
        base_speed
    };
    let ability_list = row
        .get("AbilityList")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let param_list = row
        .get("ParamList")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
        .unwrap_or_default();

    Ok(CompiledBattleEventSpec {
        battle_event_id,
        name: row
            .get("BattleEventName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        team: row
            .get("Team")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        event_sub_type: row
            .get("EventSubType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        ability_list,
        override_properties: overrides,
        base_speed,
        hard_level_scaling: hard_flag,
        effective_speed: eff_speed,
        param_list,
    })
}

fn eval_simple_dynamic_float(ratio_cfg: &Value, resolver: &dyn Fn(i32) -> f64, default: f64) -> f64 {
    let Some(obj) = ratio_cfg.as_object() else {
        return default;
    };
    if !obj
        .get("IsDynamic")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let v = unwrap_excel_f64(obj.get("FixedValue"), default);
        return if v > 0.0 { v } else { default };
    }
    let Some(pe) = obj.get("PostfixExpr").and_then(Value::as_object) else {
        return default;
    };
    let b64 = pe.get("OpCodes").and_then(Value::as_str).unwrap_or("");
    let ops = decode_base64(b64);
    let fixed: Vec<f64> = pe
        .get("FixedValues")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| unwrap_excel_f64(Some(v), 0.0)).collect())
        .unwrap_or_default();
    let hashes: Vec<i32> = pe
        .get("DynamicHashes")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).map(|x| x as i32).collect())
        .unwrap_or_default();

    if ops.is_empty() {
        return default;
    }
    let mut stack = Vec::with_capacity(16);
    let mut i = 0;
    let legacy = ops.last() == Some(&10);
    while i < ops.len() {
        let op = ops[i];
        match op {
            0 => {
                if i + 1 >= ops.len() {
                    break;
                }
                let idx = ops[i + 1] as usize;
                stack.push(fixed.get(idx).copied().unwrap_or(0.0));
                i += 2;
            }
            1 => {
                if i + 1 >= ops.len() {
                    break;
                }
                let idx = ops[i + 1] as usize;
                let v = hashes.get(idx).map(|&h| resolver(h)).unwrap_or(0.0);
                stack.push(v);
                i += 2;
            }
            2 | 3 | 4 | 5 => {
                let b = stack.pop().unwrap_or(0.0);
                let a = stack.pop().unwrap_or(0.0);
                let res = match op {
                    2 => a + b,
                    3 => a - b,
                    4 => a * b,
                    5 => {
                        if b != 0.0 {
                            a / b
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                };
                stack.push(res);
                i += 1;
            }
            7 if legacy => {
                let a = stack.pop().unwrap_or(0.0);
                stack.push(-a);
                i += 1;
            }
            14 if !legacy => {
                let a = stack.pop().unwrap_or(0.0);
                stack.push(-a);
                i += 1;
            }
            10 if legacy => break,
            17 if !legacy => break,
            _ => {
                return default;
            }
        }
    }
    let val = stack.pop().unwrap_or(default);
    if val > 0.0 {
        val
    } else {
        default
    }
}

fn decode_base64(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => return Vec::new(),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

pub fn compile_monster(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    monster_id: i64,
    level: i64,
    stage_hard_level_group: Option<i64>,
    stage_elite_group: Option<i64>,
    prefer_infinite_elite: bool,
) -> io::Result<CompiledMonsterSpec> {
    tables.ensure_stage_tables()?;
    let mrow = tables
        .monsters
        .as_ref()
        .unwrap()
        .get(&monster_id)
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("MonsterID {monster_id} not found"),
            )
        })?;
    let template_id = unwrap_excel_i64(mrow.get("MonsterTemplateID"), 0);
    let trow = tables
        .monster_templates
        .as_ref()
        .unwrap()
        .get(&template_id)
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("MonsterTemplateID {template_id} not found"),
            )
        })?;

    let hard_group_id =
        stage_hard_level_group.unwrap_or_else(|| unwrap_excel_i64(mrow.get("HardLevelGroup"), 1));
    let curve = get_hard_level_curve(tables, hard_group_id, level)?;

    let monster_eg_id = unwrap_excel_i64(mrow.get("EliteGroup"), 1);
    let monster_eg = get_elite_group(tables, monster_eg_id, false)?;
    let (effective_eg_id, eg_hp, eg_atk, eg_def, eg_spd, eg_stance) =
        if let Some(seg_id) = stage_elite_group.filter(|&x| x > 0) {
            let seg = get_elite_group(tables, seg_id, prefer_infinite_elite)?;
            (
                seg_id,
                seg.hp_ratio * monster_eg.hp_ratio,
                seg.atk_ratio * monster_eg.atk_ratio,
                seg.def_ratio * monster_eg.def_ratio,
                seg.speed_ratio * monster_eg.speed_ratio,
                seg.stance_ratio * monster_eg.stance_ratio,
            )
        } else {
            (
                monster_eg_id,
                monster_eg.hp_ratio,
                monster_eg.atk_ratio,
                monster_eg.def_ratio,
                monster_eg.speed_ratio,
                monster_eg.stance_ratio,
            )
        };

    let hp_base = unwrap_excel_f64(trow.get("HPBase"), 0.0);
    let atk_base = unwrap_excel_f64(trow.get("AttackBase"), 0.0);
    let def_base = unwrap_excel_f64(trow.get("DefenceBase"), 0.0);
    let speed_base = unwrap_excel_f64(trow.get("SpeedBase"), 0.0);
    let stance_base = unwrap_excel_f64(trow.get("StanceBase"), 0.0);
    let status_res_base = unwrap_excel_f64(trow.get("StatusResistanceBase"), 0.0);
    let initial_delay_ratio = unwrap_excel_f64(trow.get("InitialDelayRatio"), 0.0);
    let initial_distance = 10000.0 * initial_delay_ratio;

    let hp_mod = unwrap_excel_f64(mrow.get("HPModifyRatio"), 1.0);
    let atk_mod = unwrap_excel_f64(mrow.get("AttackModifyRatio"), 1.0);
    let def_mod = unwrap_excel_f64(mrow.get("DefenceModifyRatio"), 1.0);
    let speed_mod = unwrap_excel_f64(mrow.get("SpeedModifyRatio"), 1.0);
    let stance_mod = unwrap_excel_f64(mrow.get("StanceModifyRatio"), 1.0);
    let speed_mod_val = unwrap_excel_f64(mrow.get("SpeedModifyValue"), 0.0);
    let stance_mod_val = unwrap_excel_f64(mrow.get("StanceModifyValue"), 0.0);

    let eff_hp_base = snap_rational_base(hp_base, hp_mod);
    let raw_hp = hp_base * hp_mod * curve.hp_ratio * eg_hp;
    let hp = eff_hp_base * curve.hp_ratio * eg_hp;
    let atk = atk_base * atk_mod * curve.atk_ratio * eg_atk;
    let def_ = def_base * def_mod * curve.def_ratio * eg_def;
    let speed = speed_base * speed_mod * curve.speed_ratio * eg_spd + speed_mod_val;
    let toughness = stance_base * stance_mod * curve.stance_ratio * eg_stance + stance_mod_val;

    let weaknesses: Vec<String> = mrow
        .get("StanceWeakList")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| normalize_element(s).to_string())
                .collect()
        })
        .unwrap_or_default();

    let mut damage_res: FxHashMap<String, f64> = ALL_DAMAGE_TYPES
        .iter()
        .map(|e| ((*e).to_string(), 0.0))
        .collect();
    if let Some(arr) = mrow.get("DamageTypeResistance").and_then(Value::as_array) {
        for item in arr {
            if let Some(dt) = item.get("DamageType").and_then(Value::as_str) {
                damage_res.insert(
                    normalize_element(dt).to_string(),
                    unwrap_excel_f64(item.get("Value"), 0.0),
                );
            }
        }
    }

    let mut debuff_resist = FxHashMap::default();
    if let Some(arr) = mrow.get("DebuffResist").and_then(Value::as_array) {
        for item in arr {
            if let Some(k) = item.get("Key").and_then(Value::as_str) {
                debuff_resist.insert(k.to_string(), unwrap_excel_f64(item.get("Value"), 0.0));
            }
        }
    }

    let mut override_map: FxHashMap<i64, Vec<f64>> = FxHashMap::default();
    if let Some(arr) = mrow.get("OverrideSkillParams").and_then(Value::as_array) {
        for ov in arr {
            let sid = unwrap_excel_i64(ov.get("BOKJJKFCFME").or_else(|| ov.get("SkillID")), 0);
            if sid > 0 {
                let plist = ov
                    .get("PBLPLDJKPEI")
                    .or_else(|| ov.get("ParamList"))
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), -1.0)).collect())
                    .unwrap_or_default();
                override_map.insert(sid, plist);
            }
        }
    }

    let json_config_path = resolve_monster_json_config_path(tables, &trow);
    let char_cfg = load_char_config_with_parent(tables, &json_config_path)?;

    let mut tinfo_by_key: FxHashMap<String, Option<String>> = FxHashMap::default();
    let mut blast_keys = FxHashSet::default();
    let mut aoe_keys = FxHashSet::default();
    if let Some(slist) = char_cfg.get("SkillList").and_then(Value::as_array) {
        for sk_cfg in slist {
            let sk_name = sk_cfg.get("Name").and_then(Value::as_str).unwrap_or("");
            if let Some(t_info) = sk_cfg.get("TargetInfo").and_then(Value::as_object) {
                let tt = t_info
                    .get("TargetType")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                tinfo_by_key.insert(sk_name.to_string(), tt);
                if t_info.get("SubTargetType").and_then(Value::as_str)
                    == Some("TargetAdjoinEntity")
                {
                    blast_keys.insert(sk_name.to_string());
                }
                if t_info.get("TargetType").and_then(Value::as_str) == Some("AllEnemy") {
                    aoe_keys.insert(sk_name.to_string());
                }
            }
        }
    }

    let mut skills = FxHashMap::default();
    let mut skills_by_key = FxHashMap::default();
    let m_skills = tables.monster_skills.as_ref().unwrap();
    if let Some(sids) = mrow.get("SkillList").and_then(Value::as_array) {
        for sid_v in sids {
            let sid = unwrap_excel_i64(Some(sid_v), 0);
            let Some(srow) = m_skills.get(&sid) else {
                continue;
            };
            let base_params: Vec<f64> = srow
                .get("ParamList")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
                .unwrap_or_default();
            let effective_params = if let Some(ov_vals) = override_map.get(&sid) {
                let mut eff = base_params.clone();
                for (idx, &v) in ov_vals.iter().enumerate() {
                    if idx < eff.len() && v != -1.0 {
                        eff[idx] = v;
                    }
                }
                eff
            } else {
                base_params.clone()
            };
            let tkey = srow
                .get("SkillTriggerKey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_aoe_sk = aoe_keys.contains(&tkey);
            let sk_tt = tinfo_by_key.get(&tkey).cloned().flatten();
            let spec = CompiledMonsterSkillSpec {
                skill_id: sid,
                trigger_key: tkey.clone(),
                damage_type: srow
                    .get("DamageType")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string()),
                attack_type: srow
                    .get("AttackType")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string()),
                sp_hit_base: unwrap_excel_f64(srow.get("SPHitBase"), 0.0),
                base_params,
                effective_params,
                is_passive: tkey.starts_with("Passive"),
                is_blast: !is_aoe_sk && blast_keys.contains(&tkey),
                is_aoe: is_aoe_sk,
                hit_count: 1,
                delay_ratio: unwrap_excel_f64(srow.get("DelayRatio"), 1.0),
                target_type: sk_tt,
            };
            skills.insert(sid, spec.clone());
            if !tkey.is_empty() {
                skills_by_key.insert(tkey, spec);
            }
        }
    }

    let dyn_floats = char_cfg
        .get("DynamicValues")
        .and_then(|d| d.get("Floats"))
        .and_then(Value::as_object);
    let dyn_resolver = |h: i32| -> f64 {
        let Some(df) = dyn_floats else {
            return 0.0;
        };
        let Some(entry) = df.get(&h.to_string()) else {
            return 0.0;
        };
        let Some(ri) = entry.get("ReadInfo") else {
            return 0.0;
        };
        if ri.get("Type").and_then(Value::as_str) == Some("SkillParam") {
            let tkey = ri.get("TriggerKey").and_then(Value::as_str).unwrap_or("");
            let idx = ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
            if let Some(sk) = skills_by_key.get(tkey) {
                return sk.effective_params.get(idx).copied().unwrap_or(1.0);
            }
        }
        0.0
    };

    let mut phases = Vec::new();
    if let Some(plist) = char_cfg.get("PhaseList").and_then(Value::as_array) {
        if !plist.is_empty() {
            for p_entry in plist {
                let pnum = unwrap_excel_i64(p_entry.get("PhaseNum"), phases.len() as i64 + 1);
                let ratio_mult = p_entry
                    .get("PhaseMaxHPRatio")
                    .map(|v| eval_simple_dynamic_float(v, &dyn_resolver, 1.0))
                    .unwrap_or(1.0);
                let stance_mult = p_entry
                    .get("PhaseStanceRatio")
                    .map(|v| eval_simple_dynamic_float(v, &dyn_resolver, 1.0))
                    .unwrap_or(1.0);
                phases.push(CompiledMonsterPhaseSpec {
                    phase_num: pnum,
                    max_hp_multiplier: ratio_mult,
                    max_hp: hp * ratio_mult,
                    raw_max_hp: raw_hp * ratio_mult,
                    stance_multiplier: stance_mult,
                    max_toughness: toughness * stance_mult,
                });
            }
        }
    }
    if phases.is_empty() {
        phases.push(CompiledMonsterPhaseSpec {
            phase_num: 1,
            max_hp_multiplier: 1.0,
            max_hp: hp,
            raw_max_hp: raw_hp,
            stance_multiplier: 1.0,
            max_toughness: toughness,
        });
    }

    let mut custom_values = FxHashMap::default();
    if let Some(arr) = mrow.get("CustomValues").and_then(Value::as_array) {
        for cv in arr {
            if let Some(k) = cv.get("BFLIFKBEOPJ").and_then(Value::as_str) {
                if let Some(v) = cv.get("MNDFOPKBHKP") {
                    custom_values.insert(k.to_string(), v.clone());
                }
            }
        }
    }
    if let Some(arr) = mrow.get("DynamicValues").and_then(Value::as_array) {
        for dv in arr {
            if let Some(k) = dv.get("BFLIFKBEOPJ").and_then(Value::as_str) {
                if !custom_values.contains_key(k) {
                    let v = unwrap_excel_f64(dv.get("MNDFOPKBHKP"), 0.0);
                    custom_values.insert(k.to_string(), json!(v));
                }
            }
        }
    }

    let mut summon_ids = Vec::new();
    if let Some(arr) = mrow.get("SummonIDList").and_then(Value::as_array) {
        for s_v in arr {
            let sid = unwrap_excel_i64(Some(s_v), 0);
            if sid > 0 && !summon_ids.contains(&sid) {
                summon_ids.push(sid);
            }
        }
    }
    // Preserve CustomValues / DynamicValues array order (matching Python's insertion-ordered dict)
    if let Some(arr) = mrow.get("CustomValues").and_then(Value::as_array) {
        for cv in arr {
            if let Some(k) = cv.get("BFLIFKBEOPJ").and_then(Value::as_str) {
                if k.contains("SummonID") {
                    if let Some(sid) = cv.get("MNDFOPKBHKP").and_then(Value::as_i64) {
                        if sid > 0 && !summon_ids.contains(&sid) {
                            summon_ids.push(sid);
                        }
                    }
                }
            }
        }
    }

    let mut ability_list = Vec::new();
    if let Some(arr) = mrow.get("AbilityNameList").and_then(Value::as_array) {
        for a in arr {
            if let Some(s) = a.as_str() {
                if !s.is_empty() {
                    ability_list.push(s.to_string());
                }
            }
        }
    }
    if let Some(arr) = char_cfg.get("AbilityList").and_then(Value::as_array) {
        for a in arr {
            if let Some(s) = a.as_str() {
                if !s.is_empty() {
                    ability_list.push(s.to_string());
                }
            }
        }
    }

    let custom_value_tags = mrow
        .get("CustomValueTags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();

    let mut found_be_ids = Vec::new();
    for ab_n in &ability_list {
        if let Some(ab) = ability_index.get_ability(ab_n) {
            collect_monster_be_ids(ab, &mut found_be_ids);
        }
    }
    let mut monster_bes = Vec::new();
    for bid in found_be_ids {
        if tables
            .battle_events
            .as_ref()
            .is_some_and(|m| m.contains_key(&bid))
        {
            if let Ok(be) = compile_battle_event(tables, bid, Some(&curve)) {
                monster_bes.push(be);
            }
        }
    }

    let seq_raw = mrow
        .get("OverrideAISkillSequence")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| trow.get("AISkillSequence").and_then(Value::as_array));
    let mut override_seq = Vec::new();
    if let Some(arr) = seq_raw {
        for x in arr {
            if let Some(n) = x.as_i64() {
                override_seq.push(n as i32);
            } else if let Some(n) = x.as_f64() {
                override_seq.push(n as i32);
            } else if let Some(s) = x.as_str() {
                if let Ok(n) = s.trim().parse::<i32>() {
                    override_seq.push(n);
                }
            } else if let Some(obj) = x.as_object() {
                for v in obj.values() {
                    if let Some(n) = v.as_i64() {
                        override_seq.push(n as i32);
                        break;
                    } else if let Some(n) = v.as_f64() {
                        override_seq.push(n as i32);
                        break;
                    } else if let Some(s) = v.as_str() {
                        if let Ok(n) = s.trim().parse::<i32>() {
                            override_seq.push(n);
                            break;
                        }
                    }
                }
            }
        }
    }

    let ai_path = mrow
        .get("OverrideAIPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| trow.get("AIPath").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let rank = trow
        .get("Rank")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Ok(CompiledMonsterSpec {
        monster_id,
        monster_template_id: template_id,
        name: tables.get_monster_name(monster_id),
        rank,
        level,
        hard_level_group: hard_group_id,
        elite_group: effective_eg_id,
        initial_delay_ratio,
        initial_distance,
        stance_count: unwrap_excel_i64(trow.get("StanceCount"), 1).max(1),
        hp,
        raw_hp,
        atk,
        def_,
        speed,
        toughness,
        status_probability: curve.status_probability,
        status_resistance: status_res_base + curve.status_resistance,
        weaknesses,
        damage_res,
        debuff_resist,
        max_phase: phases.len(),
        phases,
        skills,
        skills_by_key,
        summon_ids,
        custom_values,
        json_config_path,
        ai_path,
        ability_list,
        battle_events: monster_bes,
        custom_value_tags,
        override_ai_skill_sequence: override_seq,
    })
}

fn collect_monster_be_ids(ab: &Value, out: &mut Vec<i64>) {
    for key in ["OnStart", "OnAdd"] {
        let Some(tasks) = ab.get(key).and_then(Value::as_array) else {
            continue;
        };
        for task in tasks {
            let Some(obj) = task.as_object() else {
                continue;
            };
            let t = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            if t == "RPG.GameCore.PreloadBattleEventByID" {
                if let Some(ids) = obj.get("BattleEventID").and_then(Value::as_array) {
                    for id_v in ids {
                        let bid = unwrap_excel_i64(Some(id_v), 0);
                        if bid > 0 && !out.contains(&bid) {
                            out.push(bid);
                        }
                    }
                }
            } else if t == "RPG.GameCore.CreateBattleEvent" {
                if let Some(ev) = obj.get("EventID") {
                    let bid = unwrap_excel_i64(ev.get("FixedValue").or(Some(ev)), 0);
                    if bid > 0 && !out.contains(&bid) {
                        out.push(bid);
                    }
                }
            }
        }
    }
}

fn collect_summons(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    monster: &CompiledMonsterSpec,
    level: i64,
    hard_level_group: i64,
    elite_group: Option<i64>,
    prefer_infinite_elite: bool,
    registry: &mut FxHashMap<i64, CompiledMonsterSpec>,
) -> io::Result<()> {
    let mut cand_sids = monster.summon_ids.clone();
    for v in monster.custom_values.values() {
        if let Some(sid) = v.as_i64() {
            if tables
                .monsters
                .as_ref()
                .is_some_and(|m| m.contains_key(&sid))
                && !cand_sids.contains(&sid)
            {
                cand_sids.push(sid);
            }
        }
    }
    for sid in cand_sids {
        if !registry.contains_key(&sid)
            && tables
                .monsters
                .as_ref()
                .is_some_and(|m| m.contains_key(&sid))
        {
            let sm = compile_monster(
                tables,
                ability_index,
                sid,
                level,
                Some(hard_level_group),
                elite_group,
                prefer_infinite_elite,
            )?;
            registry.insert(sid, sm.clone());
            collect_summons(
                tables,
                ability_index,
                &sm,
                level,
                hard_level_group,
                elite_group,
                prefer_infinite_elite,
                registry,
            )?;
        }
    }
    Ok(())
}

pub fn resolve_maze_buff_abilities(
    tables: &mut ExcelTables,
    buff_ids: &[i64],
) -> io::Result<Vec<(String, Vec<f64>)>> {
    if buff_ids.is_empty() {
        return Ok(Vec::new());
    }
    tables.ensure_stage_tables()?;
    let mb = tables.maze_buffs.as_ref().unwrap();
    let amb = tables.avatar_maze_buffs.as_ref().unwrap();
    let mut out = Vec::new();
    for &tid in buff_ids {
        let Some(row) = mb.get(&tid).or_else(|| amb.get(&tid)) else {
            continue;
        };
        let ab_key = row
            .get("InBattleBindingKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        if ab_key.is_empty() {
            continue;
        }
        let params = row
            .get("ParamList")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
            .unwrap_or_default();
        out.push((ab_key.to_string(), params));
    }
    Ok(out)
}

fn load_stage_affix_abilities(
    tables: &mut ExcelTables,
    stage_id: i64,
    srow: &Value,
) -> io::Result<Vec<(String, Vec<f64>)>> {
    let mut tag_ids: Vec<i64> = Vec::new();
    let mut push_tag = |tid: i64| {
        if tid > 0 && !tag_ids.contains(&tid) {
            tag_ids.push(tid);
        }
    };

    for (fn_name, ev_key, tag_key) in [
        ("ChallengePeakConfig.json", "EventIDList", "TagList"),
        ("ChallengePeakBossConfig.json", "HardEventIDList", "HardTagList"),
    ] {
        let rows = tables.try_read_excel_rows(fn_name).to_vec();
        for row in rows {
            let matched = row
                .get(ev_key)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
            if matched {
                if let Some(tlist) = row.get(tag_key).and_then(Value::as_array) {
                    for tid in tlist {
                        push_tag(unwrap_excel_i64(Some(tid), 0));
                    }
                }
            }
        }
    }

    for row in tables
        .try_read_excel_rows("ChallengeStoryMazeConfig.json")
        .to_vec()
    {
        let m1 = row
            .get("EventIDList1")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        let m2 = row
            .get("EventIDList2")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        if m1 || m2 {
            push_tag(unwrap_excel_i64(row.get("MazeBuffID"), 0));
        }
    }

    let t_rows = tables
        .try_read_excel_rows("ChallengeStoryMazeTierce.json")
        .to_vec();
    let g_rows = if !t_rows.is_empty() {
        tables
            .try_read_excel_rows("ChallengeStoryGroupConfig.json")
            .to_vec()
    } else {
        Vec::new()
    };
    for row in t_rows {
        let m = row
            .get("HFIAAGAKFMD")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        if m {
            let tierce_id = unwrap_excel_i64(row.get("PHFMCACHFIJ"), 0);
            if tierce_id > 0 {
                for grow in &g_rows {
                    if unwrap_excel_i64(grow.get("TierceID"), 0) == tierce_id {
                        push_tag(unwrap_excel_i64(grow.get("MazeBuffID"), 0));
                    }
                }
            }
        }
    }

    let boss_rows = tables
        .try_read_excel_rows("ChallengeBossMazeConfig.json")
        .to_vec();
    if !boss_rows.is_empty() {
        let mut boss_by_id = FxHashMap::default();
        for row in &boss_rows {
            let rid = unwrap_excel_i64(row.get("ID"), 0);
            if rid > 0 {
                boss_by_id.insert(rid, row);
            }
            let m1 = row
                .get("EventIDList1")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
            let m2 = row
                .get("EventIDList2")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
            if m1 || m2 {
                push_tag(unwrap_excel_i64(row.get("MazeBuffID"), 0));
            }
        }
        for brow in tables
            .try_read_excel_rows("ChallengeBossMazeTierce.json")
            .to_vec()
        {
            let m = brow
                .get("HFIAAGAKFMD")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
            if m {
                let parent_id = unwrap_excel_i64(brow.get("DLCKKJFMJOB"), 0);
                if let Some(prow) = boss_by_id.get(&parent_id) {
                    push_tag(unwrap_excel_i64(prow.get("MazeBuffID"), 0));
                }
            }
        }
    }

    if let Some(arr) = srow.get("StageConfigData").and_then(Value::as_array) {
        for entry in arr {
            if entry.get("BFLIFKBEOPJ").and_then(Value::as_str) == Some("_BindingMazeBuff") {
                if let Ok(bm_id) = entry
                    .get("MNDFOPKBHKP")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .parse::<i64>()
                {
                    push_tag(bm_id);
                }
            }
        }
    }

    resolve_maze_buff_abilities(tables, &tag_ids)
}

pub fn resolve_stage_invasion(
    tables: &mut ExcelTables,
    stage_id: i64,
) -> Option<StageInvasionInfo> {
    let cfg_rows = tables.try_read_excel_rows("StageInvasionConfig.json").to_vec();
    let matched = cfg_rows
        .into_iter()
        .find(|r| unwrap_excel_i64(r.get("StageID"), 0) == stage_id)?;
    let inv_id = unwrap_excel_i64(matched.get("InvasionID"), 0);
    let mut maze_buff_id = 0;
    for brow in tables.try_read_excel_rows("StageInvasionBuff.json") {
        if unwrap_excel_i64(brow.get("InvasionID"), 0) == inv_id {
            maze_buff_id = unwrap_excel_i64(brow.get("MazeBuffID"), 0);
            break;
        }
    }
    let mut monster_params = Vec::new();
    for prow in tables.try_read_excel_rows("StageMonsterInvasionParam.json") {
        if unwrap_excel_i64(prow.get("InvasionID"), 0) == inv_id {
            monster_params = prow
                .get("ParamList")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
                .unwrap_or_default();
            break;
        }
    }
    let mut monster_rules = FxHashMap::default();
    if let Some(arr) = matched.get("MonsterInvasionList").and_then(Value::as_array) {
        for item in arr {
            let mid = unwrap_excel_i64(item.get("DBLDCKODNEN"), 0);
            let pat: Vec<bool> = item
                .get("LMEBOHHDIAG")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|x| unwrap_excel_i64(Some(x), 0) != 0).collect())
                .unwrap_or_default();
            if mid > 0 {
                monster_rules.insert(mid, pat);
            }
        }
    }
    Some(StageInvasionInfo {
        invasion_id: inv_id,
        maze_buff_id,
        monster_params,
        monster_rules,
    })
}

/// Return selectable stage buff IDs (e.g. the 3-choice buffs in PF / AS / Peak Boss) for `stage_id`.
pub fn resolve_selectable_stage_buffs(tables: &mut ExcelTables, stage_id: i64) -> Vec<i64> {
    if stage_id <= 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut push_id = |id: i64| {
        if id > 0 && !out.contains(&id) {
            out.push(id);
        }
    };

    // 1. Pure Fiction (PF): ChallengeStoryMazeConfig.GroupID -> ChallengeStoryGroupExtra.BuffList
    let mut pf_group_id: Option<i64> = None;
    for row in tables.try_read_excel_rows("ChallengeStoryMazeConfig.json") {
        let m1 = row
            .get("EventIDList1")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        let m2 = row
            .get("EventIDList2")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        if m1 || m2 {
            let gid = unwrap_excel_i64(row.get("GroupID"), 0);
            if gid > 0 {
                pf_group_id = Some(gid);
                break;
            }
        }
    }
    if let Some(gid) = pf_group_id {
        for grow in tables.try_read_excel_rows("ChallengeStoryGroupExtra.json") {
            if unwrap_excel_i64(grow.get("GroupID"), 0) == gid {
                if let Some(arr) = grow.get("BuffList").and_then(Value::as_array) {
                    for x in arr {
                        push_id(unwrap_excel_i64(Some(x), 0));
                    }
                }
                break;
            }
        }
    }

    // 2. Apocalyptic Shadow (AS): ChallengeBossMazeConfig.(GroupID, EventIDList1/2) -> ChallengeBossGroupExtra.BuffList1/2
    let mut as_match: Option<(i64, bool)> = None;
    for row in tables.try_read_excel_rows("ChallengeBossMazeConfig.json") {
        let m1 = row
            .get("EventIDList1")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        let m2 = row
            .get("EventIDList2")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        if m1 || m2 {
            let gid = unwrap_excel_i64(row.get("GroupID"), 0);
            if gid > 0 {
                as_match = Some((gid, m1));
                break;
            }
        }
    }
    if let Some((gid, is_node1)) = as_match {
        let key = if is_node1 { "BuffList1" } else { "BuffList2" };
        for grow in tables.try_read_excel_rows("ChallengeBossGroupExtra.json") {
            if unwrap_excel_i64(grow.get("GroupID"), 0) == gid {
                if let Some(arr) = grow.get(key).and_then(Value::as_array) {
                    for x in arr {
                        push_id(unwrap_excel_i64(Some(x), 0));
                    }
                }
                break;
            }
        }
    }

    // 3. Peak Boss (AA): ChallengePeakConfig.(EventIDList -> ID) & ChallengePeakBossConfig.(ID/EventIDList/HardEventIDList) -> BuffList
    let mut peak_id: Option<i64> = None;
    for row in tables.try_read_excel_rows("ChallengePeakConfig.json") {
        let matched = row
            .get("EventIDList")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        if matched {
            let pid = unwrap_excel_i64(row.get("ID"), 0);
            if pid > 0 {
                peak_id = Some(pid);
                break;
            }
        }
    }
    for row in tables.try_read_excel_rows("ChallengePeakBossConfig.json") {
        let m0 = peak_id.is_some_and(|pid| unwrap_excel_i64(row.get("ID"), 0) == pid);
        let m1 = row
            .get("EventIDList")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        let m2 = row
            .get("HardEventIDList")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|x| unwrap_excel_i64(Some(x), 0) == stage_id));
        if m0 || m1 || m2 {
            if let Some(arr) = row.get("BuffList").and_then(Value::as_array) {
                for x in arr {
                    push_id(unwrap_excel_i64(Some(x), 0));
                }
            }
            break;
        }
    }

    out
}

pub fn load_stage(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    stage_id: i64,
) -> io::Result<CompiledStageSpec> {
    tables.ensure_stage_tables()?;
    let srow = tables
        .stages
        .as_ref()
        .unwrap()
        .get(&stage_id)
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("StageID {stage_id} not found"),
            )
        })?;

    let level = unwrap_excel_i64(srow.get("Level"), 1);
    let hard_level_group = unwrap_excel_i64(srow.get("HardLevelGroup"), 1);
    let default_elite_group = unwrap_excel_i64(srow.get("EliteGroup"), 0);
    let curve = get_hard_level_curve(tables, hard_level_group, level)?;

    let mut stage_config_data = FxHashMap::default();
    let mut battle_event_ids = Vec::new();
    let mut stage_infinite_group_id = None;
    if let Some(arr) = srow.get("StageConfigData").and_then(Value::as_array) {
        for entry in arr {
            let key = entry
                .get("BFLIFKBEOPJ")
                .and_then(Value::as_str)
                .unwrap_or("");
            let val = entry
                .get("MNDFOPKBHKP")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !key.is_empty() {
                stage_config_data.insert(key.to_string(), val.to_string());
                if key == "_CreateBattleEvent" {
                    for part in val.split(',') {
                        if let Ok(bid) = part.trim().parse::<i64>() {
                            battle_event_ids.push(bid);
                        }
                    }
                } else if key == "_StageInfiniteGroup" {
                    if let Ok(gid) = val.trim().parse::<i64>() {
                        stage_infinite_group_id = Some(gid);
                    }
                }
            }
        }
    }
    let is_elite_battle = stage_config_data
        .get("_IsEliteBattle")
        .is_some_and(|v| v == "1");

    let mut waves = Vec::new();
    let mut summon_monsters = FxHashMap::default();

    let inf_group = stage_infinite_group_id
        .and_then(|gid| tables.infinite_groups.as_ref().unwrap().get(&gid).cloned());
    if let Some(ig) = inf_group {
        let wave_ids: Vec<i64> = ig
            .get("WaveIDList")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
            .unwrap_or_default();
        for (w_idx, inf_wave_id) in wave_ids.into_iter().enumerate() {
            let inf_wave = tables
                .infinite_waves
                .as_ref()
                .unwrap()
                .get(&inf_wave_id)
                .cloned()
                .unwrap_or(Value::Null);
            let mg_ids: Vec<i64> = inf_wave
                .get("MonsterGroupIDList")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
                .unwrap_or_default();
            let mut all_m_ids = Vec::new();
            let mut all_compiled = Vec::new();
            let mut wave_summons = FxHashMap::default();
            let mut wave_eg_id = default_elite_group;

            for (idx_mg, mg_id) in mg_ids.iter().enumerate() {
                let mg_row = tables
                    .infinite_monster_groups
                    .as_ref()
                    .unwrap()
                    .get(mg_id)
                    .cloned()
                    .unwrap_or(Value::Null);
                let mg_eg_id = unwrap_excel_i64(mg_row.get("EliteGroup"), default_elite_group);
                if idx_mg == 0 {
                    wave_eg_id = mg_eg_id;
                }
                let mg_m_ids: Vec<i64> = mg_row
                    .get("MonsterList")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
                    .unwrap_or_default();
                for mid in mg_m_ids {
                    all_m_ids.push(mid);
                    let cm = compile_monster(
                        tables,
                        ability_index,
                        mid,
                        level,
                        Some(hard_level_group),
                        Some(mg_eg_id),
                        true,
                    )?;
                    collect_summons(
                        tables,
                        ability_index,
                        &cm,
                        level,
                        hard_level_group,
                        Some(mg_eg_id),
                        true,
                        &mut wave_summons,
                    )?;
                    all_compiled.push(cm);
                }
            }
            for (sid, sm) in &wave_summons {
                summon_monsters.entry(*sid).or_insert_with(|| sm.clone());
            }
            let wave_ab = inf_wave
                .get("Ability")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let wave_ab_params = inf_wave
                .get("ParamList")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|p| unwrap_excel_f64(Some(p), 0.0)).collect())
                .unwrap_or_default();
            let clear_prev_ab = inf_wave
                .get("ClearPreviousAbility")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let max_mc = unwrap_excel_i64(inf_wave.get("MaxMonsterCount"), 0);
            let max_tc = unwrap_excel_i64(inf_wave.get("MaxTeammateCount"), 0);
            waves.push(CompiledWaveSpec {
                wave_index: w_idx,
                monster_ids: all_m_ids,
                monsters: all_compiled,
                elite_group: wave_eg_id,
                infinite_wave_id: Some(inf_wave_id),
                max_monster_count: (max_mc > 0).then_some(max_mc),
                max_teammate_count: (max_tc > 0).then_some(max_tc),
                wave_ability: wave_ab,
                wave_ability_params: wave_ab_params,
                clear_previous_ability: clear_prev_ab,
                summon_monsters: wave_summons,
            });
        }
    } else if let Some(wlist) = srow.get("MonsterList").and_then(Value::as_array) {
        for (w_idx, w_val) in wlist.iter().enumerate() {
            let Some(w_obj) = w_val.as_object() else {
                continue;
            };
            let mut keys: Vec<&String> = w_obj
                .keys()
                .filter(|k| k.starts_with("Monster"))
                .collect();
            keys.sort_by_key(|k| {
                k.strip_prefix("Monster")
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(999)
            });
            let m_ids: Vec<i64> = keys
                .into_iter()
                .map(|k| unwrap_excel_i64(w_obj.get(k), 0))
                .filter(|&id| id > 0)
                .collect();
            let mut compiled_monsters = Vec::with_capacity(m_ids.len());
            let mut wave_summons = FxHashMap::default();
            for &mid in &m_ids {
                let cm = compile_monster(
                    tables,
                    ability_index,
                    mid,
                    level,
                    Some(hard_level_group),
                    Some(default_elite_group),
                    false,
                )?;
                collect_summons(
                    tables,
                    ability_index,
                    &cm,
                    level,
                    hard_level_group,
                    Some(default_elite_group),
                    false,
                    &mut wave_summons,
                )?;
                compiled_monsters.push(cm);
            }
            for (sid, sm) in &wave_summons {
                summon_monsters.entry(*sid).or_insert_with(|| sm.clone());
            }
            waves.push(CompiledWaveSpec {
                wave_index: w_idx,
                monster_ids: m_ids,
                monsters: compiled_monsters,
                elite_group: default_elite_group,
                infinite_wave_id: None,
                max_monster_count: None,
                max_teammate_count: None,
                wave_ability: None,
                wave_ability_params: Vec::new(),
                clear_previous_ability: false,
                summon_monsters: wave_summons,
            });
        }
    }

    let mut compiled_bes = Vec::new();
    let mut seen_be = FxHashSet::default();
    for bid in battle_event_ids {
        if tables
            .battle_events
            .as_ref()
            .is_some_and(|m| m.contains_key(&bid))
            && seen_be.insert(bid)
        {
            compiled_bes.push(compile_battle_event(tables, bid, Some(&curve))?);
        }
    }
    for w in &waves {
        for m in &w.monsters {
            for be in &m.battle_events {
                if seen_be.insert(be.battle_event_id) {
                    compiled_bes.push(be.clone());
                }
            }
        }
    }

    let stage_affix_abilities = load_stage_affix_abilities(tables, stage_id, &srow)?;
    let challenge_mode = tables.detect_challenge_mode(stage_id);
    let has_cycle_aha_extra_turn = compiled_bes.iter().any(|be| {
        be.ability_list.iter().any(|ab_name| {
            ability_index
                .abilities
                .get(ab_name)
                .map(|ab| value_contains_str(ab, "Elation_StartElationTime"))
                .unwrap_or(false)
        })
    });

    Ok(CompiledStageSpec {
        stage_id,
        stage_type: srow
            .get("StageType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        level,
        hard_level_group,
        default_elite_group,
        hard_level_curve: curve,
        is_elite_battle,
        stage_infinite_group_id,
        stage_config_data,
        waves,
        battle_events: compiled_bes,
        summon_monsters,
        stage_affix_abilities,
        challenge_mode,
        has_cycle_aha_extra_turn,
    })
}

fn value_contains_str(v: &Value, needle: &str) -> bool {
    match v {
        Value::String(s) => s.contains(needle),
        Value::Array(arr) => arr.iter().any(|x| value_contains_str(x, needle)),
        Value::Object(obj) => obj.values().any(|x| value_contains_str(x, needle)),
        _ => false,
    }
}

/// Compile a monster's `ConfigAI` + `ConfigCharacter` + `CompiledMonsterSpec` into the exact
/// JSON string expected by `hsr_kernel::stage::enemy_ai::EnemyAISpec`.
pub fn compile_monster_ai_json(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    monster: &CompiledMonsterSpec,
) -> io::Result<String> {
    let ai_doc = if monster.ai_path.is_empty() || !tables.has_rel_file(&monster.ai_path) {
        Value::Object(Map::new())
    } else {
        tables.read_rel_json(&monster.ai_path)?.clone()
    };
    let char_cfg = load_char_config_with_parent(tables, &monster.json_config_path)?;

    let initial_ai_flag = char_cfg
        .get("CustomValues")
        .and_then(|c| c.get("AIFlag"))
        .and_then(Value::as_i64)
        .unwrap_or(1) as i32;

    let mut entry_by_key = FxHashMap::default();
    let mut skill_tinfo_by_key = FxHashMap::default();
    if let Some(slist) = char_cfg.get("SkillList").and_then(Value::as_array) {
        for sk_cfg in slist {
            if let Some(sk_n) = sk_cfg.get("Name").and_then(Value::as_str) {
                if let Some(ea) = sk_cfg.get("EntryAbility").and_then(Value::as_str) {
                    if !ea.is_empty() {
                        entry_by_key.insert(sk_n.to_string(), ea.to_string());
                    }
                }
                if let Some(tt) = sk_cfg
                    .get("TargetInfo")
                    .and_then(|t| t.get("TargetType"))
                    .and_then(Value::as_str)
                {
                    if !tt.is_empty() {
                        skill_tinfo_by_key.insert(sk_n.to_string(), tt.to_string());
                    }
                }
            }
        }
    }

    let mut skills_out = Map::new();
    for (sk_key, sk) in &monster.skills_by_key {
        let entry_ab = entry_by_key.get(sk_key).cloned().unwrap_or_default();
        let mut tinfo = if !entry_ab.is_empty() {
            ability_index
                .get_ability(&entry_ab)
                .and_then(|ab| ab.get("TargetInfo"))
                .and_then(|ti| ti.get("TargetType"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };
        if tinfo.is_empty() || tinfo == "SkillTargetEntityList" {
            if let Some(sk_tt) = &sk.target_type {
                tinfo = sk_tt.clone();
            }
        }
        let has_dmg = if !entry_ab.is_empty() {
            ability_has_damage(ability_index, &entry_ab, &mut FxHashSet::default())
        } else {
            sk.damage_type.is_some()
        };
        skills_out.insert(
            sk_key.clone(),
            json!({
                "trigger_key": sk_key,
                "skill_id": sk.skill_id,
                "entry_ability": entry_ab,
                "delay_ratio": sk.delay_ratio,
                "target_type": tinfo,
                "skill_target_type": skill_tinfo_by_key.get(sk_key).cloned().unwrap_or_default(),
                "is_passive": sk.is_passive,
                "has_damage": has_dmg,
                "sp_hit_base": sk.sp_hit_base,
            }),
        );
    }

    let mut decisions_out = Vec::new();
    if let Some(dlist) = ai_doc.get("DecisionList").and_then(Value::as_array) {
        for dec in dlist {
            walk_ai_decision(dec, &[], &mut decisions_out);
        }
    }

    let has_one_more = detect_has_one_more(ability_index, monster, &char_cfg);

    let payload = json!({
        "initial_ai_flag": initial_ai_flag,
        "has_one_more": has_one_more,
        "decisions": decisions_out,
        "skills_by_key": Value::Object(skills_out),
        "override_ai_skill_sequence": monster.override_ai_skill_sequence,
    });
    Ok(payload.to_string())
}

fn ability_has_damage(
    ability_index: &AbilityIndex,
    ab_name: &str,
    seen: &mut FxHashSet<String>,
) -> bool {
    if ab_name.is_empty() || !seen.insert(ab_name.to_string()) {
        return false;
    }
    let Some(ab_doc) = ability_index.get_ability(ab_name) else {
        return false;
    };
    if value_contains_str(ab_doc, "RPG.GameCore.DamageByAttackProperty") {
        return true;
    }
    let mut refs = Vec::new();
    if let Some(on_start) = ab_doc.get("OnStart") {
        find_trigger_abilities(on_start, &mut refs);
    }
    refs.into_iter()
        .any(|r| ability_has_damage(ability_index, &r, seen))
}

fn find_trigger_abilities(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(obj) => {
            if obj.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.TriggerAbility") {
                if let Some(an) = obj.get("AbilityName") {
                    let s = an
                        .get("Value")
                        .and_then(Value::as_str)
                        .or_else(|| an.as_str())
                        .unwrap_or("");
                    if !s.is_empty() && !s.contains("Camera") {
                        out.push(s.to_string());
                    }
                }
            }
            for v in obj.values() {
                find_trigger_abilities(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                find_trigger_abilities(item, out);
            }
        }
        _ => {}
    }
}

fn detect_has_one_more(
    ability_index: &AbilityIndex,
    monster: &CompiledMonsterSpec,
    char_cfg: &Value,
) -> bool {
    if !matches!(
        monster.rank.as_str(),
        "Elite" | "LittleBoss" | "Boss" | "BigBoss"
    ) {
        return false;
    }
    let mut q: VecDeque<String> = VecDeque::new();
    if let Some(arr) = char_cfg.get("SkillList").and_then(Value::as_array) {
        for sk in arr {
            let is_passive = sk
                .get("UseType")
                .and_then(Value::as_str)
                .is_some_and(|u| u == "Passive")
                || sk
                    .get("SkillType")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s == "Passive");
            if is_passive {
                if let Some(ea) = sk.get("EntryAbility").and_then(Value::as_str) {
                    if !ea.is_empty() {
                        q.push_back(ea.to_string());
                    }
                }
            }
        }
    }
    if q.is_empty() {
        for a in &monster.ability_list {
            if !a.contains("_Insert") && !a.contains("Phase02") {
                q.push_back(a.clone());
            }
        }
    }
    let mut seen = FxHashSet::default();
    let mut resolved = false;
    while let Some(ab_n) = q.pop_front() {
        if ab_n.is_empty() || !seen.insert(ab_n.clone()) {
            continue;
        }
        let Some(ab_d) = ability_index.get_ability(&ab_n) else {
            continue;
        };
        resolved = true;
        if let Some(on_start) = ab_d.get("OnStart") {
            if scan_one_more(on_start, &seen, &mut q) {
                return true;
            }
        }
    }
    if resolved {
        false
    } else {
        matches!(monster.rank.as_str(), "Elite" | "Boss" | "BigBoss")
    }
}

fn scan_one_more(node: &Value, seen: &FxHashSet<String>, q: &mut VecDeque<String>) -> bool {
    match node {
        Value::String(s) => s == "OneMorePerTurn",
        Value::Object(obj) => {
            let nt = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            // Conditional branches (PredicateTaskList / Retarget) are evaluated at runtime by the VM;
            // do not statically assume OneMorePerTurn from guarded branches (e.g. template-ID or phase-2 checks).
            if matches!(
                nt,
                "RPG.GameCore.PredicateTaskList"
                    | "RPG.GameCore.Retarget"
                    | "RPG.GameCore.RemoveModifier"
            ) {
                return false;
            }
            if nt == "RPG.GameCore.TriggerAbility" {
                if let Some(an) = obj.get("AbilityName") {
                    let av = an
                        .get("Value")
                        .and_then(Value::as_str)
                        .or_else(|| an.as_str())
                        .unwrap_or("");
                    if !av.is_empty() && !seen.contains(av) {
                        q.push_back(av.to_string());
                    }
                }
            } else if nt == "RPG.GameCore.TriggerParallelAbility" {
                if let Some(arr) = obj.get("ParallelAbilityList").and_then(Value::as_array) {
                    for pe in arr {
                        if let Some(an) = pe.get("AbilityName") {
                            let av = an
                                .get("Value")
                                .and_then(Value::as_str)
                                .or_else(|| an.as_str())
                                .unwrap_or("");
                            if !av.is_empty() && !seen.contains(av) {
                                q.push_back(av.to_string());
                            }
                        }
                    }
                }
            }
            obj.values().any(|v| scan_one_more(v, seen, q))
        }
        Value::Array(arr) => arr.iter().any(|x| scan_one_more(x, seen, q)),
        _ => false,
    }
}

fn walk_ai_decision(node: &Value, inherited_axes: &[Value], out: &mut Vec<Value>) {
    let Some(obj) = node.as_object() else {
        return;
    };
    let dt = obj.get("$type").and_then(Value::as_str).unwrap_or("");
    let is_group = dt.contains("Stepper")
        || (obj.get("DecisionList").is_some_and(Value::is_array) && !obj.contains_key("RootTask"));
    if is_group {
        let mut next_axes = inherited_axes.to_vec();
        if let Some(arr) = obj.get("ConsiderAxisList").and_then(Value::as_array) {
            for ax in arr {
                if ax.is_object() {
                    next_axes.push(ax.clone());
                }
            }
        }
        if let Some(dlist) = obj.get("DecisionList").and_then(Value::as_array) {
            for sub in dlist {
                walk_ai_decision(sub, &next_axes, out);
            }
        }
        return;
    }

    let root_task = obj
        .get("RootTask")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut use_skills = Vec::new();
    let mut next_flags = Vec::new();
    extract_use_skills_and_flag(&root_task, &mut use_skills, &mut next_flags);

    let own_axes: Vec<Value> = obj
        .get("ConsiderAxisList")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|x| x.is_object()).cloned().collect())
        .unwrap_or_default();
    let mut all_axes = inherited_axes.to_vec();
    all_axes.extend(own_axes.iter().cloned());

    let mut phase_conds: Vec<(String, i64)> = Vec::new();
    let mut flag_conds: Vec<i64> = Vec::new();
    let mut cond_preds: Vec<Value> = Vec::new();
    let mut usability_axes: Vec<Value> = Vec::new();
    let mut axis_scores: Vec<f64> = Vec::new();

    for ax in &all_axes {
        if let Some(pred) = ax.get("Predicate").filter(|p| p.is_object()) {
            cond_preds.push(pred.clone());
            extract_axis_conditions(pred, &mut phase_conds, &mut flag_conds);
        }
        if ax.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.CheckSkillUsabilityAxis") {
            if let Some(sk_nm) = ax.get("SkillName").and_then(Value::as_str) {
                let init_cd = unwrap_excel_i64(ax.get("InitialCD"), 0);
                let cd = unwrap_excel_i64(ax.get("CD"), 0);
                let cs = unwrap_excel_f64(ax.get("CheckScore"), 0.1);
                usability_axes.push(json!({
                    "skill_name": sk_nm,
                    "initial_cd": init_cd,
                    "cd": cd,
                    "check_score": cs,
                }));
            }
        }
    }
    for ax in &own_axes {
        if let Some(ss) = ax.get("SuccessScore").filter(|v| v.is_object()) {
            axis_scores.push(unwrap_excel_f64(Some(ss), 1.0));
        }
    }
    if axis_scores.is_empty() {
        for ax in inherited_axes {
            if let Some(ss) = ax.get("SuccessScore").filter(|v| v.is_object()) {
                axis_scores.push(unwrap_excel_f64(Some(ss), 1.0));
            }
        }
    }
    if axis_scores.is_empty() {
        for ua in &usability_axes {
            if let Some(cs) = ua.get("check_score").and_then(Value::as_f64) {
                axis_scores.push(cs);
            }
        }
    }
    let success_score = axis_scores.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let success_score = if success_score.is_finite() {
        success_score
    } else {
        1.0
    };

    out.push(json!({
        "decision_name": obj.get("DecisionName").and_then(Value::as_str).unwrap_or(""),
        "phase_condition": phase_conds.first().map(|p| p.1),
        "phase_compare_type": phase_conds.first().map(|p| p.0.as_str()).unwrap_or("Equal"),
        "ai_flag_condition": flag_conds.first().copied(),
        "next_ai_flag": next_flags.last().copied(),
        "use_skills": use_skills,
        "condition_predicates": cond_preds,
        "root_task": root_task,
        "success_score": success_score,
        "usability_axes": usability_axes,
    }));
}

fn extract_use_skills_and_flag(
    node: &Value,
    use_skills: &mut Vec<String>,
    next_flags: &mut Vec<i64>,
) {
    match node {
        Value::Array(arr) => {
            for item in arr {
                extract_use_skills_and_flag(item, use_skills, next_flags);
            }
        }
        Value::Object(obj) => {
            let t = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            if t == "RPG.GameCore.UseSkill" {
                if let Some(sk) = obj.get("SkillName").and_then(Value::as_str) {
                    if !sk.is_empty() {
                        use_skills.push(sk.to_string());
                    }
                }
                return;
            } else if matches!(
                t,
                "RPG.GameCore.DefineDynamicValue" | "RPG.GameCore.SetDynamicValue"
            ) {
                let dk_name = obj
                    .get("DynamicKey")
                    .and_then(|d| d.get("Value").and_then(Value::as_str).or_else(|| d.as_str()))
                    .unwrap_or("");
                if dk_name == "AIFlag" || dk_name.ends_with("_AIFlag") {
                    let val_spec = obj.get("ResetValue").or_else(|| obj.get("Value"));
                    if let Some(vs) = val_spec.and_then(Value::as_object) {
                        if !vs.get("IsDynamic").and_then(Value::as_bool).unwrap_or(false) {
                            if let Some(fv) = vs.get("FixedValue") {
                                if let Some(n) = fv.get("Value").and_then(Value::as_f64) {
                                    next_flags.push(n.round() as i64);
                                }
                            }
                        }
                    }
                }
            }
            for (k, v) in obj {
                if k != "$type" {
                    extract_use_skills_and_flag(v, use_skills, next_flags);
                }
            }
        }
        _ => {}
    }
}

fn extract_axis_conditions(
    pred: &Value,
    phase_conds: &mut Vec<(String, i64)>,
    flag_conds: &mut Vec<i64>,
) {
    match pred {
        Value::Array(arr) => {
            for item in arr {
                extract_axis_conditions(item, phase_conds, flag_conds);
            }
        }
        Value::Object(obj) => {
            let t = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            if t == "RPG.GameCore.ByCompareMonsterPhase" {
                if let Some(cv) = obj.get("CompareValue").and_then(Value::as_object) {
                    if !cv.get("IsDynamic").and_then(Value::as_bool).unwrap_or(false) {
                        if let Some(n) = cv
                            .get("FixedValue")
                            .and_then(|fv| fv.get("Value"))
                            .and_then(Value::as_f64)
                        {
                            let cmp_t = obj
                                .get("CompareType")
                                .and_then(Value::as_str)
                                .unwrap_or("Equal");
                            if matches!(
                                cmp_t,
                                "Equal" | "GreaterEqual" | "Greater" | "LessEqual" | "Less"
                            ) {
                                phase_conds.push((cmp_t.to_string(), n.round() as i64));
                            }
                        }
                    }
                }
            } else if t == "RPG.GameCore.ByCompareDynamicValue" {
                let dk_name = obj
                    .get("DynamicKey")
                    .and_then(|d| d.get("Value").and_then(Value::as_str).or_else(|| d.as_str()))
                    .unwrap_or("");
                let cmp_t = obj
                    .get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal");
                if (dk_name == "AIFlag" || dk_name.ends_with("_AIFlag")) && cmp_t == "Equal" {
                    if let Some(cv) = obj.get("CompareValue").and_then(Value::as_object) {
                        if !cv.get("IsDynamic").and_then(Value::as_bool).unwrap_or(false) {
                            if let Some(n) = cv
                                .get("FixedValue")
                                .and_then(|fv| fv.get("Value"))
                                .and_then(Value::as_f64)
                            {
                                flag_conds.push(n.round() as i64);
                            }
                        }
                    }
                }
            }
            for (k, v) in obj {
                if k != "$type" {
                    extract_axis_conditions(v, phase_conds, flag_conds);
                }
            }
        }
        _ => {}
    }
}

/// Collect monster blueprint extras (`char_cfg`, `passive_start_abilities`, `initial_dynamics`).
pub fn collect_monster_blueprint_extras(
    tables: &mut ExcelTables,
    monster: &CompiledMonsterSpec,
) -> io::Result<(Value, Vec<String>, FxHashMap<i32, f64>)> {
    let char_cfg = load_char_config_with_parent(tables, &monster.json_config_path)?;
    let mut passive_starts = Vec::new();
    if let Some(slist) = char_cfg.get("SkillList").and_then(Value::as_array) {
        for sk_cfg in slist {
            let entry = sk_cfg
                .get("EntryAbility")
                .and_then(Value::as_str)
                .unwrap_or("");
            if entry.is_empty() {
                continue;
            }
            let stype = sk_cfg.get("SkillType").and_then(Value::as_str).unwrap_or("");
            let utype = sk_cfg.get("UseType").and_then(Value::as_str).unwrap_or("");
            let sname = sk_cfg.get("Name").and_then(Value::as_str).unwrap_or("");
            if stype == "Passive" || utype == "Passive" || sname.starts_with("PassiveSkill") {
                if !passive_starts.contains(&entry.to_string()) {
                    passive_starts.push(entry.to_string());
                }
            }
        }
    }

    let mut init_dyns = FxHashMap::default();
    if let Some(cvals) = char_cfg.get("CustomValues").and_then(Value::as_object) {
        for (ck, cv) in cvals {
            if ck == "AIFlag" {
                continue;
            }
            if let Some(n) = cv.as_f64() {
                init_dyns.insert(dotnet_hash(ck), n);
            }
        }
    }
    if let Some(floats) = char_cfg
        .get("DynamicValues")
        .and_then(|d| d.get("Floats"))
        .and_then(Value::as_object)
    {
        if monster.max_phase > 1 {
            let cvals = char_cfg.get("CustomValues").and_then(Value::as_object);
            for pf in [
                "ChangePhase",
                "InsertCheck",
                "PhaseInsertCheck",
                "ChangePhaseCheck",
            ] {
                let h_pf = dotnet_hash(pf);
                let has_cv = cvals.is_some_and(|c| c.contains_key(pf));
                if floats.contains_key(&h_pf.to_string()) && !has_cv {
                    init_dyns.entry(h_pf).or_insert(1.0);
                }
            }
        }
        for (h_str, entry) in floats {
            let Ok(h) = h_str.parse::<i32>() else {
                continue;
            };
            let Some(ri) = entry.get("ReadInfo") else {
                continue;
            };
            if ri.get("Type").and_then(Value::as_str) != Some("SkillParam") {
                continue;
            }
            let tkey = ri.get("TriggerKey").and_then(Value::as_str).unwrap_or("");
            let idx = ri.get("Index").and_then(Value::as_i64).unwrap_or(0) as usize;
            if let Some(sk) = monster.skills_by_key.get(tkey) {
                if let Some(&val) = sk.effective_params.get(idx) {
                    init_dyns.insert(h, val);
                }
            }
        }
    }
    for (ck, cv) in &monster.custom_values {
        if ck == "AIFlag" {
            continue;
        }
        if let Some(n) = cv.as_f64() {
            let ki = ck.parse::<i32>().unwrap_or_else(|_| dotnet_hash(ck));
            init_dyns.insert(ki, n);
        }
    }
    for (idx, &sid) in monster.summon_ids.iter().enumerate() {
        let one_based = idx + 1;
        init_dyns
            .entry(dotnet_hash(&format!("SummonID{one_based:02}")))
            .or_insert(sid as f64);
        init_dyns
            .entry(dotnet_hash(&format!("_SummonID{one_based:02}")))
            .or_insert(sid as f64);
    }

    Ok((char_cfg, passive_starts, init_dyns))
}

/// Normalize element name helper re-export for convenience.
#[inline]
pub fn normalize_elem(raw: &str) -> &'static str {
    normalize_element(raw)
}

#[allow(dead_code)]
fn _unused(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_resolve_selectable_stage_buffs_peak_normal() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("data")
            .join("TurnBasedGameData");
        if !root.join("ExcelOutput").is_dir() {
            return;
        }
        let mut tables = ExcelTables::new(&root);
        let buffs = resolve_selectable_stage_buffs(&mut tables, 30510021);
        assert_eq!(buffs, vec![3033082, 3033083, 3033084]);
    }
}
