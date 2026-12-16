//! Player/Servant replay timeline, skill classification, and entry technique inference.

use crate::v2_log::V2BattleLog;
use hsr_data::excel::{normalize_element, unwrap_excel_f64, unwrap_excel_i64};
use hsr_data::stage::CompiledStageSpec;
use hsr_data::GameDataLoader;
use hsr_kernel::simulator::{ReplayActionEntry, ReplayPlan, ReplayTurnMeta, ReplayUltEntry};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::collections::VecDeque;
use super::{base_enemy_name, TimelineItem};

pub(crate) fn collect_skill_classification(
    loader: &mut GameDataLoader,
) -> (
    FxHashSet<i64>,       // friend_select_all
    FxHashSet<i64>,       // friend_select_ultra
    FxHashSet<i64>,       // enemy_select_ultra
    FxHashSet<i64>,       // common_ultra
    FxHashMap<i64, String>, // servant_trajectory_skills: sid -> servant_name
    FxHashMap<i64, String>, // avatar_damage_types: avatar_id -> normalized element
    FxHashMap<i64, String>, // avatar_skill_effects: sid -> AttackType
    FxHashMap<i64, String>, // servant_skill_effects: sid -> AttackType
    FxHashMap<i64, String>, // avatar_skill_target_type: sid -> TargetType
    FxHashMap<i64, f64>,    // skill_maze_show_stance: avatar_id -> ShowStanceList[0]
    FxHashMap<i64, (f64, f64)>, // avatar_skill_stance_pairs: sid -> (primary, sub)
    FxHashMap<i64, String>, // avatar_skill_trigger_keys: sid -> SkillTriggerKey
) {
    let mut friend_select_all = FxHashSet::default();
    let mut friend_select_ultra = FxHashSet::default();
    let mut enemy_select_ultra = FxHashSet::default();
    let mut common_ultra = FxHashSet::default();
    let mut servant_trajectory_skills = FxHashMap::default();
    let mut avatar_damage_types = FxHashMap::default();
    let mut avatar_skill_effects = FxHashMap::default();
    let mut servant_skill_effects = FxHashMap::default();
    let mut avatar_skill_target_type = FxHashMap::default();
    let mut skill_maze_show_stance = FxHashMap::default();
    let mut avatar_skill_stance_pairs = FxHashMap::default();
    let mut avatar_skill_trigger_keys = FxHashMap::default();

    let _ = loader.tables.ensure_avatars();
    loader.tables.ensure_enhanced_avatars();
    let _ = loader.tables.ensure_avatar_skills();
    let _ = loader.tables.ensure_servants();
    let _ = loader.tables.ensure_servant_skills();
    loader.tables.ensure_common_skill_pools();

    if let Some(pools) = &loader.tables.common_skill_pools {
        for defs in pools.values() {
            for d in defs {
                if d.skill_type == "Ultra" && d.skill_id > 0 {
                    common_ultra.insert(d.skill_id);
                }
            }
        }
    }

    if let Some(av_skills) = &loader.tables.avatar_skills {
        for (&(sid, lv), row) in av_skills {
            if lv == 1 {
                if let Some(tkey) = row.get("SkillTriggerKey").and_then(Value::as_str) {
                    if !tkey.is_empty() {
                        avatar_skill_trigger_keys.insert(sid, tkey.to_string());
                    }
                }
                if let Some(se) = row.get("SkillEffect").and_then(Value::as_str) {
                    if !se.is_empty() {
                        avatar_skill_effects.insert(sid, se.to_string());
                    }
                }
                if let Some(ssl) = row.get("ShowStanceList").and_then(Value::as_array) {
                    let vals: Vec<f64> = ssl
                        .iter()
                        .map(|v| unwrap_excel_f64(Some(v), 0.0))
                        .collect();
                    if !vals.is_empty() {
                        let pri = if vals[0] > 0.0 {
                            vals[0]
                        } else {
                            vals.iter().copied().fold(0.0, f64::max)
                        };
                        let sub = if vals.len() >= 2 && vals[1] > 0.0 {
                            vals[1]
                        } else {
                            pri
                        };
                        if pri > 0.0 {
                            avatar_skill_stance_pairs.insert(sid, (pri, sub));
                        }
                    }
                }
            }
        }
    }

    let mut avatar_ids: Vec<(i64, bool)> = Vec::new();
    if let Some(avs) = &loader.tables.avatars {
        for (&aid, row) in avs {
            avatar_ids.push((aid, false));
            if let Some(dt) = row.get("DamageType").and_then(Value::as_str) {
                let norm = normalize_element(dt);
                if !norm.is_empty() {
                    avatar_damage_types.insert(aid, norm.to_string());
                }
            }
        }
    }
    if let Some(enh) = &loader.tables.enhanced_avatars {
        for &aid in enh.keys() {
            avatar_ids.push((aid, true));
        }
    }

    for (aid, enh) in avatar_ids {
        let Ok(Some(av_row)) = loader.tables.get_avatar_config(aid, enh) else {
            continue;
        };
        let jp = av_row
            .get("JsonPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let sids: Vec<i64> = av_row
            .get("SkillList")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
            .unwrap_or_default();

        if let Some(av_skills) = &loader.tables.avatar_skills {
            for &sid in &sids {
                if let Some(row) = av_skills.get(&(sid, 1)) {
                    if row.get("SkillTriggerKey").and_then(Value::as_str) == Some("SkillMaze") {
                        if let Some(st_list) = row.get("ShowStanceList").and_then(Value::as_array) {
                            for sv in st_list {
                                let v = unwrap_excel_f64(Some(sv), 0.0);
                                if v > 0.0 {
                                    skill_maze_show_stance.entry(aid).or_insert(v);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if jp.is_empty() {
            continue;
        }
        let Ok(cfg) = loader.tables.read_rel_json(&jp).cloned() else {
            continue;
        };
        let mut ttype_by_name: FxHashMap<String, (String, String)> = FxHashMap::default();
        if let Some(slist) = cfg.get("SkillList").and_then(Value::as_array) {
            for sk in slist {
                let tname = sk.get("Name").and_then(Value::as_str).unwrap_or("");
                let tt = sk
                    .get("TargetInfo")
                    .and_then(|t| t.get("TargetType"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let st = sk.get("SkillType").and_then(Value::as_str).unwrap_or("");
                if !tname.is_empty() && !tt.is_empty() {
                    ttype_by_name.insert(tname.to_string(), (tt.to_string(), st.to_string()));
                }
            }
        }
        if let Some(av_skills) = &loader.tables.avatar_skills {
            for &sid in &sids {
                if let Some(row) = av_skills.get(&(sid, 1)) {
                    let tkey = row
                        .get("SkillTriggerKey")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if let Some((tt, st)) = ttype_by_name.get(tkey) {
                        avatar_skill_target_type.insert(sid, tt.clone());
                        if tt == "FriendSelect" {
                            friend_select_all.insert(sid);
                            if st == "Ultra" {
                                friend_select_ultra.insert(sid);
                            }
                        } else if tt == "EnemySelect" && st == "Ultra" {
                            enemy_select_ultra.insert(sid);
                        }
                    }
                }
            }
        }
    }

    // Servants
    let mut passive_sv_triggers: FxHashSet<(i64, String)> = FxHashSet::default();
    let mut sv_cfgs: Vec<(i64, String, Vec<i64>)> = Vec::new();
    if let Some(svs) = &loader.tables.servants {
        for (&sv_id, row) in svs {
            let jp = row
                .get("Config")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sids = row
                .get("SkillIDList")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| unwrap_excel_i64(Some(v), 0)).collect())
                .unwrap_or_default();
            sv_cfgs.push((sv_id, jp, sids));
        }
    }
    for (sv_id, jp, sids) in sv_cfgs {
        if jp.is_empty() {
            continue;
        }
        let Ok(cfg) = loader.tables.read_rel_json(&jp).cloned() else {
            continue;
        };
        let mut fs_triggers = FxHashSet::default();
        if let Some(slist) = cfg.get("SkillList").and_then(Value::as_array) {
            for sk in slist {
                let tname = sk.get("Name").and_then(Value::as_str).unwrap_or("");
                if sk.get("UseType").and_then(Value::as_str) == Some("Passive") && !tname.is_empty() {
                    passive_sv_triggers.insert((sv_id, tname.to_string()));
                }
                if sk
                    .get("TargetInfo")
                    .and_then(|t| t.get("TargetType"))
                    .and_then(Value::as_str)
                    == Some("FriendSelect")
                    && !tname.is_empty()
                {
                    fs_triggers.insert(tname.to_string());
                }
            }
        }
        if let Some(sv_skills) = &loader.tables.servant_skills {
            for &sid in &sids {
                if let Some(row) = sv_skills.get(&(sid, 1)) {
                    let tkey = row
                        .get("SkillTriggerKey")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if fs_triggers.contains(tkey) {
                        friend_select_all.insert(sid);
                    }
                }
            }
        }
    }
    if let Some(sv_skills) = &loader.tables.servant_skills {
        for (&(sid, lv), row) in sv_skills {
            if lv != 1 {
                continue;
            }
            if let Some(ssl) = row.get("ShowStanceList").and_then(Value::as_array) {
                let vals: Vec<f64> = ssl
                    .iter()
                    .map(|v| unwrap_excel_f64(Some(v), 0.0))
                    .collect();
                if !vals.is_empty() {
                    let pri = if vals[0] > 0.0 {
                        vals[0]
                    } else {
                        vals.iter().copied().fold(0.0, f64::max)
                    };
                    let sub = if vals.len() >= 2 && vals[1] > 0.0 {
                        vals[1]
                    } else {
                        pri
                    };
                    if pri > 0.0 {
                        avatar_skill_stance_pairs.entry(sid).or_insert((pri, sub));
                    }
                }
            }
            if let Some(se) = row.get("SkillEffect").and_then(Value::as_str) {
                if !se.is_empty() {
                    servant_skill_effects.insert(sid, se.to_string());
                }
            }
            if let Some(at) = row.get("AttackType").and_then(Value::as_str) {
                if at == "Servant" && sid > 0 {
                    let sv_id = sid / 100;
                    let tkey = row
                        .get("SkillTriggerKey")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !passive_sv_triggers.contains(&(sv_id, tkey)) {
                        servant_trajectory_skills
                            .entry(sid)
                            .or_insert_with(|| loader.tables.get_servant_name(sv_id));
                    }
                }
            }
        }
    }

    (
        friend_select_all,
        friend_select_ultra,
        enemy_select_ultra,
        common_ultra,
        servant_trajectory_skills,
        avatar_damage_types,
        avatar_skill_effects,
        servant_skill_effects,
        avatar_skill_target_type,
        skill_maze_show_stance,
        avatar_skill_stance_pairs,
        avatar_skill_trigger_keys,
    )
}

pub(crate) fn resolve_v2_maze_buffs_and_entry(
    loader: &mut GameDataLoader,
    log: &V2BattleLog,
    team_uids: &[i64],
    avatar_damage_types: &FxHashMap<i64, String>,
    skill_maze_show_stance: &FxHashMap<i64, f64>,
) -> (Vec<i64>, Option<String>, f64, Option<i64>) {
    let mut auto_extra = Vec::new();
    let mut seen_extra = FxHashSet::default();
    let mut entry_element: Option<String> = None;
    let mut entry_toughness: f64 = 10.0;
    let mut entry_actor_uid: Option<i64> = None;

    let _ = loader.tables.ensure_stage_tables();
    let mb_by_id: FxHashMap<i64, Value> = loader
        .tables
        .try_read_excel_rows("MazeBuff.json")
        .iter()
        .filter_map(|r| {
            let id = unwrap_excel_i64(r.get("ID"), 0);
            if id > 0 {
                Some((id, r.clone()))
            } else {
                None
            }
        })
        .collect();
    let mut amb_by_id: FxHashMap<i64, Value> = FxHashMap::default();
    for r in loader.tables.try_read_excel_rows("AvatarMazeBuff.json") {
        let id = unwrap_excel_i64(r.get("ID"), 0);
        let lv = unwrap_excel_i64(r.get("Lv"), 0);
        if id > 0 && (!amb_by_id.contains_key(&id) || lv == 1) {
            amb_by_id.insert(id, r.clone());
        }
    }
    let global_append_mb_ids: FxHashSet<i64> = loader
        .tables
        .try_read_excel_rows("AvatarGlobalBuffConfig.json")
        .iter()
        .filter(|r| {
            r.get("AppendAvatarToBattle")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .map(|r| unwrap_excel_i64(r.get("MazeBuffID"), 0))
        .filter(|&id| id > 0)
        .collect();

    for &bid in &log.meta.maze_buff_ids {
        if bid <= 0 {
            continue;
        }
        if let Some(mb_row) = mb_by_id.get(&bid) {
            let bkey = mb_row
                .get("InBattleBindingKey")
                .and_then(Value::as_str)
                .unwrap_or("");
            let btype = mb_row
                .get("InBattleBindingType")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mtype = mb_row
                .get("MazeBuffType")
                .and_then(Value::as_str)
                .unwrap_or("");
            let prefix = "StageAbility_MazeCommon_EnterBattle_";
            if let Some(raw_elem) = bkey.strip_prefix(prefix) {
                let elem = match raw_elem {
                    "Physical" => Some("Physical"),
                    "Fire" => Some("Fire"),
                    "Ice" => Some("Ice"),
                    "Thunder" | "Lightning" => Some("Lightning"),
                    "Wind" => Some("Wind"),
                    "Quantum" => Some("Quantum"),
                    "Imaginary" => Some("Imaginary"),
                    "IgnoreWeakness" => Some("IgnoreWeakness"),
                    "NoWeakness" => Some("NoWeakness"),
                    _ => None,
                };
                if let Some(el) = elem {
                    if entry_element.is_none() {
                        entry_element = Some(el.to_string());
                    }
                }
            } else if mtype == "Level"
                && matches!(
                    btype,
                    "StageAbilityBeforeCharacterBorn" | "StageAbilityAfterCharacterBorn"
                )
                && !bkey.starts_with("StageAbility_MazeCommon_")
                && seen_extra.insert(bid)
            {
                auto_extra.push(bid);
            }
        }
        if global_append_mb_ids.contains(&bid)
            && amb_by_id.contains_key(&bid)
            && seen_extra.insert(bid)
        {
            auto_extra.push(bid);
        }
    }

    let mut deltas = Vec::new();
    for (&euid, &obs_st) in &log.meta.pre_battle_stance {
        let max_st = log.meta.wave0_max_stance.get(&euid).copied().unwrap_or(0.0);
        if max_st > obs_st && obs_st > 0.0 {
            deltas.push(((max_st - obs_st) * 100.0).round() / 100.0);
        }
    }
    if !deltas.is_empty() {
        deltas.sort_by(|a, b| a.total_cmp(b));
        entry_toughness = deltas[deltas.len() / 2];
    } else if entry_element.as_deref() == Some("NoWeakness") {
        entry_toughness = 0.0;
    }

    if let Some(ref ee) = entry_element {
        let matching: Vec<i64> = team_uids
            .iter()
            .copied()
            .filter(|u| avatar_damage_types.get(u).map(String::as_str) == Some(ee.as_str()))
            .collect();
        if matching.len() == 1 {
            entry_actor_uid = Some(matching[0]);
        } else if !matching.is_empty() && entry_toughness > 10.0 {
            let maze_cands: Vec<(i64, f64)> = matching
                .iter()
                .filter_map(|&u| skill_maze_show_stance.get(&u).map(|&st| (u, st)))
                .filter(|&(_, st)| st > 0.0)
                .collect();
            if maze_cands.len() == 1 {
                let (u, base_st) = maze_cands[0];
                entry_actor_uid = Some(u);
                if entry_toughness > base_st + 1e-3 {
                    entry_toughness = base_st;
                }
            }
        }
    }
    if let Some(auid) = entry_actor_uid {
        if entry_toughness > 10.0 {
            if let Some(&base_st) = skill_maze_show_stance.get(&auid) {
                if base_st > 0.0 && entry_toughness > base_st + 1e-3 {
                    entry_toughness = base_st;
                }
            }
        }
    }

    (auto_extra, entry_element, entry_toughness, entry_actor_uid)
}

pub(crate) fn infer_entry_technique_stance_from_log(
    stage_spec: Option<&CompiledStageSpec>,
    enemy_uid_map: &FxHashMap<i64, String>,
    log: &V2BattleLog,
    avatar_damage_types: &FxHashMap<i64, String>,
    avatar_skill_stance_pairs: &FxHashMap<i64, (f64, f64)>,
) -> (Option<String>, f64) {
    let mut entry_element: Option<String> = None;
    let mut entry_toughness: f64 = 10.0;
    let Some(st) = stage_spec else {
        return (entry_element, entry_toughness);
    };
    if st.waves.is_empty() {
        return (entry_element, entry_toughness);
    }

    let mut w0_by_name: FxHashMap<String, Vec<&hsr_data::stage::CompiledMonsterSpec>> =
        FxHashMap::default();
    let mut seen_mids: FxHashMap<String, FxHashSet<i64>> = FxHashMap::default();
    for m in st.waves[0]
        .monsters
        .iter()
        .chain(st.waves[0].summon_monsters.values())
        .chain(st.summon_monsters.values())
    {
        if seen_mids.entry(m.name.clone()).or_default().insert(m.monster_id) {
            w0_by_name.entry(m.name.clone()).or_default().push(m);
        }
    }

    let first_spawn_seq = log
        .enemy_spawns
        .iter()
        .find(|s| s.is_mid_battle_summon)
        .map(|s| s.seq)
        .unwrap_or(u64::MAX);

    let mut first_skill_info: Option<(i64, i64)> = None;
    let mut first_skill_done = false;
    let mut first_skill_stance_obs: FxHashMap<i64, f64> = FxHashMap::default();
    let mut init_enemy_first_stance: Vec<(i64, i64, i64, f64, usize)> = Vec::new();
    let mut init_stance_seen: FxHashSet<i64> = FxHashSet::default();
    let mut cur_player_sk: Option<(i64, i64, usize)> = None;
    let mut atk_seq_counter = 0usize;
    let mut skill_atk_dmgs: FxHashMap<usize, FxHashMap<i64, f64>> = FxHashMap::default();

    let mut si = 0usize;
    let mut sci = 0usize;
    let mut di = 0usize;
    loop {
        let ns = log.skill_uses.get(si).map(|x| x.seq).unwrap_or(u64::MAX);
        let nsc = log.stat_changes.get(sci).map(|x| x.seq).unwrap_or(u64::MAX);
        let nd = log.damages.get(di).map(|x| x.seq).unwrap_or(u64::MAX);
        let m = ns.min(nsc).min(nd);
        if m == u64::MAX {
            break;
        }
        if m == ns {
            let s = &log.skill_uses[si];
            si += 1;
            if !s.battle_started || s.skill_config_id <= 0 {
                continue;
            }
            if s.actor_team == "Player" && !matches!(s.skill_type.as_str(), "Maze" | "MazeNormal") {
                if first_skill_info.is_none() {
                    first_skill_info = Some((s.skill_config_id, s.actor_uid));
                } else if !first_skill_done {
                    first_skill_done = true;
                }
                atk_seq_counter += 1;
                cur_player_sk = Some((s.skill_config_id, s.actor_uid, atk_seq_counter));
            } else if s.actor_team == "Enemy" {
                if first_skill_info.is_some() && !first_skill_done {
                    first_skill_done = true;
                }
                cur_player_sk = None;
            }
        } else if m == nd {
            let d = &log.damages[di];
            di += 1;
            if d.battle_started && d.attacker_team == "Player" && d.target_team == "Enemy" {
                if let Some((_, _, aseq)) = cur_player_sk {
                    *skill_atk_dmgs
                        .entry(aseq)
                        .or_default()
                        .entry(d.target_uid)
                        .or_insert(0.0) += d.damage;
                }
            }
        } else {
            let sc = &log.stat_changes[sci];
            sci += 1;
            if !sc.battle_started || sc.entity.team != "Enemy" {
                continue;
            }
            if sc.prop_type == "CurrentStance" && sc.prop_value > 0.0 {
                let euid = sc.entity.uid;
                if first_skill_info.is_some() && !first_skill_done {
                    first_skill_stance_obs.entry(euid).or_insert(sc.prop_value);
                }
                if sc.seq < first_spawn_seq {
                    if let Some((sk_id, sk_uid, aseq)) = cur_player_sk {
                        if init_stance_seen.insert(euid) {
                            init_enemy_first_stance.push((euid, sk_id, sk_uid, sc.prop_value, aseq));
                        }
                    }
                }
            }
        }
    }

    if let Some((sk_id, sk_caster_uid)) = first_skill_info {
        if !first_skill_stance_obs.is_empty() {
            let sk_stance = avatar_skill_stance_pairs
                .get(&sk_id)
                .map(|&(p, _)| p)
                .unwrap_or(0.0);
            if sk_stance > 0.0 {
                for (euid, new_stance) in &first_skill_stance_obs {
                    if let Some(enm) = enemy_uid_map.get(euid) {
                        let bnm = base_enemy_name(enm);
                        if let Some(specs) = w0_by_name.get(bnm) {
                            for m_spec in specs {
                                if m_spec.toughness > 0.0 {
                                    let missing = m_spec.toughness - sk_stance - *new_stance;
                                    if missing >= 15.0 {
                                        entry_toughness = (missing * 10.0).round() / 10.0;
                                        entry_element = avatar_damage_types.get(&sk_caster_uid).cloned();
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if entry_element.is_some() {
                        break;
                    }
                }
            }
        }
    }

    if entry_element.is_none() && !init_enemy_first_stance.is_empty() {
        for (euid, sk_id, sk_uid, new_stance, aseq) in init_enemy_first_stance {
            let Some(&(pri_st, sub_st)) = avatar_skill_stance_pairs.get(&sk_id) else {
                continue;
            };
            let Some(elem) = avatar_damage_types.get(&sk_uid) else {
                continue;
            };
            let Some(enm) = enemy_uid_map.get(&euid) else {
                continue;
            };
            let bnm = base_enemy_name(enm);
            let mut is_primary = true;
            if (pri_st - sub_st).abs() > 1e-6 {
                if let Some(dmgs) = skill_atk_dmgs.get(&aseq) {
                    if dmgs.len() >= 2 {
                        let max_d = dmgs.values().copied().fold(0.0, f64::max);
                        let e_d = dmgs.get(&euid).copied().unwrap_or(0.0);
                        if max_d > 0.0 && e_d < max_d * 0.8 {
                            is_primary = false;
                        }
                    }
                }
            }
            let sk_stance = if is_primary { pri_st } else { sub_st };
            if let Some(specs) = w0_by_name.get(bnm) {
                for m_spec in specs {
                    if m_spec.toughness <= 0.0 {
                        continue;
                    }
                    let has_weak = m_spec.weaknesses.iter().any(|w| {
                        let nw = if w == "Thunder" { "Lightning" } else { w.as_str() };
                        nw == elem
                    });
                    if !has_weak {
                        continue;
                    }
                    let missing = m_spec.toughness - sk_stance - new_stance;
                    if missing >= 15.0 {
                        entry_toughness = (missing * 10.0).round() / 10.0;
                        entry_element = Some(elem.clone());
                        break;
                    }
                }
            }
            if entry_element.is_some() {
                break;
            }
        }
    }

    (entry_element, entry_toughness)
}

fn infer_friend_select_target_uid(
    log: &V2BattleLog,
    skill_idx: usize,
    caster_uid: i64,
) -> Option<i64> {
    let cur_seq = log.skill_uses[skill_idx].seq;
    let t_cur_ms = log.skill_uses[skill_idx].time_ms;
    let next_skill_seq = log
        .skill_uses
        .get(skill_idx + 1)
        .map(|s| s.seq)
        .unwrap_or(u64::MAX);
    let next_skill_ms = log.skill_uses.get(skill_idx + 1).and_then(|s| s.time_ms);
    let next_turn_seq = log
        .turns
        .iter()
        .find(|t| t.seq > cur_seq)
        .map(|t| t.seq)
        .unwrap_or(u64::MAX);
    let end_seq = next_skill_seq.min(next_turn_seq);
    let t_next_ms = if next_skill_seq <= next_turn_seq {
        next_skill_ms
    } else {
        None
    };

    let mut self_delay_uid: Option<i64> = None;
    let mut sp_fallback_uid: Option<i64> = None;
    let mut post_stats: Vec<(usize, i64, String, f64)> = Vec::new();

    let start_pos = log.stat_changes.partition_point(|s| s.seq <= cur_seq);
    for j in start_pos..log.stat_changes.len() {
        let sc = &log.stat_changes[j];
        if sc.seq >= end_seq {
            break;
        }
        if let (Some(tc), Some(tn), Some(te)) = (t_cur_ms, t_next_ms, sc.time_ms) {
            if (tn - te) >= 0.0 && (tn - te) <= 50.0 && (te - tc) >= 200.0 {
                continue;
            }
        }
        if sc.entity.team == "Enemy" && sc.prop_type == "ActionDelay" {
            break;
        }
        if sc.entity.team != "Player" {
            continue;
        }
        let u = sc.entity.uid;
        if sc.prop_type == "ActionDelay" && u > 0 {
            if u == caster_uid && sc.prop_value > 0.0 {
                break;
            }
            if sc.prop_value > 0.0 {
                let mut has_enemy_delay = false;
                for k in (j + 1)..(j + 12).min(log.stat_changes.len()) {
                    let sck = &log.stat_changes[k];
                    if sck.prop_type != "ActionDelay" {
                        break;
                    }
                    if sck.entity.team == "Enemy" {
                        has_enemy_delay = true;
                        break;
                    }
                }
                if has_enemy_delay {
                    break;
                }
            }
            if u != caster_uid {
                return Some(u);
            }
            if self_delay_uid.is_none() {
                self_delay_uid = Some(u);
            }
        } else if sp_fallback_uid.is_none()
            && sc.prop_type == "CurrentSP"
            && u > 0
            && u != caster_uid
            && sc.prop_value > 0.0
        {
            sp_fallback_uid = Some(u);
        } else if u > 0
            && u != caster_uid
            && !matches!(
                sc.prop_type.as_str(),
                "ActionDelay"
                    | "CurrentSP"
                    | "CurrentSpecialSP"
                    | "CurExtraSpecialSP"
                    | "StatusResistance"
            )
        {
            post_stats.push((j, u, sc.prop_type.clone(), sc.prop_value));
        }
    }

    if !post_stats.is_empty() {
        let mut seen_post: FxHashMap<(i64, String), f64> = FxHashMap::default();
        let mut pos_events: Vec<(i64, String, i64)> = Vec::new();
        for (j_idx, u_int, ptype, val) in post_stats {
            let key = (u_int, ptype.clone());
            let prev_val = if let Some(&pv) = seen_post.get(&key) {
                Some(pv)
            } else {
                let mut found_prev = None;
                for k in (0..start_pos).rev() {
                    let sck = &log.stat_changes[k];
                    if sck.entity.team == "Player"
                        && sck.entity.uid == u_int
                        && sck.prop_type == ptype
                    {
                        found_prev = Some(sck.prop_value);
                        break;
                    }
                }
                found_prev
            };
            let _ = j_idx;
            seen_post.insert(key, val);
            if prev_val.is_none_or(|pv| val > pv + 1e-6) {
                let delta_q = ((val - prev_val.unwrap_or(0.0)) * 1e6).round() as i64;
                pos_events.push((u_int, ptype, delta_q));
            }
        }
        if !pos_events.is_empty() {
            let mut by_delta: FxHashMap<(String, i64), FxHashSet<i64>> = FxHashMap::default();
            let mut unique_uids = FxHashSet::default();
            for (u_int, ptype, dq) in &pos_events {
                by_delta
                    .entry((ptype.clone(), *dq))
                    .or_default()
                    .insert(*u_int);
                unique_uids.insert(*u_int);
            }
            for (u_int, ptype, dq) in &pos_events {
                if by_delta
                    .get(&(ptype.clone(), *dq))
                    .is_some_and(|s| s.len() == 1)
                {
                    return Some(*u_int);
                }
            }
            if unique_uids.len() == 1 {
                return unique_uids.into_iter().next();
            }
        }
    }

    self_delay_uid.or(sp_fallback_uid)
}



#[allow(clippy::too_many_arguments)]
pub(crate) fn build_replay_plan(
    loader: &mut GameDataLoader,
    log: &V2BattleLog,
    enemy_uid_map: &FxHashMap<i64, String>,
    player_uid_to_name: &FxHashMap<i64, String>,
    player_actors: &FxHashSet<String>,
    friend_select_all: &FxHashSet<i64>,
    enemy_select_ultra: &FxHashSet<i64>,
    common_ultra: &FxHashSet<i64>,
    servant_trajectory_skills: &FxHashMap<i64, String>,
    avatar_skill_effects: &FxHashMap<i64, String>,
    servant_skill_effects: &FxHashMap<i64, String>,
    avatar_skill_target_type: &FxHashMap<i64, String>,
    final_av_cutoff: f64,
) -> (ReplayPlan, Vec<(f64, i32, i32, String)>) {

    // 3. Extract Player/Servant targets & Timeline (for ReplayPlan)
    let mut player_skill_targets: Vec<(i64, Vec<String>)> = Vec::new();
    let mut servant_fs_targets: FxHashMap<i64, VecDeque<Vec<String>>> = FxHashMap::default();
    let mut battle_event_action_plan: Vec<(f64, i32, i32, String)> = Vec::new();

    for (idx, sk) in log.skill_uses.iter().enumerate() {
        if !sk.battle_started || sk.av > final_av_cutoff {
            continue;
        }
        if sk.skill_config_id <= 0 || matches!(sk.skill_type.as_str(), "Maze" | "MazeNormal") {
            continue;
        }
        if (sk.actor_uid == 0 && sk.skill_config_id >= 1_000_000)
            || matches!(
                sk.caster_entity_type.as_str(),
                "BattleEvent" | "LevelEntity"
            )
        {
            if sk.actor_uid == 0 && sk.skill_config_id >= 1_000_000 {
                let sel_enemy = sk
                    .selected_target
                    .as_ref()
                    .filter(|st| st.team == "Enemy" && st.uid > 0);
                if sk.skill_type != "Unknown" || sel_enemy.is_some() {
                    let be_id = (sk.skill_config_id / 100) as i32;
                    let tgt_name = sel_enemy
                        .and_then(|st| enemy_uid_map.get(&st.uid).cloned())
                        .unwrap_or_default();
                    let av_r = (sk.av * 100.0).round() / 100.0;
                    battle_event_action_plan.push((av_r, be_id, sk.skill_config_id as i32, tgt_name));
                }
            } else if sk.actor_uid > 0
                && sk.actor_team == "Neutral"
                && sk.caster_entity_type == "BattleEvent"
                && sk.skill_config_id >= 1_000_000
                && sk.selected_target.as_ref().is_some_and(|st| st.team == "Player" && st.uid > 0)
            {
                // Neutral battle-event entities (e.g. boss-spawned control events)
                // act with their own explicit OnUseSkill record; replay their chosen
                // action and ally target so forced action advances resolve correctly.
                let tgt_name = sk
                    .selected_target
                    .as_ref()
                    .and_then(|st| {
                        if st.team == "Enemy" {
                            enemy_uid_map.get(&st.uid).cloned()
                        } else {
                            player_uid_to_name.get(&st.uid).cloned()
                        }
                    })
                    .unwrap_or_default();
                let be_id = (sk.skill_config_id / 100) as i32;
                let av_r = (sk.av * 100.0).round() / 100.0;
                battle_event_action_plan.push((av_r, be_id, sk.skill_config_id as i32, tgt_name));
            }
            continue;
        }
        if sk.actor_team != "Player" {
            continue;
        }
        if sk.skill_type == "Servant" {
            if friend_select_all.contains(&sk.skill_config_id) {
                let mut sel_uid = None;
                if let Some(ref vs) = sk.selected_target {
                    if vs.team == "Player" && vs.effective_player_uid() > 0 {
                        sel_uid = Some(vs.effective_player_uid());
                    }
                }
                if sel_uid.is_none() {
                    for t in &sk.targets {
                        if t.team == "Player" && t.effective_player_uid() > 0 {
                            sel_uid = Some(t.effective_player_uid());
                            break;
                        }
                    }
                }
                if sel_uid.is_none() {
                    sel_uid = infer_friend_select_target_uid(log, idx, sk.actor_uid);
                }
                let names = sel_uid
                    .and_then(|u| player_uid_to_name.get(&u).cloned())
                    .into_iter()
                    .collect();
                servant_fs_targets
                    .entry(sk.skill_config_id)
                    .or_default()
                    .push_back(names);
            } else {
                let sv_eff = servant_skill_effects
                    .get(&sk.skill_config_id)
                    .map(String::as_str)
                    .unwrap_or("");
                let mut hit_uids = Vec::new();
                if let Some(ref st) = sk.selected_target {
                    if st.team == "Enemy" && st.uid > 0 {
                        hit_uids.push(st.uid);
                    }
                }
                if hit_uids.is_empty() && matches!(sv_eff, "SingleAttack" | "") {
                    if !sk.targets.is_empty() || !sk.sub_targets.is_empty() {
                        for r in sk.targets.iter().chain(sk.sub_targets.iter()) {
                            if r.team == "Enemy" && r.uid > 0 {
                                hit_uids.push(r.uid);
                                break;
                            }
                        }
                    } else {
                        let next_boundary = log
                            .skill_uses
                            .get(idx + 1)
                            .map(|s| s.seq)
                            .unwrap_or(u64::MAX)
                            .min(
                                log.turns
                                    .iter()
                                    .find(|t| t.seq > sk.seq)
                                    .map(|t| t.seq)
                                    .unwrap_or(u64::MAX),
                            );
                        let sc_start = log.stat_changes.partition_point(|s| s.seq <= sk.seq);
                        for sc in &log.stat_changes[sc_start..] {
                            if sc.seq >= next_boundary {
                                break;
                            }
                            if sc.entity.team == "Enemy"
                                && sc.prop_type == "CurrentHP"
                                && sc.entity.uid > 0
                            {
                                hit_uids.push(sc.entity.uid);
                                break;
                            }
                        }
                    }
                }
                let names: Vec<String> = hit_uids
                    .into_iter()
                    .filter_map(|u| enemy_uid_map.get(&u).cloned())
                    .collect();
                servant_fs_targets
                    .entry(sk.skill_config_id)
                    .or_default()
                    .push_back(names);
            }
            continue;
        }
        if matches!(sk.skill_type.as_str(), "Normal" | "BPSkill" | "Ultra")
            && !servant_trajectory_skills.contains_key(&sk.skill_config_id)
        {
            if friend_select_all.contains(&sk.skill_config_id) {
                let mut sel_uid = None;
                if let Some(ref vs) = sk.selected_target {
                    if vs.team == "Player" && vs.effective_player_uid() > 0 {
                        sel_uid = Some(vs.effective_player_uid());
                    }
                }
                if sel_uid.is_none() {
                    for t in &sk.targets {
                        if t.team == "Player" && t.effective_player_uid() > 0 {
                            sel_uid = Some(t.effective_player_uid());
                            break;
                        }
                    }
                }
                if sel_uid.is_none() {
                    sel_uid = infer_friend_select_target_uid(log, idx, sk.actor_uid);
                }
                let names = sel_uid
                    .and_then(|u| player_uid_to_name.get(&u).cloned())
                    .into_iter()
                    .collect();
                player_skill_targets.push((sk.skill_config_id, names));
                continue;
            }
            let mut hit_uids = Vec::new();
            if sk.selected_target.is_some() || !sk.targets.is_empty() || !sk.sub_targets.is_empty() {
                for r in sk
                    .selected_target
                    .iter()
                    .chain(sk.targets.iter())
                    .chain(sk.sub_targets.iter())
                {
                    if r.team == "Enemy" && r.uid > 0 && !hit_uids.contains(&r.uid) {
                        hit_uids.push(r.uid);
                    }
                }
            } else {
                let next_boundary = log
                    .skill_uses
                    .get(idx + 1)
                    .map(|s| s.seq)
                    .unwrap_or(u64::MAX)
                    .min(
                        log.turns
                            .iter()
                            .find(|t| t.seq > sk.seq)
                            .map(|t| t.seq)
                            .unwrap_or(u64::MAX),
                    );
                let sc_start = log.stat_changes.partition_point(|s| s.seq <= sk.seq);
                for sc in &log.stat_changes[sc_start..] {
                    if sc.seq >= next_boundary {
                        break;
                    }
                    if sc.entity.team == "Enemy"
                        && sc.prop_type == "CurrentHP"
                        && sc.entity.uid > 0
                        && !hit_uids.contains(&sc.entity.uid)
                    {
                        hit_uids.push(sc.entity.uid);
                    }
                }
            }
            let names: Vec<String> = hit_uids
                .into_iter()
                .filter_map(|u| enemy_uid_map.get(&u).cloned())
                .collect();
            player_skill_targets.push((sk.skill_config_id, names));
        }
    }

    // Detect `between_enemy_sub_actions` ults
    let mut between_sub_ults: FxHashSet<(i64, i64)> = FxHashSet::default();
    {
        let mut cur_av = 0.0;
        let mut cur_enemy_uid: Option<i64> = None;
        let mut pending_ults: Vec<(i64, i64)> = Vec::new();
        let mut ti = 0usize;
        let mut si = 0usize;
        let mut sci = 0usize;
        let mut ei = 0usize;
        loop {
            let next_t = log.turns.get(ti).map(|x| x.seq).unwrap_or(u64::MAX);
            let next_s = log.skill_uses.get(si).map(|x| x.seq).unwrap_or(u64::MAX);
            let next_sc = log.stat_changes.get(sci).map(|x| x.seq).unwrap_or(u64::MAX);
            let next_e = log.enemy_spawns.get(ei).map(|x| x.seq).unwrap_or(u64::MAX);
            let m = next_t.min(next_s).min(next_sc).min(next_e);
            if m == u64::MAX {
                break;
            }
            if m == next_t {
                let t = &log.turns[ti];
                ti += 1;
                cur_av = t.av;
                cur_enemy_uid = if !t.is_env && t.owner_team == "Enemy" && t.owner_uid > 0 {
                    Some(t.owner_uid)
                } else {
                    None
                };
                pending_ults.clear();
            } else if m == next_s {
                let s = &log.skill_uses[si];
                si += 1;
                if cur_enemy_uid.is_some()
                    && s.actor_team == "Player"
                    && s.skill_type == "Ultra"
                {
                    pending_ults.push(((cur_av * 100.0).round() as i64, s.skill_config_id));
                }
            } else if m == next_e {
                let _e = &log.enemy_spawns[ei];
                ei += 1;
                if cur_enemy_uid.is_some() && !pending_ults.is_empty() {
                    between_sub_ults.extend(pending_ults.drain(..));
                }
            } else {
                let sc = &log.stat_changes[sci];
                sci += 1;
                if let Some(eu) = cur_enemy_uid {
                    if !pending_ults.is_empty()
                        && sc.entity.team == "Enemy"
                        && sc.entity.uid == eu
                        && sc.prop_type == "CurrentSP"
                        && sc.prop_value == 0.0
                    {
                        between_sub_ults.extend(pending_ults.drain(..));
                    }
                }
            }
        }
    }

    // Build TimelineItems from turns + skills (sorted by seq)
    let mut timeline: Vec<TimelineItem> = Vec::new();
    let mut target_idx = 0usize;
    let mut turns_with_skills: Vec<(usize, f64, String, Vec<&crate::v2_log::SkillUseEvent>)> =
        Vec::new();
    {
        let mut sk_idx = 0usize;
        // Skip pre-battle skills
        while sk_idx < log.skill_uses.len() && !log.skill_uses[sk_idx].battle_started {
            sk_idx += 1;
        }
        // Any skills before first turn belong to implicit t=0 env turn
        let first_turn_seq = log.turns.first().map(|t| t.seq).unwrap_or(u64::MAX);
        let mut pre_skills = Vec::new();
        while sk_idx < log.skill_uses.len() && log.skill_uses[sk_idx].seq < first_turn_seq {
            let s = &log.skill_uses[sk_idx];
            sk_idx += 1;
            if s.battle_started
                && s.av <= final_av_cutoff
                && s.skill_config_id > 0
                && !matches!(s.skill_type.as_str(), "Maze" | "MazeNormal")
                && s.actor_team != "Enemy"
                && !matches!(s.caster_entity_type.as_str(), "BattleEvent" | "LevelEntity")
            {
                pre_skills.push(s);
            }
        }
        if !pre_skills.is_empty() {
            turns_with_skills.push((0, 0.0, "环境/插队".to_string(), pre_skills));
        }
        for (ti, t) in log.turns.iter().enumerate() {
            if t.av > final_av_cutoff {
                break;
            }
            let next_t_seq = log.turns.get(ti + 1).map(|nt| nt.seq).unwrap_or(u64::MAX);
            let mut t_skills = Vec::new();
            while sk_idx < log.skill_uses.len() && log.skill_uses[sk_idx].seq < next_t_seq {
                let s = &log.skill_uses[sk_idx];
                sk_idx += 1;
                if s.battle_started
                    && s.av <= final_av_cutoff
                    && s.skill_config_id > 0
                    && !matches!(s.skill_type.as_str(), "Maze" | "MazeNormal")
                    && s.actor_team != "Enemy"
                    && !matches!(s.caster_entity_type.as_str(), "BattleEvent" | "LevelEntity")
                {
                    t_skills.push(s);
                }
            }
            let owner_disp = if t.is_env {
                "环境/插队".to_string()
            } else if t.owner_team == "Enemy" {
                enemy_uid_map
                    .get(&t.owner_uid)
                    .cloned()
                    .unwrap_or_else(|| {
                        if !t.owner_name.is_empty() {
                            t.owner_name.clone()
                        } else {
                            format!("敌人#{}", t.owner_uid)
                        }
                    })
            } else {
                player_uid_to_name
                    .get(&t.owner_uid)
                    .cloned()
                    .unwrap_or_else(|| format!("UID_{}", t.owner_uid))
            };
            let tseq = turns_with_skills.len();
            turns_with_skills.push((tseq, t.av, owner_disp, t_skills));
        }
    }

    for (turn_seq, t_av, t_owner, skills) in &turns_with_skills {
        for s in skills {
            if let Some(sv_name) = servant_trajectory_skills.get(&s.skill_config_id) {
                let s_t_ids = servant_fs_targets
                    .get_mut(&s.skill_config_id)
                    .and_then(|q| q.pop_front())
                    .filter(|v| !v.is_empty());
                timeline.push(TimelineItem {
                    av: *t_av,
                    kind: "spirit".to_string(),
                    actor: sv_name.clone(),
                    skill_id: s.skill_config_id as i32,
                    name: s.skill_name.clone(),
                    target_ids: s_t_ids,
                    turn_owner: t_owner.clone(),
                    turn_seq: *turn_seq as i32,
                    between_enemy_sub_actions: false,
                });
            } else {
                let actor_name = player_uid_to_name
                    .get(&s.actor_uid)
                    .cloned()
                    .unwrap_or_else(|| format!("UID_{}", s.actor_uid));
                let kind = match s.skill_type.as_str() {
                    "Normal" => Some("basic"),
                    "BPSkill" => Some("skill"),
                    "Ultra" => Some("ult"),
                    _ => None,
                };
                if let Some(k) = kind.filter(|_| player_actors.contains(&actor_name)) {
                    let mut t_ids = None;
                    if target_idx < player_skill_targets.len() {
                        let mut match_idx = target_idx;
                        if player_skill_targets[match_idx].0 != s.skill_config_id {
                            for m in (target_idx + 1)..(target_idx + 6).min(player_skill_targets.len()) {
                                if player_skill_targets[m].0 == s.skill_config_id {
                                    match_idx = m;
                                    break;
                                }
                            }
                        }
                        if player_skill_targets[match_idx].0 == s.skill_config_id {
                            let p_targets = &player_skill_targets[match_idx].1;
                            if k == "basic" || friend_select_all.contains(&s.skill_config_id) {
                                if !p_targets.is_empty() {
                                    t_ids = Some(p_targets.clone());
                                }
                            } else if k == "skill" {
                                let av_eff = avatar_skill_effects
                                    .get(&s.skill_config_id)
                                    .map(String::as_str)
                                    .unwrap_or("");
                                let av_tt = avatar_skill_target_type
                                    .get(&s.skill_config_id)
                                    .map(String::as_str)
                                    .unwrap_or("");
                                if !p_targets.is_empty()
                                    && (matches!(av_eff, "SingleAttack" | "Blast" | "")
                                        || (av_eff == "Bounce" && av_tt == "EnemySelect"))
                                {
                                    t_ids = Some(vec![p_targets[0].clone()]);
                                }
                            } else if k == "ult" && enemy_select_ultra.contains(&s.skill_config_id) {
                                if !p_targets.is_empty() {
                                    t_ids = Some(vec![p_targets[0].clone()]);
                                }
                            }
                            target_idx = match_idx + 1;
                        }
                    }
                    let is_betw = k == "ult"
                        && between_sub_ults.contains(&(((*t_av) * 100.0).round() as i64, s.skill_config_id));
                    timeline.push(TimelineItem {
                        av: *t_av,
                        kind: k.to_string(),
                        actor: actor_name,
                        skill_id: s.skill_config_id as i32,
                        name: s.skill_name.clone(),
                        target_ids: t_ids,
                        turn_owner: t_owner.clone(),
                        turn_seq: *turn_seq as i32,
                        between_enemy_sub_actions: is_betw,
                    });
                } else if common_ultra.contains(&s.skill_config_id) {
                    timeline.push(TimelineItem {
                        av: *t_av,
                        kind: "common_ult".to_string(),
                        actor: actor_name,
                        skill_id: s.skill_config_id as i32,
                        name: s.skill_name.clone(),
                        target_ids: None,
                        turn_owner: t_owner.clone(),
                        turn_seq: *turn_seq as i32,
                        between_enemy_sub_actions: false,
                    });
                }
            }
        }
    }
    timeline.sort_by(|a, b| a.av.total_cmp(&b.av));

    // Populate ReplayPlan from timeline
    let mut plan = ReplayPlan::default();
    plan.player_actors = player_actors.clone();
    plan.enemy_names = enemy_uid_map.values().cloned().collect();
    if let Some(svs) = &loader.tables.servants {
        for &sv_id in svs.keys() {
            let sv_nm = loader.tables.get_servant_name(sv_id);
            if let Some(sids) = svs.get(&sv_id).and_then(|r| r.get("SkillIDList")).and_then(Value::as_array) {
                if let Some(sv_skills) = &loader.tables.servant_skills {
                    for sid_v in sids {
                        let sid = unwrap_excel_i64(Some(sid_v), 0);
                        if let Some(row) = sv_skills.get(&(sid, 1)) {
                            if row.get("SkillTriggerKey").and_then(Value::as_str) == Some("Skill02") {
                                plan.servant_skill02_ids.insert(sv_nm.clone(), sid as i32);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    for (idx, item) in timeline.iter().enumerate() {
        plan.timeline_turn_seqs.push(item.turn_seq);
        if item.kind == "ult" || item.kind == "common_ult" {
            plan.ult_queue.push_back(ReplayUltEntry {
                master_idx: idx,
                av: item.av,
                actor: item.actor.clone(),
                kind: item.kind.clone(),
                skill_id: item.skill_id,
                turn_owner: item.turn_owner.clone(),
                turn_seq: item.turn_seq,
                between_enemy_sub_actions: item.between_enemy_sub_actions,
                target_ids: item.target_ids.clone(),
            });
        } else if item.kind == "spirit" {
            plan.servant_insert_queues
                .entry(item.actor.clone())
                .or_default()
                .push_back(ReplayActionEntry {
                    master_idx: idx,
                    av: item.av,
                    actor: item.actor.clone(),
                    kind: item.kind.clone(),
                    skill_id: item.skill_id,
                    target_ids: item.target_ids.clone(),
                });
        } else {
            plan.turn_meta.push(ReplayTurnMeta {
                master_idx: idx,
                av: item.av,
                actor: item.actor.clone(),
                turn_seq: item.turn_seq,
            });
            plan.actor_queues
                .entry(item.actor.clone())
                .or_default()
                .push_back(ReplayActionEntry {
                    master_idx: idx,
                    av: item.av,
                    actor: item.actor.clone(),
                    kind: item.kind.clone(),
                    skill_id: item.skill_id,
                    target_ids: item.target_ids.clone(),
                });
        }
    }


    (plan, battle_event_action_plan)
}
