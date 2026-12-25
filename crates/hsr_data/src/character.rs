//! Character, Servant, Light Cone, and Relic compilation from `TurnBasedGameData`.

use crate::ability_index::AbilityIndex;
use crate::excel::{
    normalize_element, normalize_path, unwrap_excel_f64, unwrap_excel_i64, ExcelTables,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::io;

#[derive(Debug, Clone)]
pub struct AvatarBaseStats {
    pub element: String,
    pub path: String,
    pub base_hp: f64,
    pub base_atk: f64,
    pub base_def: f64,
    pub base_spd: f64,
    pub base_aggro: f64,
    pub max_energy: f64,
}

#[derive(Debug, Clone)]
pub struct CompiledCharacterSpec {
    pub unit_id: i64,
    pub is_servant: bool,
    pub config: Value,
    pub ability_names: Vec<String>,
    pub dynamic_floats: FxHashMap<i32, f64>,
    pub skill_levels: FxHashMap<i64, i64>,
    pub eidolon: i64,
    pub unlocked_ranks: Vec<i64>,
    pub servant_id: Option<i64>,
    pub extra_passive_abilities: Vec<String>,
    pub uses_special_sp: bool,
    pub enhanced: bool,
    pub ability_stance_lists: FxHashMap<String, Vec<f64>>,
    pub ability_stance_damage_types: FxHashMap<String, Option<String>>,
    pub disabled_traces: FxHashSet<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ServantInheritance {
    pub hp_base: f64,
    pub hp_inherit: f64,
    pub speed_base: f64,
    pub speed_inherit: f64,
}

#[inline]
pub fn client_only_ability_default(hash: i32) -> Option<f64> {
    match hash {
        1681150302 => Some(5.0),
        _ => None,
    }
}

#[inline]
pub fn ability_none_default(hash: i32) -> Option<f64> {
    match hash {
        -2014921304 => Some(5.0),
        _ => None,
    }
}

/// Character-level dynamic values with `ReadInfo.Type == None` are normally
/// mutable counters initialized to zero. A few read-only scalar factors carry
/// an implicit identity value; they are never written by any ability callback.
pub fn avatar_none_default(hash: i32) -> Option<f64> {
    match hash {
        -892802453 => Some(1.0),
        1179583071 => Some(100.0), // Mydeimos Vendetta Charge threshold (ReadInfo: None, never written)
        -1111177341 => Some(100.0), // Mydeimos Trace 3 per-100-HP step divisor (ReadInfo: None, never written)
        _ => None,
    }
}

#[inline]
pub fn modifier_dynamic_default(hash: i32) -> Option<f64> {
    match hash {
        -905709724 => Some(0.5),
        _ => None,
    }
}

pub fn infer_min_promotion(level: i64) -> i64 {
    let lv = level.max(1);
    if lv <= 20 {
        0
    } else {
        ((lv - 11) / 10).min(6)
    }
}

pub fn get_avatar_base_stats(
    tables: &mut ExcelTables,
    avatar_id: i64,
    level: i64,
    promotion: Option<i64>,
) -> io::Result<Option<AvatarBaseStats>> {
    tables.ensure_avatars()?;
    tables.ensure_avatar_promotions()?;
    let promos = tables.avatar_promotions.as_ref().unwrap();

    let promo_row = if let Some(p) = promotion {
        if let Some(r) = promos.get(&(avatar_id, p)) {
            Some(r.clone())
        } else {
            promos
                .iter()
                .filter(|((aid, _), _)| *aid == avatar_id)
                .max_by_key(|((_, kp), _)| *kp)
                .map(|(_, r)| r.clone())
        }
    } else {
        let lv = level.max(1);
        let cands: Vec<(i64, &Value)> = promos
            .iter()
            .filter(|((aid, _), _)| *aid == avatar_id)
            .map(|((_, kp), r)| (*kp, r))
            .collect();
        if cands.is_empty() {
            None
        } else {
            let covering = cands
                .iter()
                .filter(|(_, r)| unwrap_excel_i64(r.get("MaxLevel"), 0) >= lv)
                .min_by_key(|(kp, _)| *kp);
            if let Some((_, r)) = covering {
                Some((*r).clone())
            } else {
                let inf = infer_min_promotion(lv);
                promos
                    .get(&(avatar_id, inf))
                    .cloned()
                    .or_else(|| cands.iter().max_by_key(|(kp, _)| *kp).map(|(_, r)| (*r).clone()))
            }
        }
    };

    let Some(promo) = promo_row else {
        return Ok(None);
    };

    let lv = level.max(1) as f64;
    let base_hp = unwrap_excel_f64(promo.get("HPBase"), 0.0)
        + unwrap_excel_f64(promo.get("HPAdd"), 0.0) * (lv - 1.0);
    let base_atk = unwrap_excel_f64(promo.get("AttackBase"), 0.0)
        + unwrap_excel_f64(promo.get("AttackAdd"), 0.0) * (lv - 1.0);
    let base_def = unwrap_excel_f64(promo.get("DefenceBase"), 0.0)
        + unwrap_excel_f64(promo.get("DefenceAdd"), 0.0) * (lv - 1.0);
    let base_spd = unwrap_excel_f64(promo.get("SpeedBase"), 0.0);
    let aggro_raw = unwrap_excel_f64(promo.get("BaseAggro"), 0.0);
    let base_aggro = if aggro_raw > 0.0 { aggro_raw } else { 100.0 };

    let cfg = tables.avatars.as_ref().unwrap().get(&avatar_id);
    let element = cfg
        .and_then(|c| c.get("DamageType"))
        .and_then(Value::as_str)
        .map(normalize_element)
        .filter(|s| !s.is_empty())
        .unwrap_or("Physical")
        .to_string();
    let path = cfg
        .and_then(|c| c.get("AvatarBaseType"))
        .and_then(Value::as_str)
        .map(normalize_path)
        .unwrap_or("Destruction")
        .to_string();
    let sp_need = cfg
        .map(|c| unwrap_excel_f64(c.get("SPNeed"), 0.0))
        .unwrap_or(0.0);
    let max_energy = if sp_need > 0.0 { sp_need } else { 120.0 };

    Ok(Some(AvatarBaseStats {
        element,
        path,
        base_hp,
        base_atk,
        base_def,
        base_spd,
        base_aggro,
        max_energy,
    }))
}

pub fn parse_skill_tree_overrides(
    tables: &mut ExcelTables,
    avatar_id: i64,
    skill_tree: &FxHashMap<i64, i64>,
    enhanced: bool,
) -> io::Result<(FxHashMap<String, i64>, Vec<String>)> {
    if !skill_tree.values().any(|&lv| lv > 0) {
        return Ok((FxHashMap::default(), Vec::new()));
    }
    tables.ensure_avatars()?;
    tables.ensure_avatar_trees()?;

    let enh_id = if enhanced {
        tables
            .get_avatar_config(avatar_id, true)?
            .map(|c| unwrap_excel_i64(c.get("EnhancedID"), 0))
            .unwrap_or(0)
    } else {
        0
    };

    let tree_pts = tables.avatar_tree_points.as_ref().unwrap();
    let point_rows = tree_pts
        .get(&(avatar_id, enh_id))
        .or_else(|| tree_pts.get(&(avatar_id, 0)));

    let Some(point_rows) = point_rows else {
        return Ok((FxHashMap::default(), Vec::new()));
    };

    let mut trained_levels = FxHashMap::default();
    let mut disabled_traces = Vec::new();
    let mut disabled_seen = FxHashSet::default();

    for (&pid, row) in point_rows {
        let lv = skill_tree.get(&pid).copied().unwrap_or(0);
        let up_skills = row
            .get("LevelUpSkillID")
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        if !up_skills.is_empty() {
            if lv > 0 {
                for sid_v in up_skills {
                    let sid = unwrap_excel_i64(Some(sid_v), 0);
                    if sid > 0 {
                        trained_levels.insert(sid.to_string(), lv);
                    }
                }
            }
        } else if unwrap_excel_i64(row.get("PointType"), 0) == 3 && lv <= 0 {
            let tk = row
                .get("PointTriggerKey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !tk.is_empty() && disabled_seen.insert(tk.to_string()) {
                disabled_traces.push(tk.to_string());
            }
        }
    }

    Ok((trained_levels, disabled_traces))
}

pub fn compute_effective_skill_levels(
    tables: &mut ExcelTables,
    avatar_id: i64,
    eidolon: i64,
    trained_levels: Option<&FxHashMap<String, i64>>,
    enhanced: bool,
) -> io::Result<FxHashMap<i64, i64>> {
    tables.ensure_avatars()?;
    tables.ensure_avatar_skills()?;
    tables.ensure_servant_skills()?;
    tables.ensure_servants()?;
    tables.ensure_ranks()?;

    let av = tables
        .get_avatar_config(avatar_id, enhanced)?
        .unwrap_or(Value::Null);
    let mut levels = FxHashMap::default();

    let av_skills = tables.avatar_skills.as_ref().unwrap();
    let av_max_lv = tables.avatar_skill_max_lv.as_ref().unwrap();

    if let Some(slist) = av.get("SkillList").and_then(Value::as_array) {
        for sid_v in slist {
            let sid = unwrap_excel_i64(Some(sid_v), 0);
            if sid <= 0 {
                continue;
            }
            let max_lv = av_max_lv.get(&sid).copied().unwrap_or(1);
            let row = av_skills.get(&(sid, 1));
            let tkey = row
                .and_then(|r| r.get("SkillTriggerKey"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let atk_type = row
                .and_then(|r| r.get("AttackType"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let has_cost = row
                .and_then(|r| r.get("LevelUpCostList"))
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            let is_fixed_lv1 =
                max_lv <= 1 || tkey == "SkillAha" || (max_lv == 2 && !has_cost);
            let default_lv = if is_fixed_lv1 {
                1
            } else if atk_type == "Normal" || max_lv == 6 {
                6
            } else {
                10
            };
            let lv = trained_levels
                .and_then(|m| {
                    m.get(&sid.to_string())
                        .or_else(|| m.get(tkey))
                        .copied()
                })
                .unwrap_or(default_lv);
            levels.insert(sid, lv.max(1));
        }
    }

    let servant_id = 10000 + avatar_id;
    let sv_opt = tables.servants.as_ref().unwrap().get(&servant_id).cloned();
    if let Some(sv) = sv_opt {
        let sv_max_lv = tables.servant_skill_max_lv.as_ref().unwrap();
        if let Some(slist) = sv.get("SkillIDList").and_then(Value::as_array) {
            for sid_v in slist {
                let sid = unwrap_excel_i64(Some(sid_v), 0);
                if sid <= 0 {
                    continue;
                }
                let max_lv = sv_max_lv.get(&sid).copied().unwrap_or(1);
                let default_lv = if max_lv <= 1 { 1 } else { 6 };
                let lv = trained_levels
                    .and_then(|m| m.get(&sid.to_string()).copied())
                    .unwrap_or(default_lv);
                levels.insert(sid, lv.max(1));
            }
        }
    }

    let ranks = tables.ranks.as_ref().unwrap();
    if let Some(rlist) = av.get("RankIDList").and_then(Value::as_array) {
        for rid_v in rlist {
            let rid = unwrap_excel_i64(Some(rid_v), 0);
            let Some(r) = ranks.get(&rid) else {
                continue;
            };
            if unwrap_excel_i64(r.get("Rank"), 0) > eidolon {
                continue;
            }
            if let Some(add_map) = r.get("SkillAddLevelList").and_then(Value::as_object) {
                for (sid_str, delta_v) in add_map {
                    if let Ok(sid) = sid_str.parse::<i64>() {
                        let delta = unwrap_excel_i64(Some(delta_v), 0);
                        let entry = levels.entry(sid).or_insert(6);
                        *entry += delta;
                    }
                }
            }
        }
    }

    Ok(levels)
}

fn get_avatar_tree_map(
    tables: &ExcelTables,
    avatar_id: i64,
    av_cfg: &Value,
    enhanced: bool,
) -> FxHashMap<String, Vec<Value>> {
    let trees = tables.avatar_trees.as_ref().unwrap();
    let mut base = trees.get(&(avatar_id, 0)).cloned().unwrap_or_default();
    if !enhanced {
        return base;
    }
    let enh_id = unwrap_excel_i64(av_cfg.get("EnhancedID"), 0);
    if enh_id <= 0 {
        return base;
    }
    if let Some(enh_map) = trees.get(&(avatar_id, enh_id)) {
        for (k, v) in enh_map {
            base.insert(k.clone(), v.clone());
        }
    }
    base
}

pub fn resolve_avatar_dynamic_floats(
    tables: &mut ExcelTables,
    avatar_id: i64,
    config_dict: &Value,
    eidolon: i64,
    skill_levels: &FxHashMap<i64, i64>,
    enhanced: bool,
    disabled_traces: &FxHashSet<String>,
) -> io::Result<FxHashMap<i32, f64>> {
    resolve_avatar_dynamic_floats_with_ex_ranks(
        tables,
        avatar_id,
        config_dict,
        eidolon,
        skill_levels,
        enhanced,
        disabled_traces,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_avatar_dynamic_floats_with_ex_ranks(
    tables: &mut ExcelTables,
    avatar_id: i64,
    config_dict: &Value,
    eidolon: i64,
    skill_levels: &FxHashMap<i64, i64>,
    enhanced: bool,
    disabled_traces: &FxHashSet<String>,
    ex_ranks: &[i64],
) -> io::Result<FxHashMap<i32, f64>> {
    tables.ensure_avatars()?;
    tables.ensure_avatar_skills()?;
    tables.ensure_avatar_trees()?;
    tables.ensure_ranks()?;
    tables.ensure_ex_ranks()?;

    let av = tables
        .get_avatar_config(avatar_id, enhanced)?
        .unwrap_or(Value::Null);
    let av_skills = tables.avatar_skills.as_ref().unwrap();
    let ranks = tables.ranks.as_ref().unwrap();
    let ex_rank_rows = tables.ex_ranks.as_ref().unwrap();

    let mut ex_rank_params: FxHashMap<String, Vec<f64>> = FxHashMap::default();
    if !ex_ranks.is_empty() {
        if let Some(rows) = ex_rank_rows.get(&avatar_id) {
            for r in rows {
                let ex_id = unwrap_excel_i64(r.get("PHFMCACHFIJ"), 0);
                if ex_ranks.contains(&ex_id) {
                    let ex_num = ex_id % 100;
                    let params = r
                        .get("NNACKOBKFGE")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().map(|v| unwrap_excel_f64(Some(v), 0.0)).collect())
                        .unwrap_or_default();
                    ex_rank_params.insert(format!("ExRank{ex_num:02}"), params);
                }
            }
        }
    }

    let mut trigger_to_skill: FxHashMap<String, &Value> = FxHashMap::default();
    if let Some(slist) = av.get("SkillList").and_then(Value::as_array) {
        for sid_v in slist {
            let sid = unwrap_excel_i64(Some(sid_v), 0);
            let lv = skill_levels.get(&sid).copied().unwrap_or(1);
            if let Some(row) = av_skills.get(&(sid, lv)).or_else(|| av_skills.get(&(sid, 1))) {
                if let Some(tk) = row.get("SkillTriggerKey").and_then(Value::as_str) {
                    if !tk.is_empty() {
                        trigger_to_skill.insert(tk.to_string(), row);
                    }
                }
            }
        }
    }

    let mut rank_map: FxHashMap<String, &Value> = FxHashMap::default();
    if let Some(rlist) = av.get("RankIDList").and_then(Value::as_array) {
        for rid_v in rlist {
            let rid = unwrap_excel_i64(Some(rid_v), 0);
            if let Some(r) = ranks.get(&rid) {
                let rk = unwrap_excel_i64(r.get("Rank"), 0);
                rank_map.insert(format!("Rank0{rk}"), r);
            }
        }
    }

    let tree_map = get_avatar_tree_map(tables, avatar_id, &av, enhanced);
    let mut out = FxHashMap::default();

    let Some(floats) = config_dict
        .get("DynamicValues")
        .and_then(|d| d.get("Floats"))
        .and_then(Value::as_object)
    else {
        return Ok(out);
    };

    for (hash_str, entry) in floats {
        let Ok(h) = hash_str.parse::<i32>() else {
            continue;
        };
        let ri = entry.get("ReadInfo");
        let rtype = ri
            .and_then(|r| r.get("Type"))
            .and_then(Value::as_str)
            .unwrap_or("None");
        let tkey = ri
            .and_then(|r| r.get("TriggerKey"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let idx = ri
            .and_then(|r| r.get("Index"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as usize;

        let val = match rtype {
            "SkillParam" => trigger_to_skill
                .get(tkey)
                .and_then(|row| row.get("ParamList"))
                .and_then(Value::as_array)
                .and_then(|plist| plist.get(idx))
                .map(|p| unwrap_excel_f64(Some(p), 0.0))
                .unwrap_or(0.0),
            "SkillRank" => {
                if let Some(plist) = ex_rank_params.get(tkey) {
                    plist.get(idx).copied().unwrap_or(0.0)
                } else {
                    rank_map
                        .get(tkey)
                        .filter(|r| unwrap_excel_i64(r.get("Rank"), 99) <= eidolon)
                        .and_then(|r| r.get("Param"))
                        .and_then(Value::as_array)
                        .and_then(|plist| plist.get(idx))
                        .map(|p| unwrap_excel_f64(Some(p), 0.0))
                        .unwrap_or(0.0)
                }
            }
            "SkillTreeParam" => {
                if disabled_traces.contains(tkey) {
                    0.0
                } else {
                    tree_map
                        .get(tkey)
                        .and_then(|rows| rows.last())
                        .and_then(|row| row.get("ParamList"))
                        .and_then(Value::as_array)
                        .and_then(|plist| plist.get(idx))
                        .map(|p| unwrap_excel_f64(Some(p), 0.0))
                        .unwrap_or(0.0)
                }
            }
            "None" => avatar_none_default(h).unwrap_or(0.0),
            _ => 0.0,
        };
        out.insert(h, val);
    }

    Ok(out)
}

pub fn resolve_servant_dynamic_floats(
    tables: &mut ExcelTables,
    servant_id: i64,
    config_dict: &Value,
    owner_avatar_id: Option<i64>,
    eidolon: i64,
    skill_levels: &FxHashMap<i64, i64>,
) -> io::Result<FxHashMap<i32, f64>> {
    tables.ensure_servants()?;
    tables.ensure_servant_skills()?;

    let aid = owner_avatar_id.unwrap_or(servant_id - 10000);
    let empty_disabled = FxHashSet::default();
    let mut out = resolve_avatar_dynamic_floats(
        tables,
        aid,
        config_dict,
        eidolon,
        skill_levels,
        false,
        &empty_disabled,
    )?;

    let sv = tables.servants.as_ref().unwrap().get(&servant_id).cloned();
    let sv_skills = tables.servant_skills.as_ref().unwrap();
    let mut trigger_to_skill: FxHashMap<String, &Value> = FxHashMap::default();
    if let Some(sv_row) = sv {
        if let Some(slist) = sv_row.get("SkillIDList").and_then(Value::as_array) {
            for sid_v in slist {
                let sid = unwrap_excel_i64(Some(sid_v), 0);
                let lv = skill_levels.get(&sid).copied().unwrap_or(6);
                if let Some(row) = sv_skills.get(&(sid, lv)).or_else(|| sv_skills.get(&(sid, 1))) {
                    if let Some(tk) = row.get("SkillTriggerKey").and_then(Value::as_str) {
                        if !tk.is_empty() {
                            trigger_to_skill.insert(tk.to_string(), row);
                        }
                    }
                }
            }
        }
    }

    if let Some(floats) = config_dict
        .get("DynamicValues")
        .and_then(|d| d.get("Floats"))
        .and_then(Value::as_object)
    {
        for (hash_str, entry) in floats {
            let Ok(h) = hash_str.parse::<i32>() else {
                continue;
            };
            let ri = entry.get("ReadInfo");
            if ri.and_then(|r| r.get("Type")).and_then(Value::as_str) == Some("SkillParam") {
                let tkey = ri
                    .and_then(|r| r.get("TriggerKey"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let idx = ri
                    .and_then(|r| r.get("Index"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0) as usize;
                if let Some(row) = trigger_to_skill.get(tkey) {
                    let val = row
                        .get("ParamList")
                        .and_then(Value::as_array)
                        .and_then(|plist| plist.get(idx))
                        .map(|p| unwrap_excel_f64(Some(p), 0.0))
                        .unwrap_or(0.0);
                    out.insert(h, val);
                }
            }
        }
    }

    Ok(out)
}

pub fn resolve_ability_dynamic_floats(
    tables: &mut ExcelTables,
    ability: &Value,
    equip_id: Option<i64>,
    superimposition: i64,
    relic_set_id: Option<i64>,
    relic_pieces: i64,
) -> io::Result<FxHashMap<i32, f64>> {
    tables.ensure_equipments()?;
    tables.ensure_relics()?;

    let mut out = FxHashMap::default();
    let Some(floats) = ability
        .get("DynamicValues")
        .and_then(|d| d.get("Floats"))
        .and_then(Value::as_object)
    else {
        return Ok(out);
    };

    let equips = tables.equipments.as_ref().unwrap();
    let eq_skills = tables.equipment_skills.as_ref().unwrap();
    let relic_skills = tables.relic_skills.as_ref().unwrap();

    for (hash_str, entry) in floats {
        let Ok(h) = hash_str.parse::<i32>() else {
            continue;
        };
        let ri = entry.get("ReadInfo");
        let rtype = ri
            .and_then(|r| r.get("Type"))
            .and_then(Value::as_str)
            .unwrap_or("None");
        let tkey = ri
            .and_then(|r| r.get("TriggerKey"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let idx = ri
            .and_then(|r| r.get("Index"))
            .and_then(Value::as_i64)
            .unwrap_or(0) as usize;

        let val = if rtype == "SkillEquip" {
            if let Some(eid) = equip_id {
                let sk_id = equips
                    .get(&eid)
                    .map(|eq| unwrap_excel_i64(eq.get("SkillID"), eid))
                    .unwrap_or(eid);
                eq_skills
                    .get(&(sk_id, superimposition))
                    .and_then(|row| row.get("ParamList"))
                    .and_then(Value::as_array)
                    .and_then(|plist| plist.get(idx))
                    .map(|p| unwrap_excel_f64(Some(p), 0.0))
                    .unwrap_or(0.0)
            } else {
                0.0
            }
        } else if rtype == "SkillRelic" {
            let (sid_opt, req_num) = if let Some((p0, p1)) = tkey.split_once('_') {
                (
                    p0.parse::<i64>().ok().or(relic_set_id),
                    p1.parse::<i64>().unwrap_or(relic_pieces),
                )
            } else {
                (relic_set_id, relic_pieces)
            };
            if let Some(sid) = sid_opt {
                relic_skills
                    .get(&(sid, req_num))
                    .and_then(|row| row.get("AbilityParamList"))
                    .and_then(Value::as_array)
                    .and_then(|plist| plist.get(idx))
                    .map(|p| unwrap_excel_f64(Some(p), 0.0))
                    .unwrap_or(0.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        out.insert(h, val);
    }

    Ok(out)
}

pub fn resolve_ability_local_dynamic_floats(ability: &Value) -> FxHashMap<i32, f64> {
    let mut out = FxHashMap::default();
    let Some(floats) = ability
        .get("DynamicValues")
        .and_then(|d| d.get("Floats"))
        .and_then(Value::as_object)
    else {
        return out;
    };
    for (hash_str, entry) in floats {
        let Ok(h) = hash_str.parse::<i32>() else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        if entry.get("Value").is_some() {
            out.insert(h, unwrap_excel_f64(entry.get("Value"), 0.0));
            continue;
        }
        if let Some(fv) = entry.get("FixedValue") {
            out.insert(h, unwrap_excel_f64(Some(fv), 0.0));
            continue;
        }
        if let Some(rtype) = entry
            .get("ReadInfo")
            .and_then(|r| r.get("Type"))
            .and_then(Value::as_str)
        {
            if rtype == "ClientOnly" {
                if let Some(v) = client_only_ability_default(h) {
                    out.insert(h, v);
                }
            } else if rtype == "None" {
                if let Some(v) = ability_none_default(h) {
                    out.insert(h, v);
                }
            }
        }
    }
    out
}

fn build_ability_stance_lists(
    skill_ids: &[i64],
    eff_levels: &FxHashMap<i64, i64>,
    skill_rows: &FxHashMap<(i64, i64), Value>,
    skill_ability_list: &[Value],
) -> FxHashMap<String, Vec<f64>> {
    let mut trigger_to_stance: FxHashMap<String, Vec<f64>> = FxHashMap::default();
    for &sid in skill_ids {
        let lv = eff_levels.get(&sid).copied().unwrap_or(1);
        let Some(row) = skill_rows.get(&(sid, lv)).or_else(|| skill_rows.get(&(sid, 1))) else {
            continue;
        };
        let tkey = row
            .get("SkillTriggerKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(ssl) = row.get("ShowStanceList").and_then(Value::as_array) else {
            continue;
        };
        if tkey.is_empty() || ssl.is_empty() {
            continue;
        }
        let vals: Vec<f64> = ssl
            .iter()
            .map(|v| unwrap_excel_f64(Some(v), 0.0))
            .collect();
        trigger_to_stance.insert(tkey.to_string(), vals);
    }
    let mut out = FxHashMap::default();
    for item in skill_ability_list {
        let sk_key = item.get("Skill").and_then(Value::as_str).unwrap_or("");
        let Some(stance_vec) = trigger_to_stance.get(sk_key) else {
            continue;
        };
        if let Some(ab_arr) = item.get("AbilityList").and_then(Value::as_array) {
            for ab_v in ab_arr {
                if let Some(ab_name) = ab_v.as_str() {
                    if !ab_name.is_empty() {
                        out.insert(ab_name.to_string(), stance_vec.clone());
                    }
                }
            }
        }
    }
    out
}

fn build_ability_stance_damage_types(
    skill_ids: &[i64],
    eff_levels: &FxHashMap<i64, i64>,
    skill_rows: &FxHashMap<(i64, i64), Value>,
    skill_ability_list: &[Value],
    top_ability_list: &[String],
) -> FxHashMap<String, Option<String>> {
    let mut trigger_to_sdt: FxHashMap<String, Option<String>> = FxHashMap::default();
    for &sid in skill_ids {
        let lv = eff_levels.get(&sid).copied().unwrap_or(1);
        let Some(row) = skill_rows.get(&(sid, lv)).or_else(|| skill_rows.get(&(sid, 1))) else {
            continue;
        };
        let tkey = row
            .get("SkillTriggerKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        if tkey.is_empty() {
            continue;
        }
        let sdt = row
            .get("StanceDamageType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        trigger_to_sdt.insert(tkey.to_string(), sdt);
    }
    let mut out = FxHashMap::default();
    for ab_name in top_ability_list {
        if !ab_name.is_empty() {
            out.insert(ab_name.clone(), None);
        }
    }
    for item in skill_ability_list {
        let sk_key = item.get("Skill").and_then(Value::as_str).unwrap_or("");
        let sdt = trigger_to_sdt.get(sk_key).cloned().flatten();
        if let Some(ab_arr) = item.get("AbilityList").and_then(Value::as_array) {
            for ab_v in ab_arr {
                if let Some(ab_name) = ab_v.as_str() {
                    if !ab_name.is_empty() {
                        out.insert(ab_name.to_string(), sdt.clone());
                    }
                }
            }
        }
    }
    out
}

fn node_uses_special_sp(node: &Value) -> bool {
    match node {
        Value::Object(obj) => {
            let t = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                t,
                "RPG.GameCore.ModifySpecialSP" | "RPG.GameCore.ByCompareSpecialSPRatio"
            ) {
                return true;
            }
            if matches!(
                obj.get("Property").and_then(Value::as_str),
                Some("CurrentSpecialSP" | "MaxSpecialSP")
            ) {
                return true;
            }
            obj.values().any(node_uses_special_sp)
        }
        Value::Array(arr) => arr.iter().any(node_uses_special_sp),
        _ => false,
    }
}

pub fn load_character(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    avatar_id: i64,
    eidolon: i64,
    trained_levels: Option<&FxHashMap<String, i64>>,
    enhanced: bool,
    disabled_traces: &[String],
) -> io::Result<CompiledCharacterSpec> {
    load_character_with_ex_ranks(
        tables,
        ability_index,
        avatar_id,
        eidolon,
        trained_levels,
        enhanced,
        disabled_traces,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn load_character_with_ex_ranks(
    tables: &mut ExcelTables,
    ability_index: &AbilityIndex,
    avatar_id: i64,
    eidolon: i64,
    trained_levels: Option<&FxHashMap<String, i64>>,
    enhanced: bool,
    disabled_traces: &[String],
    ex_ranks: &[i64],
) -> io::Result<CompiledCharacterSpec> {
    tables.ensure_avatars()?;
    tables.ensure_servants()?;
    tables.ensure_avatar_trees()?;
    tables.ensure_ranks()?;
    tables.ensure_ex_ranks()?;
    tables.ensure_avatar_skills()?;

    let av = tables
        .get_avatar_config(avatar_id, enhanced)?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("AvatarID {avatar_id} not found"),
            )
        })?;
    let json_path = av
        .get("JsonPath")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("AvatarID {avatar_id} missing JsonPath"),
            )
        })?
        .to_string();
    let cfg = tables.read_rel_json(&json_path)?.clone();
    let eff_levels =
        compute_effective_skill_levels(tables, avatar_id, eidolon, trained_levels, enhanced)?;

    let disabled_set: FxHashSet<String> = disabled_traces
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let dyn_floats = resolve_avatar_dynamic_floats_with_ex_ranks(
        tables,
        avatar_id,
        &cfg,
        eidolon,
        &eff_levels,
        enhanced,
        &disabled_set,
        ex_ranks,
    )?;

    let mut ability_names: Vec<String> = cfg
        .get("AbilityList")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let base_ability_set: FxHashSet<String> = ability_names.iter().cloned().collect();
    if let Some(sa_list) = cfg.get("SkillAbilityList").and_then(Value::as_array) {
        for item in sa_list {
            if let Some(ab_arr) = item.get("AbilityList").and_then(Value::as_array) {
                for ab_v in ab_arr {
                    if let Some(ab_name) = ab_v.as_str() {
                        let s = ab_name.to_string();
                        if !ability_names.contains(&s) {
                            ability_names.push(s);
                        }
                    }
                }
            }
        }
    }
    if let Some(lp_list) = cfg.get("LineupPrepareAbilityList").and_then(Value::as_array) {
        for ab_v in lp_list {
            if let Some(ab_name) = ab_v.as_str() {
                if !ab_name.is_empty() {
                    let s = ab_name.to_string();
                    if !ability_names.contains(&s) {
                        ability_names.push(s);
                    }
                }
            }
        }
    }

    let mut extra_passives = Vec::new();
    let mut extra_seen = FxHashSet::default();
    let tree_map = get_avatar_tree_map(tables, avatar_id, &av, enhanced);
    for (tk, rows) in &tree_map {
        if disabled_set.contains(tk) {
            continue;
        }
        for row in rows {
            let ab_n = row
                .get("AbilityName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let anchor_n = row
                .get("Anchor")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if disabled_set.contains(ab_n)
                || (!anchor_n.is_empty() && disabled_set.contains(anchor_n))
            {
                continue;
            }
            if !ab_n.is_empty()
                && !base_ability_set.contains(ab_n)
                && extra_seen.insert(ab_n.to_string())
            {
                extra_passives.push(ab_n.to_string());
                if !ability_names.contains(&ab_n.to_string()) {
                    ability_names.push(ab_n.to_string());
                }
            }
        }
    }

    let ranks = tables.ranks.as_ref().unwrap();
    if let Some(rlist) = av.get("RankIDList").and_then(Value::as_array) {
        for rid_v in rlist {
            let rid = unwrap_excel_i64(Some(rid_v), 0);
            let Some(r) = ranks.get(&rid) else {
                continue;
            };
            if unwrap_excel_i64(r.get("Rank"), 99) > eidolon {
                continue;
            }
            match r.get("RankAbility") {
                Some(Value::Array(arr)) => {
                    for ab_v in arr {
                        let ab_s = ab_v.as_str().unwrap_or("").trim();
                        if !ab_s.is_empty()
                            && !base_ability_set.contains(ab_s)
                            && extra_seen.insert(ab_s.to_string())
                        {
                            extra_passives.push(ab_s.to_string());
                            if !ability_names.contains(&ab_s.to_string()) {
                                ability_names.push(ab_s.to_string());
                            }
                        }
                    }
                }
                Some(Value::String(ab_s)) => {
                    let ab_s = ab_s.trim();
                    if !ab_s.is_empty()
                        && !base_ability_set.contains(ab_s)
                        && extra_seen.insert(ab_s.to_string())
                    {
                        extra_passives.push(ab_s.to_string());
                        if !ability_names.contains(&ab_s.to_string()) {
                            ability_names.push(ab_s.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if !ex_ranks.is_empty() {
        let ex_rank_rows = tables.ex_ranks.as_ref().unwrap();
        if let Some(rows) = ex_rank_rows.get(&avatar_id) {
            for r in rows {
                let ex_id = unwrap_excel_i64(r.get("PHFMCACHFIJ"), 0);
                if !ex_ranks.contains(&ex_id) {
                    continue;
                }
                if let Some(Value::Array(arr)) = r.get("NNFEGHLLEPH") {
                    for ab_v in arr {
                        let ab_s = ab_v.as_str().unwrap_or("").trim();
                        if !ab_s.is_empty()
                            && !base_ability_set.contains(ab_s)
                            && extra_seen.insert(ab_s.to_string())
                        {
                            extra_passives.push(ab_s.to_string());
                            if !ability_names.contains(&ab_s.to_string()) {
                                ability_names.push(ab_s.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut uses_special_sp = false;
    for ab_name in &ability_names {
        if let Some(ab) = ability_index.get_ability(ab_name) {
            if node_uses_special_sp(ab) {
                uses_special_sp = true;
                break;
            }
        }
    }

    let skill_ids: Vec<i64> = av
        .get("SkillList")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
        .unwrap_or_default();
    let sa_slice = cfg
        .get("SkillAbilityList")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ability_stance_lists = build_ability_stance_lists(
        &skill_ids,
        &eff_levels,
        tables.avatar_skills.as_ref().unwrap(),
        sa_slice,
    );
    let top_ability_list: Vec<String> = cfg
        .get("AbilityList")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let ability_stance_damage_types = build_ability_stance_damage_types(
        &skill_ids,
        &eff_levels,
        tables.avatar_skills.as_ref().unwrap(),
        sa_slice,
        &top_ability_list,
    );

    let servant_id = 10000 + avatar_id;
    let has_servant = tables.servants.as_ref().unwrap().contains_key(&servant_id);

    Ok(CompiledCharacterSpec {
        unit_id: avatar_id,
        is_servant: false,
        config: cfg,
        ability_names,
        dynamic_floats: dyn_floats,
        skill_levels: eff_levels,
        eidolon,
        unlocked_ranks: (1..=eidolon).collect(),
        servant_id: has_servant.then_some(servant_id),
        extra_passive_abilities: extra_passives,
        uses_special_sp,
        enhanced,
        ability_stance_lists,
        ability_stance_damage_types,
        disabled_traces: disabled_set,
    })
}

pub fn load_servant(
    tables: &mut ExcelTables,
    servant_id: i64,
    owner_avatar_id: Option<i64>,
    eidolon: i64,
    trained_levels: Option<&FxHashMap<String, i64>>,
) -> io::Result<CompiledCharacterSpec> {
    tables.ensure_servants()?;
    tables.ensure_servant_skills()?;
    let sv = tables
        .servants
        .as_ref()
        .unwrap()
        .get(&servant_id)
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("ServantID {servant_id} not found"),
            )
        })?;
    let cfg_path = sv
        .get("Config")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ServantID {servant_id} missing Config"),
            )
        })?
        .to_string();
    let cfg = tables.read_rel_json(&cfg_path)?.clone();
    let aid = owner_avatar_id.unwrap_or(servant_id - 10000);
    let eff_levels =
        compute_effective_skill_levels(tables, aid, eidolon, trained_levels, false)?;
    let dyn_floats = resolve_servant_dynamic_floats(
        tables,
        servant_id,
        &cfg,
        Some(aid),
        eidolon,
        &eff_levels,
    )?;

    let mut ability_names: Vec<String> = cfg
        .get("AbilityList")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let top_ability_list = ability_names.clone();
    if let Some(sa_list) = cfg.get("SkillAbilityList").and_then(Value::as_array) {
        for item in sa_list {
            if let Some(ab_arr) = item.get("AbilityList").and_then(Value::as_array) {
                for ab_v in ab_arr {
                    if let Some(ab_name) = ab_v.as_str() {
                        let s = ab_name.to_string();
                        if !ability_names.contains(&s) {
                            ability_names.push(s);
                        }
                    }
                }
            }
        }
    }

    let skill_ids: Vec<i64> = sv
        .get("SkillIDList")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
        .unwrap_or_default();
    let sa_slice = cfg
        .get("SkillAbilityList")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ability_stance_lists = build_ability_stance_lists(
        &skill_ids,
        &eff_levels,
        tables.servant_skills.as_ref().unwrap(),
        sa_slice,
    );
    let ability_stance_damage_types = build_ability_stance_damage_types(
        &skill_ids,
        &eff_levels,
        tables.servant_skills.as_ref().unwrap(),
        sa_slice,
        &top_ability_list,
    );

    Ok(CompiledCharacterSpec {
        unit_id: servant_id,
        is_servant: true,
        config: cfg,
        ability_names,
        dynamic_floats: dyn_floats,
        skill_levels: eff_levels,
        eidolon,
        unlocked_ranks: (1..=eidolon).collect(),
        servant_id: None,
        extra_passive_abilities: Vec::new(),
        uses_special_sp: false,
        enhanced: false,
        ability_stance_lists,
        ability_stance_damage_types,
        disabled_traces: FxHashSet::default(),
    })
}

pub fn get_servant_base_inheritance(
    tables: &mut ExcelTables,
    servant_id: i64,
    eidolon: i64,
) -> io::Result<ServantInheritance> {
    tables.ensure_servants()?;
    tables.ensure_avatar_skills()?;
    let sv = tables
        .servants
        .as_ref()
        .unwrap()
        .get(&servant_id)
        .cloned()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("ServantID {servant_id} not found"),
            )
        })?;
    let aid = servant_id - 10000;
    let eff_levels = compute_effective_skill_levels(tables, aid, eidolon, None, false)?;
    let av_skills = tables.avatar_skills.as_ref().unwrap();

    let parse_expr = |val: Option<&Value>, skill_id_key: &str| -> f64 {
        let s = val.and_then(Value::as_str).unwrap_or("0").trim();
        if let Some(rest) = s.strip_prefix('#') {
            let idx = rest.parse::<usize>().unwrap_or(1).saturating_sub(1);
            let sk_id = unwrap_excel_i64(sv.get(skill_id_key), 0);
            let lv = eff_levels.get(&sk_id).copied().unwrap_or(10);
            if let Some(row) = av_skills
                .get(&(sk_id, lv))
                .or_else(|| av_skills.get(&(sk_id, 1)))
            {
                return row
                    .get("ParamList")
                    .and_then(Value::as_array)
                    .and_then(|p| p.get(idx))
                    .map(|v| unwrap_excel_f64(Some(v), 0.0))
                    .unwrap_or(0.0);
            }
            0.0
        } else {
            s.parse::<f64>().unwrap_or(0.0)
        }
    };

    Ok(ServantInheritance {
        hp_base: parse_expr(sv.get("HPBase"), "HPSkill"),
        hp_inherit: parse_expr(sv.get("HPInherit"), "HPSkill"),
        speed_base: parse_expr(sv.get("SpeedBase"), "SpeedSkill"),
        speed_inherit: parse_expr(sv.get("SpeedInherit"), "SpeedSkill"),
    })
}

pub fn get_equipment_ability<'a>(
    tables: &mut ExcelTables,
    ability_index: &'a AbilityIndex,
    equip_id: i64,
    superimposition: i64,
) -> io::Result<Option<(String, &'a Value, FxHashMap<i32, f64>)>> {
    tables.ensure_equipments()?;
    let sk_id = tables
        .equipments
        .as_ref()
        .unwrap()
        .get(&equip_id)
        .map(|eq| unwrap_excel_i64(eq.get("SkillID"), equip_id))
        .unwrap_or(equip_id);
    let ab_name = tables
        .equipment_skills
        .as_ref()
        .unwrap()
        .get(&(sk_id, superimposition))
        .and_then(|r| r.get("AbilityName"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ab_name.is_empty() {
        return Ok(None);
    }
    let Some(ab) = ability_index.get_ability(&ab_name) else {
        return Ok(None);
    };
    let dyn_map = resolve_ability_dynamic_floats(
        tables,
        ab,
        Some(equip_id),
        superimposition,
        None,
        4,
    )?;
    Ok(Some((ab_name, ab, dyn_map)))
}

pub fn get_relic_ability<'a>(
    tables: &mut ExcelTables,
    ability_index: &'a AbilityIndex,
    set_id: i64,
    pieces: i64,
) -> io::Result<Option<(String, &'a Value, FxHashMap<i32, f64>)>> {
    tables.ensure_relics()?;
    let ab_name = tables
        .relic_skills
        .as_ref()
        .unwrap()
        .get(&(set_id, pieces))
        .and_then(|r| r.get("AbilityName"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ab_name.is_empty() {
        return Ok(None);
    }
    let Some(ab) = ability_index.get_ability(&ab_name) else {
        return Ok(None);
    };
    let dyn_map = resolve_ability_dynamic_floats(
        tables,
        ab,
        None,
        1,
        Some(set_id),
        pieces,
    )?;
    Ok(Some((ab_name, ab, dyn_map)))
}
