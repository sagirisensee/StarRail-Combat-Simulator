//! Mechanical RNG truth extraction (`AutoRngOracle`, `FullV2Oracles`, `AbilityRetargetProfile`)
//! from a parsed V2 battle log + `GameDataLoader`.

use crate::v2_log::{TargetRef, V2BattleLog};
use hsr_data::excel::{normalize_element, unwrap_excel_f64, unwrap_excel_i64};
use hsr_data::stage::{load_stage, CompiledStageSpec};
use hsr_data::GameDataLoader;
use hsr_kernel::simulator::{ReplayActionEntry, ReplayPlan, ReplayTurnMeta, ReplayUltEntry};
use hsr_kernel::vm::replay_oracle::ReplayOracleState;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

/// Extracted ground-truth RNG sequences & per-AV damage ledger for deterministic replay.
#[derive(Debug, Clone, Default)]
pub struct AutoRngOracle {
    /// Per `(attacker_uid, ability_name)` ordered crit flags for player-side hits.
    pub crit_queues: FxHashMap<(i64, String), Vec<bool>>,
    /// Ordered mid-battle summoned `monster_id`s from `OnInitializeEnemy`.
    pub summon_monster_ids: Vec<i64>,
    /// Per `action_id` ordered player target UIDs hit by enemy attacks.
    pub enemy_hit_targets_by_action: BTreeMap<i64, Vec<i64>>,
    /// Ground-truth total player damage grouped by rounded AV (centi-AV key = `(av * 100.0).round() as i64`).
    pub gt_player_damage_by_av: BTreeMap<i64, f64>,
    /// Total ground-truth player-to-enemy damage across the whole battle.
    pub gt_total_player_damage: f64,
}

impl AutoRngOracle {
    pub fn from_v2_log(log: &V2BattleLog) -> Self {
        let mut oracle = Self::default();

        for sp in &log.enemy_spawns {
            if sp.is_mid_battle_summon {
                oracle.summon_monster_ids.push(sp.monster_id);
            }
        }

        for dmg in &log.damages {
            if dmg.attacker_team == "Player" && dmg.target_team == "Enemy" {
                oracle
                    .crit_queues
                    .entry((dmg.attacker_uid, dmg.ability_name.clone()))
                    .or_default()
                    .push(dmg.is_crit);
                let av_key = (dmg.av * 100.0).round() as i64;
                let total_hit = dmg.damage + dmg.overkill_damage;
                *oracle.gt_player_damage_by_av.entry(av_key).or_insert(0.0) += total_hit;
                oracle.gt_total_player_damage += total_hit;
            } else if dmg.attacker_team == "Enemy" && dmg.target_team == "Player" {
                oracle
                    .enemy_hit_targets_by_action
                    .entry(dmg.action_id)
                    .or_default()
                    .push(dmg.target_uid);
            }
        }

        oracle
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetargetMode {
    PureDeterministic,
    PureRandom,
    Mixed,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct TimelineItem {
    pub av: f64,
    pub kind: String, // "basic" | "skill" | "ult" | "spirit" | "common_ult"
    pub actor: String,
    pub skill_id: i32,
    pub name: String,
    pub target_ids: Option<Vec<String>>,
    pub turn_owner: String,
    pub turn_seq: i32,
    pub between_enemy_sub_actions: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FullV2Oracles {
    pub oracle_state: ReplayOracleState,
    pub replay_plan: ReplayPlan,
    pub enemy_attack_skip_plan: Vec<(f64, String)>,
    pub enemy_windwalk_names: Vec<String>,
    pub enemy_windwalk_events: Vec<(f64, String)>,
    pub battle_event_action_plan: Vec<(f64, i32, i32, String)>,
    pub replay_aha_plan: Vec<(f64, f64, Vec<(String, String, bool)>)>,
    pub enemy_uid_map: FxHashMap<i64, String>,
    pub player_uid_to_name: FxHashMap<i64, String>,
    pub enhanced_avatars: FxHashSet<i64>,
    pub auto_extra_maze_buff_ids: Vec<i64>,
    pub technique_users: Vec<String>,
    pub initial_energies: FxHashMap<String, f64>,
    pub team_leader: Option<String>,
    pub entry_element: Option<String>,
    pub entry_toughness: Option<f64>,
    pub has_break_in_log: bool,
    pub gt_non_dot_by_av: BTreeMap<i64, f64>,
    pub gt_non_dot_total: f64,
    pub gt_dot_by_av: BTreeMap<i64, f64>,
    pub final_av: f64,
}

pub fn base_enemy_name(nm: &str) -> &str {
    if let Some((prefix, suffix)) = nm.rsplit_once('_') {
        if !prefix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return prefix;
        }
    }
    nm
}

/// Build `enemy_uid_map` (1-to-1 with `metadata_post.py::build_enemy_uid_map`).
pub fn build_enemy_uid_map(
    loader: &mut GameDataLoader,
    log: &V2BattleLog,
    stage_spec: Option<&CompiledStageSpec>,
) -> FxHashMap<i64, String> {
    let mut initial_enemy_uids: Vec<i64> = Vec::new();
    let mut seen_init: FxHashSet<i64> = FxHashSet::default();
    let mut spawn_events_raw: Vec<(i64, String)> = Vec::new();
    let mut init_enemy_max_hp: FxHashMap<i64, f64> = FxHashMap::default();
    let mut init_enemy_first_hp: FxHashMap<i64, f64> = FxHashMap::default();

    for &(wuid, _) in &log.meta.wave0_enemies {
        if wuid != 0 && seen_init.insert(wuid) {
            initial_enemy_uids.push(wuid);
        }
    }
    for sp in &log.enemy_spawns {
        if !sp.is_mid_battle_summon {
            if sp.uid != 0 && seen_init.insert(sp.uid) {
                initial_enemy_uids.push(sp.uid);
            }
            if let Some(&mhp) = sp.base_stats.get("MaxHP") {
                if mhp > 0.0 {
                    init_enemy_max_hp.entry(sp.uid).or_insert(mhp);
                }
            }
        } else if sp.uid != 0 && !sp.name.is_empty() {
            spawn_events_raw.push((sp.uid, sp.name.clone()));
        }
    }
    let first_init_seq = log
        .enemy_spawns
        .iter()
        .find(|s| s.is_mid_battle_summon)
        .map(|s| s.seq)
        .unwrap_or(u64::MAX);
    for sc in &log.stat_changes {
        if sc.seq < first_init_seq && sc.entity.team == "Enemy" {
            let u = sc.entity.uid;
            if u != 0 && seen_init.insert(u) {
                initial_enemy_uids.push(u);
            }
        }
        if sc.entity.team == "Enemy" && sc.prop_type == "CurrentHP" && sc.prop_value > 0.0 {
            init_enemy_first_hp
                .entry(sc.entity.uid)
                .or_insert(sc.prop_value);
        }
    }

    let spawn_euids: FxHashSet<i64> = spawn_events_raw.iter().map(|(u, _)| *u).collect();
    let filtered_init_uids: Vec<i64> = initial_enemy_uids
        .into_iter()
        .filter(|u| !spawn_euids.contains(u))
        .collect();

    let mut enemy_uid_map: FxHashMap<i64, String> = FxHashMap::default();
    let mut wave0_names: Vec<String> = Vec::new();
    let mut summon_monster_names: FxHashSet<String> = FxHashSet::default();
    if let Some(st) = stage_spec {
        if let Some(w0) = st.waves.first() {
            wave0_names = w0.monsters.iter().map(|m| m.name.clone()).collect();
        }
        for sm in st.summon_monsters.values() {
            summon_monster_names.insert(sm.name.clone());
        }
    }

    let is_infinite = stage_spec.is_some_and(|st| st.stage_infinite_group_id.is_some());
    if is_infinite && stage_spec.is_some_and(|st| !st.waves.is_empty()) && !filtered_init_uids.is_empty() {
        let st = stage_spec.unwrap();
        let w0 = &st.waves[0];
        let mut sorted_init = filtered_init_uids.clone();
        sorted_init.sort_unstable();
        let max_field = w0.max_teammate_count.unwrap_or(5).max(1) as usize;
        let is_ctrl_monster = |m: &hsr_data::stage::CompiledMonsterSpec| {
            m.ability_list
                .iter()
                .any(|a| a == "Monster_XP_MonsterGroup_00_PassiveSkillInitiate")
        };
        let formation_init_uids: Vec<i64> = if w0.monsters.first().is_some_and(is_ctrl_monster) {
            if sorted_init.len() > max_field {
                enemy_uid_map
                    .entry(sorted_init[0])
                    .or_insert_with(|| w0.monsters[0].name.clone());
                sorted_init[1..].to_vec()
            } else {
                enemy_uid_map
                    .entry(sorted_init[0] - 2)
                    .or_insert_with(|| w0.monsters[0].name.clone());
                sorted_init
            }
        } else {
            sorted_init
        };
        let w0_formation: Vec<_> = w0
            .monsters
            .iter()
            .filter(|m| !is_ctrl_monster(m))
            .take(max_field)
            .collect();
        let mut inf_seen_cnt: FxHashMap<String, usize> = FxHashMap::default();
        if formation_init_uids.len() < w0_formation.len()
            && (!init_enemy_max_hp.is_empty() || !init_enemy_first_hp.is_empty())
        {
            let mut slot_names = Vec::with_capacity(w0_formation.len());
            for m in &w0_formation {
                let c = inf_seen_cnt.entry(m.name.clone()).or_insert(0);
                *c += 1;
                slot_names.push(if *c == 1 {
                    m.name.clone()
                } else {
                    format!("{}_{}", m.name, *c)
                });
            }
            let mut used_slots = FxHashSet::default();
            for euid in formation_init_uids {
                let obs_mhp = init_enemy_max_hp.get(&euid).copied().unwrap_or(0.0);
                let obs_hp = init_enemy_first_hp.get(&euid).copied().unwrap_or(0.0);
                let mut picked_idx = None;
                if obs_mhp > 0.0 {
                    for (idx, m) in w0_formation.iter().enumerate() {
                        if used_slots.contains(&idx) || m.hp <= 0.0 {
                            continue;
                        }
                        if (obs_mhp - m.hp).abs() / m.hp < 0.02
                            || (obs_mhp - 5.0 * m.hp).abs() / (5.0 * m.hp) < 0.02
                        {
                            picked_idx = Some(idx);
                            break;
                        }
                    }
                }
                if picked_idx.is_none() && obs_hp > 0.0 {
                    for (idx, m) in w0_formation.iter().enumerate() {
                        if used_slots.contains(&idx) || m.hp <= 0.0 {
                            continue;
                        }
                        if 5.0 * m.hp >= obs_hp - 1.0 {
                            picked_idx = Some(idx);
                            break;
                        }
                    }
                }
                if picked_idx.is_none() {
                    picked_idx = (0..w0_formation.len()).find(|i| !used_slots.contains(i));
                }
                if let Some(pi) = picked_idx {
                    used_slots.insert(pi);
                    enemy_uid_map.entry(euid).or_insert_with(|| slot_names[pi].clone());
                }
            }
        } else {
            for (euid, m) in formation_init_uids.into_iter().zip(w0_formation.iter()) {
                let c = inf_seen_cnt.entry(m.name.clone()).or_insert(0);
                *c += 1;
                let nm = if *c == 1 {
                    m.name.clone()
                } else {
                    format!("{}_{}", m.name, *c)
                };
                enemy_uid_map.entry(euid).or_insert(nm);
            }
        }
        let later_wave_names: FxHashSet<String> = st
            .waves
            .iter()
            .skip(1)
            .flat_map(|w| w.monsters.iter().map(|m| m.name.clone()))
            .collect();
        let only_summon_names: FxHashSet<String> = summon_monster_names
            .difference(&later_wave_names)
            .cloned()
            .collect();
        let mut summon_seq: FxHashMap<String, usize> = FxHashMap::default();
        for (euid, ename) in spawn_events_raw {
            if only_summon_names.contains(&ename) {
                let c = summon_seq.entry(ename.clone()).or_insert(0);
                *c += 1;
                enemy_uid_map.insert(euid, format!("{ename}_{c}"));
            } else {
                let c = inf_seen_cnt.entry(ename.clone()).or_insert(0);
                *c += 1;
                enemy_uid_map.insert(
                    euid,
                    if *c == 1 {
                        ename
                    } else {
                        format!("{ename}_{c}")
                    },
                );
            }
        }
    } else {
        let mut spawn_seq: FxHashMap<String, usize> = FxHashMap::default();
        if !wave0_names.is_empty() && !filtered_init_uids.is_empty() {
            let mut sorted_init = filtered_init_uids.clone();
            sorted_init.sort_unstable();
            let mut name_totals: FxHashMap<&str, usize> = FxHashMap::default();
            for nm in &wave0_names {
                *name_totals.entry(nm.as_str()).or_insert(0) += 1;
            }
            let mut seen_cnt: FxHashMap<&str, usize> = FxHashMap::default();
            for (&euid, nm) in sorted_init.iter().zip(wave0_names.iter()) {
                if name_totals.get(nm.as_str()).copied().unwrap_or(0) > 1 {
                    let c = seen_cnt.entry(nm.as_str()).or_insert(0);
                    *c += 1;
                    enemy_uid_map.entry(euid).or_insert_with(|| format!("{nm}_{c}"));
                } else {
                    enemy_uid_map.entry(euid).or_insert_with(|| nm.clone());
                }
            }
            if sorted_init.len() > wave0_names.len() {
                if let Some(st) = stage_spec {
                    if let Some(w0) = st.waves.first() {
                        let mut w0_summon_names = Vec::new();
                        for m in &w0.monsters {
                            for &sid in &m.summon_ids {
                                if let Some(sm) = w0.summon_monsters.get(&sid).or_else(|| st.summon_monsters.get(&sid)) {
                                    w0_summon_names.push(sm.name.clone());
                                }
                            }
                        }
                        for (&euid, nm) in sorted_init[wave0_names.len()..].iter().zip(w0_summon_names.iter()) {
                            let c = spawn_seq.entry(nm.clone()).or_insert(0);
                            *c += 1;
                            enemy_uid_map.entry(euid).or_insert_with(|| format!("{nm}_{c}"));
                        }
                    }
                }
            }
        }

        let mut raw_name_totals: FxHashMap<&str, usize> = FxHashMap::default();
        for (_, ename) in &spawn_events_raw {
            *raw_name_totals.entry(ename.as_str()).or_insert(0) += 1;
        }
        for (euid, ename) in &spawn_events_raw {
            if summon_monster_names.contains(ename)
                || raw_name_totals.get(ename.as_str()).copied().unwrap_or(0) > 1
            {
                let c = spawn_seq.entry(ename.clone()).or_insert(0);
                *c += 1;
                enemy_uid_map.insert(*euid, format!("{ename}_{c}"));
            } else {
                enemy_uid_map.insert(*euid, ename.clone());
            }
        }
    }

    // Fallback for any enemy UIDs seen in spawns/turns without stage match
    let mut sprout_cnt = 0usize;
    for sp in &log.enemy_spawns {
        if sp.uid != 0 && !enemy_uid_map.contains_key(&sp.uid) {
            if sp.name == "狂兽的胚芽" {
                sprout_cnt += 1;
                enemy_uid_map.insert(sp.uid, format!("狂兽的胚芽{sprout_cnt}"));
            } else if !sp.name.is_empty() {
                enemy_uid_map.insert(sp.uid, sp.name.clone());
            }
        }
    }
    let _ = loader;
    enemy_uid_map
}

fn collect_skill_classification(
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
                if let Some(at) = row.get("AttackType").and_then(Value::as_str) {
                    if !at.is_empty() {
                        avatar_skill_effects.insert(sid, at.to_string());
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
            if let Some(at) = row.get("AttackType").and_then(Value::as_str) {
                if !at.is_empty() {
                    servant_skill_effects.insert(sid, at.to_string());
                }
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
    )
}

fn resolve_v2_maze_buffs_and_entry(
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
                    "Thunder" => "Lightning",
                    other => other,
                };
                if entry_element.is_none() && !elem.is_empty() {
                    entry_element = Some(elem.to_string());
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

fn target_type_is_dark_team(tt: Option<&Value>) -> bool {
    match tt {
        Some(Value::String(s)) => s.contains("DarkTeam") || s.contains("Enemy"),
        Some(Value::Object(m)) => {
            let alias = m
                .get("Alias")
                .or_else(|| m.get("TargetType"))
                .or_else(|| m.get("$type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            alias.contains("DarkTeam") || alias.contains("AllEnemy") || alias.contains("EnemyTeam")
        }
        _ => false,
    }
}

fn iter_task_dicts<'a>(node: &'a Value, out: &mut Vec<&'a serde_json::Map<String, Value>>) {
    match node {
        Value::Object(m) => {
            out.push(m);
            for v in m.values() {
                if v.is_object() || v.is_array() {
                    iter_task_dicts(v, out);
                }
            }
        }
        Value::Array(a) => {
            for v in a {
                if v.is_object() || v.is_array() {
                    iter_task_dicts(v, out);
                }
            }
        }
        _ => {}
    }
}

fn extract_str_val(v: Option<&Value>) -> &str {
    match v {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Object(m)) => m
            .get("Value")
            .or_else(|| m.get("RawString"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        _ => "",
    }
}

fn infer_card_buff_oracle_observations(
    loader: &mut GameDataLoader,
    enemy_names: &FxHashSet<String>,
    player_shield_avs: &[f64],
    enemy_shield_avs: &[f64],
    v2_modifier_events: &[(f64, String, String, String, bool)],
) -> (Vec<(f64, i64)>, Vec<(f64, i64)>) {
    let _ = loader.tables.ensure_stage_tables();
    let _ = loader.ensure_ability_index();
    let mut maze_buff_key: FxHashMap<i64, String> = FxHashMap::default();
    for row in loader.tables.try_read_excel_rows("MazeBuff.json") {
        let bid = unwrap_excel_i64(row.get("ID"), 0);
        let bkey = row
            .get("InBattleBindingKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        if bid > 0 && !bkey.is_empty() {
            maze_buff_key.entry(bid).or_insert_with(|| bkey.to_string());
        }
    }

    let Some(ab_idx) = loader.ability_index.as_ref() else {
        return (Vec::new(), Vec::new());
    };

    let mut all_mod_defs: FxHashMap<String, &Value> = FxHashMap::default();
    for (mname, mdef) in &ab_idx.global_modifiers {
        all_mod_defs.insert(mname.clone(), mdef);
    }
    for ab_doc in ab_idx.abilities.values() {
        if let Some(mods) = ab_doc.get("Modifiers").and_then(Value::as_object) {
            for (mname, mdef) in mods {
                all_mod_defs.entry(mname.clone()).or_insert(mdef);
            }
        }
    }

    let mut listener_edges: FxHashMap<String, FxHashSet<String>> = FxHashMap::default();
    for mdef in all_mod_defs.values() {
        let Some(cbs) = mdef.get("_CallbackList").and_then(Value::as_array) else {
            continue;
        };
        for cb in cbs {
            if cb.get("Event").and_then(Value::as_str) != Some("OnListenModifierOnStack") {
                continue;
            }
            let mut dicts = Vec::new();
            iter_task_dicts(cb, &mut dicts);
            let mut watched = Vec::new();
            let mut added = Vec::new();
            for d in dicts {
                let dt = d.get("$type").and_then(Value::as_str).unwrap_or("");
                if dt == "RPG.GameCore.ByCheckModifierCallBackName" {
                    let mn = extract_str_val(d.get("ModifierName"));
                    if !mn.is_empty() {
                        watched.push(mn.to_string());
                    }
                } else if dt == "RPG.GameCore.AddModifier" {
                    let mn = extract_str_val(d.get("ModifierName"));
                    if !mn.is_empty() {
                        added.push(mn.to_string());
                    }
                }
            }
            for w in watched {
                listener_edges
                    .entry(w)
                    .or_default()
                    .extend(added.iter().cloned());
            }
        }
    }

    let is_shield_mod = |mdef: Option<&Value>| -> bool {
        let Some(mdef) = mdef else {
            return false;
        };
        if let Some(flags) = mdef.get("BehaviorFlagList").and_then(Value::as_array) {
            if flags.iter().any(|f| f.as_str() == Some("Shield")) {
                return true;
            }
        }
        let mut dicts = Vec::new();
        iter_task_dicts(mdef, &mut dicts);
        dicts.iter().any(|d| {
            matches!(
                d.get("$type").and_then(Value::as_str),
                Some("RPG.GameCore.InitShield" | "RPG.GameCore.AddShield")
            )
        })
    };

    let mut light_shield_ids = FxHashSet::default();
    let mut dark_shield_ids = FxHashSet::default();
    let mut mod_side_to_entries: FxHashMap<(String, &'static str), Vec<(i64, String)>> =
        FxHashMap::default();

    for (&mb_id, ab_name) in &maze_buff_key {
        let Some(ab_doc) = ab_idx.abilities.get(ab_name) else {
            continue;
        };
        let mut dicts = Vec::new();
        iter_task_dicts(ab_doc, &mut dicts);
        let mut direct_entries = Vec::new();
        for d in dicts {
            if d.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.AddModifier") {
                let mn = extract_str_val(d.get("ModifierName"));
                if !mn.is_empty() {
                    direct_entries.push((mn.to_string(), target_type_is_dark_team(d.get("TargetType"))));
                }
            }
        }
        if direct_entries.is_empty() {
            continue;
        }
        let lookup_mdef = |mn: &str| -> Option<&Value> {
            ab_doc
                .get("Modifiers")
                .and_then(|m| m.get(mn))
                .or_else(|| all_mod_defs.get(mn).copied())
        };
        let mut any_dark_shield = false;
        let mut any_light_shield = false;
        let mut expanded_sides: FxHashMap<String, FxHashSet<&'static str>> = FxHashMap::default();
        let mut queue: VecDeque<(String, &'static str)> = VecDeque::new();
        for (mn, is_dark) in direct_entries {
            let side = if is_dark { "enemy" } else { "ally" };
            if is_shield_mod(lookup_mdef(&mn)) {
                if is_dark {
                    any_dark_shield = true;
                } else {
                    any_light_shield = true;
                }
            }
            if expanded_sides.entry(mn.clone()).or_default().insert(side) {
                queue.push_back((mn, side));
            }
        }
        while let Some((cur, cur_side)) = queue.pop_front() {
            if let Some(nxts) = listener_edges.get(&cur) {
                for nxt in nxts {
                    if expanded_sides.entry(nxt.clone()).or_default().insert(cur_side) {
                        queue.push_back((nxt.clone(), cur_side));
                    }
                }
            }
        }
        if any_dark_shield {
            dark_shield_ids.insert(mb_id);
        }
        if any_light_shield {
            light_shield_ids.insert(mb_id);
        }
        let base_ab = ab_name.strip_suffix("_PeakBattle").unwrap_or(ab_name);
        for (mn, sides) in expanded_sides {
            if !is_shield_mod(lookup_mdef(&mn)) {
                for side in sides {
                    mod_side_to_entries
                        .entry((mn.clone(), side))
                        .or_default()
                        .push((mb_id, base_ab.to_string()));
                }
            }
        }
    }

    let mut mod_side_to_ids: FxHashMap<(String, &'static str), Vec<i64>> = FxHashMap::default();
    for (key, entries) in mod_side_to_entries {
        let distinct_bases: FxHashSet<&str> = entries.iter().map(|(_, b)| b.as_str()).collect();
        if distinct_bases.len() == 1 {
            let mut ids: Vec<i64> = entries.into_iter().map(|(id, _)| id).collect();
            ids.sort_unstable();
            ids.dedup();
            mod_side_to_ids.insert(key, ids);
        }
    }

    let mut confirmed_light = Vec::new();
    let mut ps_avs: Vec<f64> = player_shield_avs
        .iter()
        .map(|&x| (x * 10000.0).round() / 10000.0)
        .collect();
    ps_avs.sort_by(|a, b| a.total_cmp(b));
    ps_avs.dedup();
    let mut light_ids: Vec<i64> = light_shield_ids.into_iter().collect();
    light_ids.sort_unstable();
    for a in ps_avs {
        for &lid in &light_ids {
            confirmed_light.push((a, lid));
        }
    }

    let mut observed_dark = Vec::new();
    let mut es_avs: Vec<f64> = enemy_shield_avs
        .iter()
        .map(|&x| (x * 10000.0).round() / 10000.0)
        .collect();
    es_avs.sort_by(|a, b| a.total_cmp(b));
    es_avs.dedup();
    let mut dark_ids: Vec<i64> = dark_shield_ids.into_iter().collect();
    dark_ids.sort_unstable();
    for a in es_avs {
        for &did in &dark_ids {
            observed_dark.push((a, did));
        }
    }

    if !mod_side_to_ids.is_empty() {
        let mut mod_owners_by_key: FxHashMap<(i64, String, &'static str), FxHashSet<String>> =
            FxHashMap::default();
        for (m_av, _mc, m_owner, m_name, _) in v2_modifier_events {
            if m_name.is_empty() || m_owner.is_empty() {
                continue;
            }
            let obs_side = if enemy_names.contains(m_owner) {
                "enemy"
            } else {
                "ally"
            };
            if mod_side_to_ids.contains_key(&(m_name.clone(), obs_side)) {
                let av_c = (m_av * 100.0).round() as i64;
                mod_owners_by_key
                    .entry((av_c, m_name.clone(), obs_side))
                    .or_default()
                    .insert(m_owner.clone());
            }
        }
        for ((av_c, m_name, obs_side), owners) in mod_owners_by_key {
            if owners.len() >= 2 {
                if let Some(bids) = mod_side_to_ids.get(&(m_name, obs_side)) {
                    let av_f = av_c as f64 / 100.0;
                    for &bid in bids {
                        if obs_side == "enemy" {
                            confirmed_light.push((av_f, bid));
                        } else {
                            observed_dark.push((av_f, bid));
                        }
                    }
                }
            }
        }
    }

    (confirmed_light, observed_dark)
}

/// Extract all oracles, `ReplayPlan`, `BattleSetupSpec` metadata, and GT damage ledgers from `V2BattleLog`.
pub fn extract_full_oracles(
    loader: &mut GameDataLoader,
    log: &V2BattleLog,
) -> Result<FullV2Oracles, String> {
    loader.ensure_ability_index().map_err(|e| e.to_string())?;
    let stage_spec = if log.meta.stage_id > 0 {
        let ab_idx = loader.ability_index.as_ref().unwrap();
        load_stage(&mut loader.tables, ab_idx, log.meta.stage_id).ok()
    } else {
        None
    };
    let has_cycle_aha_extra_turn = stage_spec
        .as_ref()
        .is_some_and(|st| st.has_cycle_aha_extra_turn);

    let enemy_uid_map = build_enemy_uid_map(loader, log, stage_spec.as_ref());
    let (
        friend_select_all,
        _friend_select_ultra,
        enemy_select_ultra,
        common_ultra,
        servant_trajectory_skills,
        avatar_damage_types,
        avatar_skill_effects,
        servant_skill_effects,
        avatar_skill_target_type,
        skill_maze_show_stance,
    ) = collect_skill_classification(loader);

    // Player UID -> Name
    let mut player_uid_to_name: FxHashMap<i64, String> = FxHashMap::default();
    for (&uid, nm) in &log.meta.lineup_avatar_names {
        if !nm.is_empty() {
            player_uid_to_name.insert(uid, nm.clone());
        }
    }
    let mut team_uids = Vec::with_capacity(log.pre_battle_team.len());
    let mut player_actors: FxHashSet<String> = FxHashSet::default();
    let mut enhanced_avatars: FxHashSet<i64> = FxHashSet::default();
    for m in &log.pre_battle_team {
        team_uids.push(m.uid);
        let nm = if !m.name.is_empty() {
            m.name.clone()
        } else {
            player_uid_to_name
                .get(&m.uid)
                .cloned()
                .unwrap_or_else(|| format!("UID_{}", m.uid))
        };
        player_uid_to_name.insert(m.uid, nm.clone());
        player_actors.insert(nm);
        if m.enhanced_id > 0 {
            enhanced_avatars.insert(m.uid);
        }
    }
    if let Ok(enh_map) = loader.get_enhanced_skill_ids() {
        for sk in &log.skill_uses {
            if sk.actor_team == "Player" && sk.skill_config_id > 0 {
                if let Some(sids) = enh_map.get(&sk.actor_uid) {
                    if sids.contains(&sk.skill_config_id) {
                        enhanced_avatars.insert(sk.actor_uid);
                    }
                }
            }
        }
    }

    // Technique users
    let mut technique_users = Vec::new();
    if log.meta.has_explicit_technique_users {
        for tu in &log.meta.technique_users {
            if let Ok(u) = tu.parse::<i64>() {
                if let Some(nm) = player_uid_to_name.get(&u) {
                    technique_users.push(nm.clone());
                    continue;
                }
            }
            technique_users.push(tu.clone());
        }
    } else {
        let mb_set: FxHashSet<i64> = log.meta.maze_buff_ids.iter().copied().collect();
        let mut maze_casters: FxHashSet<i64> = FxHashSet::default();
        for sk in &log.skill_uses {
            if !sk.battle_started && sk.actor_team == "Player" && sk.skill_type == "Maze" {
                maze_casters.insert(sk.actor_uid);
            }
        }
        for &u in &team_uids {
            if maze_casters.contains(&u) || mb_set.contains(&(u * 100 + 1)) {
                if let Some(nm) = player_uid_to_name.get(&u) {
                    technique_users.push(nm.clone());
                }
            }
        }
    }

    // Initial energies
    let mut initial_energies: FxHashMap<String, f64> = FxHashMap::default();
    for m in &log.pre_battle_team {
        let nm = player_uid_to_name
            .get(&m.uid)
            .cloned()
            .unwrap_or_else(|| format!("UID_{}", m.uid));
        let max_sp = m.panel_stats.get("MaxSP").copied().unwrap_or(0.0);
        let cur_sp = m.panel_stats.get("CurrentSP").copied();
        if let Some(pre_tech) = m.pre_tech_initial_sp {
            initial_energies.insert(nm, pre_tech);
        } else if let Some(cs) = cur_sp {
            initial_energies.insert(nm, cs);
        } else if log.meta.max_cycles == 0 && max_sp > 0.0 {
            initial_energies.insert(nm, 0.0);
        } else if log.meta.max_cycles == 0 && technique_users.is_empty() {
            if let Some(isp) = m.initial_sp {
                initial_energies.insert(nm, isp);
            }
        }
    }

    // Auto extra maze buffs + entry element/toughness
    let (auto_extra_maze_buff_ids, mut entry_element, mut entry_toughness_val, mut entry_actor_uid) =
        resolve_v2_maze_buffs_and_entry(
            loader,
            log,
            &team_uids,
            &avatar_damage_types,
            &skill_maze_show_stance,
        );
    if log.meta.entry_element.is_some() {
        entry_element = log.meta.entry_element.clone();
    }
    if let Some(et) = log.meta.entry_toughness {
        entry_toughness_val = et;
    }
    if log.meta.entry_actor_uid.is_some() {
        entry_actor_uid = log.meta.entry_actor_uid;
    }
    if entry_element.is_none() {
        for me in &log.modifier_events {
            if !me.battle_started && !me.is_resist {
                if let Some(rest) = me
                    .modifier_name
                    .strip_prefix("StageAbility_MazeCommon_EnterBattle_")
                {
                    if let Some(raw_elem) = rest.strip_suffix("_Modifier") {
                        let elem = match raw_elem {
                            "Thunder" => "Lightning",
                            other => other,
                        };
                        entry_element = Some(elem.to_string());
                        break;
                    }
                }
            }
        }
    }
    let team_leader = entry_actor_uid
        .and_then(|u| player_uid_to_name.get(&u).cloned())
        .or_else(|| {
            technique_users
                .iter()
                .find(|u| player_actors.contains(*u))
                .cloned()
        });

    let mut out = FullV2Oracles {
        enemy_uid_map: enemy_uid_map.clone(),
        player_uid_to_name: player_uid_to_name.clone(),
        enhanced_avatars,
        auto_extra_maze_buff_ids,
        technique_users,
        initial_energies,
        team_leader,
        entry_element,
        entry_toughness: Some(entry_toughness_val),
        final_av: log.meta.final_av,
        ..Default::default()
    };

    let mut oracle_state = ReplayOracleState::default();
    for (&uid, nm) in &enemy_uid_map {
        oracle_state.enemy_uid_by_name.insert(nm.clone(), uid as i32);
    }

    // 1. Crit oracle + GT damage ledgers + break detection
    let final_av_cutoff = if log.meta.final_av > 0.0 {
        log.meta.final_av + 1e-6
    } else {
        f64::INFINITY
    };
    for dmg in &log.damages {
        if !dmg.battle_started || dmg.av > final_av_cutoff {
            continue;
        }
        if dmg.attacker_team != "Player" {
            continue;
        }
        if matches!(
            dmg.attacker_entity_type.as_str(),
            "BattleEvent" | "LevelEntity"
        ) {
            continue;
        }
        if dmg.dmg_type == "Break" {
            out.has_break_in_log = true;
        }
        let av_key = (dmg.av * 100.0).round() as i64;
        if dmg.dmg_type == "DoT" {
            *out.gt_dot_by_av.entry(av_key).or_insert(0.0) += dmg.damage;
        } else {
            *out.gt_non_dot_by_av.entry(av_key).or_insert(0.0) += dmg.damage;
            out.gt_non_dot_total += dmg.damage;
        }
        if !matches!(dmg.dmg_type.as_str(), "DoT" | "Break" | "True")
            && !matches!(dmg.formula_type.as_str(), "ByBreakDamage" | "ByPureDamage")
        {
            let base_actor = player_uid_to_name
                .get(&dmg.attacker_uid)
                .cloned()
                .unwrap_or_else(|| format!("UID_{}", dmg.attacker_uid));
            let tgt_name = enemy_uid_map
                .get(&dmg.target_uid)
                .cloned()
                .unwrap_or_else(|| dmg.target_name.clone());
            oracle_state
                .crit_oracle_queues
                .entry((av_key, base_actor))
                .or_default()
                .push((dmg.is_crit, dmg.ability_name.clone(), tgt_name));
        }
    }

    // 2. Helper: resolve entity name from TargetRef
    let resolve_ref_name = |tr: &TargetRef| -> String {
        if tr.team == "Enemy" {
            if let Some(nm) = enemy_uid_map.get(&tr.uid) {
                return nm.clone();
            }
            if !tr.name.is_empty() {
                return tr.name.clone();
            }
            return format!("敌人#{}", tr.uid);
        }
        if tr.team == "Player" {
            let eff_uid = tr.effective_player_uid();
            if let Some(nm) = player_uid_to_name.get(&eff_uid) {
                return nm.clone();
            }
            if !tr.name.is_empty() {
                return tr.name.clone();
            }
            return format!("UID_{eff_uid}");
        }
        tr.name.clone()
    };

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
            }
            continue;
        }
        if sk.actor_team != "Player" {
            continue;
        }
        if sk.skill_type == "Servant" && friend_select_all.contains(&sk.skill_config_id) {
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
    plan.player_actors = player_actors;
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
    out.replay_plan = plan;
    out.battle_event_action_plan = battle_event_action_plan;

    // 4. Enemy target plan, skip plan, windwalk, action delay deltas, enemy advance AVs, enemy deaths
    #[derive(Default)]
    struct EnemyTurnBuild {
        av: f64,
        enemy_uid: i64,
        enemy_name: String,
        sub_targets: Vec<Vec<String>>,
        sub_hp_targets: Vec<Vec<String>>,
        v2_selected_targets: Vec<Option<String>>,
        v2_hit_targets: Vec<Vec<String>>,
        closed: bool,
    }
    let mut enemy_turns_build: Vec<EnemyTurnBuild> = Vec::new();
    let mut last_player_hp: FxHashMap<i64, f64> = FxHashMap::default();
    let mut current_player_sp: FxHashMap<i64, f64> = FxHashMap::default();
    let mut sp_at_turn_start: FxHashMap<i64, f64> = FxHashMap::default();
    let mut turn_hp_lost: FxHashSet<i64> = FxHashSet::default();
    let mut v2_enemy_friend_targets: Vec<(f64, String, i32, String)> = Vec::new();
    let mut v2_enemy_advance_avs: Vec<f64> = Vec::new();
    let mut enemy_death_order: Vec<(f64, String)> = Vec::new();
    let mut enemy_action_delay_deltas: Vec<(f64, i32, f64, bool)> = Vec::new();
    let mut player_shield_avs: Vec<f64> = Vec::new();
    let mut enemy_shield_avs: Vec<f64> = Vec::new();

    // Windwalk detection: consecutive turns at same AV or MCommon_FastAction
    let mut windwalk_names_set: FxHashSet<String> = FxHashSet::default();
    let mut windwalk_events: Vec<(f64, String)> = Vec::new();
    {
        let mut prev_turn: Option<(i64, f64)> = None;
        for t in &log.turns {
            if t.owner_team == "Enemy" && t.owner_uid > 0 {
                if let Some((pu, pav)) = prev_turn {
                    if pu == t.owner_uid && (t.av - pav).abs() <= 0.05 {
                        if let Some(en) = enemy_uid_map.get(&t.owner_uid) {
                            windwalk_names_set.insert(en.clone());
                            windwalk_events.push((t.av, en.clone()));
                        }
                    }
                }
                prev_turn = Some((t.owner_uid, t.av));
            } else if !t.is_env {
                prev_turn = None;
            }
        }
        for me in &log.modifier_events {
            if me.battle_started
                && !me.is_resist
                && me.modifier_name == "MCommon_FastAction"
                && me.owner.team == "Enemy"
                && me.caster.uid == me.owner.uid
            {
                if let Some(en) = enemy_uid_map.get(&me.owner.uid) {
                    windwalk_names_set.insert(en.clone());
                    let av_r = (me.av * 100.0).round() / 100.0;
                    if !windwalk_events
                        .iter()
                        .any(|(a, n)| (*a - av_r).abs() <= 0.05 && n == en)
                    {
                        windwalk_events.push((av_r, en.clone()));
                    }
                }
            }
        }
    }

    // Stream through turns, skills, damages, stat_changes by seq for enemy target plan & delays
    {
        let mut cur_idx: Option<usize> = None;
        let mut ti = 0usize;
        let mut si = 0usize;
        let mut di = 0usize;
        let mut sci = 0usize;
        loop {
            let nt = log.turns.get(ti).map(|x| x.seq).unwrap_or(u64::MAX);
            let ns = log.skill_uses.get(si).map(|x| x.seq).unwrap_or(u64::MAX);
            let nd = log.damages.get(di).map(|x| x.seq).unwrap_or(u64::MAX);
            let nsc = log.stat_changes.get(sci).map(|x| x.seq).unwrap_or(u64::MAX);
            let m = nt.min(ns).min(nd).min(nsc);
            if m == u64::MAX {
                break;
            }
            if m == nt {
                let t = &log.turns[ti];
                ti += 1;
                if !t.is_env && t.owner_team == "Enemy" && t.owner_uid > 0 {
                    let ename = enemy_uid_map
                        .get(&t.owner_uid)
                        .cloned()
                        .unwrap_or_else(|| t.owner_name.clone());
                    cur_idx = Some(enemy_turns_build.len());
                    enemy_turns_build.push(EnemyTurnBuild {
                        av: t.av,
                        enemy_uid: t.owner_uid,
                        enemy_name: ename,
                        ..Default::default()
                    });
                    sp_at_turn_start = current_player_sp.clone();
                    turn_hp_lost.clear();
                } else {
                    cur_idx = None;
                }
            } else if m == ns {
                let s = &log.skill_uses[si];
                si += 1;
                if let Some(ci) = cur_idx {
                    if s.actor_team == "Player" {
                        enemy_turns_build[ci].closed = true;
                    } else if s.actor_team == "Enemy" {
                        if enemy_turns_build[ci].closed
                            && s.actor_uid == enemy_turns_build[ci].enemy_uid
                        {
                            enemy_turns_build[ci].closed = false;
                        }
                        if !enemy_turns_build[ci].closed {
                            let mut sel_name = None;
                            if let Some(ref st) = s.selected_target {
                                if st.team == "Player" {
                                    let pnm = resolve_ref_name(st);
                                    sel_name = Some(pnm);
                                } else if st.team == "Enemy" {
                                    if let Some(tnm) = enemy_uid_map.get(&st.uid) {
                                        let caster_nm = enemy_uid_map
                                            .get(&s.actor_uid)
                                            .cloned()
                                            .unwrap_or_else(|| enemy_turns_build[ci].enemy_name.clone());
                                        v2_enemy_friend_targets.push((
                                            (s.av * 100.0).round() / 100.0,
                                            caster_nm,
                                            s.skill_config_id as i32,
                                            tnm.clone(),
                                        ));
                                    }
                                }
                            }
                            let mut hits = Vec::new();
                            for t in &s.targets {
                                if t.team == "Player" {
                                    let nm = resolve_ref_name(t);
                                    if !hits.contains(&nm) {
                                        hits.push(nm);
                                    }
                                }
                            }
                            if hits.is_empty() {
                                if let Some(ref sn) = sel_name {
                                    hits.push(sn.clone());
                                }
                            }
                            enemy_turns_build[ci].v2_selected_targets.push(sel_name);
                            enemy_turns_build[ci].v2_hit_targets.push(hits);
                        }
                    }
                }
            } else if m == nd {
                let d = &log.damages[di];
                di += 1;
                if let Some(ci) = cur_idx {
                    if !enemy_turns_build[ci].closed
                        && d.attacker_team == "Enemy"
                        && d.target_team == "Player"
                    {
                        let pnm = resolve_ref_name(&TargetRef {
                            uid: d.target_uid,
                            team: d.target_team.clone(),
                            name: d.target_name.clone(),
                            is_servant: d.target_is_servant,
                            summoner_uid: d.target_summoner_uid,
                            entity_type: String::new(),
                        });
                        if enemy_turns_build[ci].v2_hit_targets.is_empty() {
                            enemy_turns_build[ci].v2_hit_targets.push(Vec::new());
                        }
                        if let Some(last_v) = enemy_turns_build[ci].v2_hit_targets.last_mut() {
                            if !last_v.contains(&pnm) {
                                last_v.push(pnm);
                            }
                        }
                    }
                }
            } else {
                let sc = &log.stat_changes[sci];
                sci += 1;
                if sc.battle_started && sc.entity.team == "Enemy" && sc.prop_type == "ActionDelay" && sc.prop_value < -1.0 {
                    v2_enemy_advance_avs.push((sc.av * 100.0).round() / 100.0);
                }
                if sc.battle_started && sc.entity.team == "Enemy" && sc.prop_type == "CurrentHP" && sc.prop_value <= 1e-3 {
                    if let Some(en) = enemy_uid_map.get(&sc.entity.uid) {
                        enemy_death_order.push((sc.av, en.clone()));
                    }
                }
                if sc.battle_started && sc.prop_type == "Shield" && sc.prop_value > 0.0 {
                    if sc.entity.team == "Player" {
                        player_shield_avs.push(sc.av);
                    } else if sc.entity.team == "Enemy" {
                        enemy_shield_avs.push(sc.av);
                    }
                }
                if let Some(ci) = cur_idx {
                    if !enemy_turns_build[ci].closed
                        && sc.entity.team == "Player"
                        && sc.prop_type == "ActionDelay"
                        && sc.prop_value > 0.0
                        && sc.prop_value < 15.0
                    {
                        enemy_action_delay_deltas.push((
                            sc.av,
                            sc.entity.uid as i32,
                            sc.prop_value,
                            false,
                        ));
                    }
                }
                if sc.entity.team == "Player" && sc.prop_type == "CurrentHP" {
                    let prev_hp = last_player_hp.get(&sc.entity.uid).copied().unwrap_or(sc.prop_value);
                    if sc.prop_value > 400.0 {
                        last_player_hp.insert(sc.entity.uid, sc.prop_value);
                    }
                    if let Some(ci) = cur_idx {
                        if !enemy_turns_build[ci].closed
                            && sc.prop_value > 400.0
                            && sc.prop_value < prev_hp - 100.0
                        {
                            if let Some(pname) = player_uid_to_name.get(&sc.entity.uid) {
                                turn_hp_lost.insert(sc.entity.uid);
                                if enemy_turns_build[ci].sub_hp_targets.is_empty() {
                                    enemy_turns_build[ci].sub_hp_targets.push(Vec::new());
                                }
                                enemy_turns_build[ci]
                                    .sub_hp_targets
                                    .last_mut()
                                    .unwrap()
                                    .push(pname.clone());
                            }
                        }
                    }
                } else if let Some(ci) = cur_idx {
                    if !enemy_turns_build[ci].closed
                        && sc.entity.team == "Enemy"
                        && sc.entity.uid == enemy_turns_build[ci].enemy_uid
                        && sc.prop_type == "CurrentSP"
                        && sc.prop_value == 0.0
                    {
                        enemy_turns_build[ci].sub_targets.push(Vec::new());
                        enemy_turns_build[ci].sub_hp_targets.push(Vec::new());
                    } else if sc.entity.team == "Player" && sc.prop_type == "CurrentSP" {
                        current_player_sp.insert(sc.entity.uid, sc.prop_value);
                        let sp_start = sp_at_turn_start.get(&sc.entity.uid).copied();
                        let is_static_residual =
                            sp_start.is_some_and(|s| (sc.prop_value - s).abs() < 1e-4);
                        if !enemy_turns_build[ci].closed && sc.prop_value > 0.0 && sc.prop_value <= 30.0 {
                            if let Some(pname) = player_uid_to_name.get(&sc.entity.uid) {
                                let actual_target = if is_static_residual
                                    && !turn_hp_lost.contains(&sc.entity.uid)
                                    && enemy_turns_build[ci].av < 100.0
                                {
                                    "小伊卡".to_string()
                                } else {
                                    pname.clone()
                                };
                                if enemy_turns_build[ci].sub_targets.is_empty() {
                                    enemy_turns_build[ci].sub_targets.push(Vec::new());
                                }
                                let euid = enemy_turns_build[ci].enemy_uid;
                                let last_sub = enemy_turns_build[ci].sub_targets.last_mut().unwrap();
                                if !last_sub.contains(&actual_target)
                                    || matches!(euid, 100009 | 100013)
                                {
                                    last_sub.push(actual_target);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut enemy_target_plan: Vec<(f64, String, Vec<Vec<String>>)> = Vec::new();
    let mut enemy_attack_skip_plan: Vec<(f64, String)> = Vec::new();
    for et in enemy_turns_build {
        let has_any_v2_hits = et.v2_hit_targets.iter().any(|v| !v.is_empty())
            || et.v2_selected_targets.iter().any(|v| v.is_some());
        let has_any_sub = et.sub_targets.iter().any(|v| !v.is_empty())
            || et.sub_hp_targets.iter().any(|v| !v.is_empty());
        if !has_any_v2_hits && !has_any_sub && !et.enemy_name.is_empty() {
            enemy_attack_skip_plan.push((et.av, et.enemy_name.clone()));
        }
        let mut merged_subs: Vec<Vec<String>> = if !et.v2_hit_targets.is_empty() {
            et.v2_hit_targets
        } else {
            et.sub_targets
        };
        for (i, sub) in merged_subs.iter_mut().enumerate() {
            if sub.is_empty() {
                if let Some(hp_sub) = et.sub_hp_targets.get(i) {
                    for t in hp_sub {
                        if !sub.contains(t) {
                            sub.push(t.clone());
                        }
                    }
                }
            }
        }
        if merged_subs.iter().any(|v| !v.is_empty()) && !et.enemy_name.is_empty() {
            enemy_target_plan.push((et.av, et.enemy_name, merged_subs));
        }
    }

    // 5. Modifier timeline & oracle events
    let mut v2_modifier_timeline = Vec::new();
    let mut v2_modifier_oracle_events = Vec::new();
    let mut mod_add_retarget_oracle = Vec::new();
    let mut v2_modifier_events_for_cb = Vec::new();
    for me in &log.modifier_events {
        if !me.battle_started || me.av > final_av_cutoff {
            continue;
        }
        let caster_name = if me.caster.uid > 0 {
            resolve_ref_name(&me.caster)
        } else {
            String::new()
        };
        let owner_name = if me.owner.uid > 0 {
            resolve_ref_name(&me.owner)
        } else {
            String::new()
        };
        let av_r = (me.av * 100.0).round() / 100.0;
        v2_modifier_timeline.push((
            av_r,
            me.is_resist,
            caster_name.clone(),
            owner_name.clone(),
            me.modifier_name.clone(),
            me.layer,
            me.flags.clone(),
            false,
        ));
        if !me.is_resist && !me.modifier_name.is_empty() && !owner_name.is_empty() {
            v2_modifier_oracle_events.push((
                av_r,
                caster_name.clone(),
                owner_name.clone(),
                me.modifier_name.clone(),
                false,
            ));
            v2_modifier_events_for_cb.push((
                av_r,
                caster_name.clone(),
                owner_name.clone(),
                me.modifier_name.clone(),
                false,
            ));
            if me.owner.team == "Enemy" {
                mod_add_retarget_oracle.push((
                    av_r,
                    caster_name,
                    owner_name,
                    me.modifier_name.clone(),
                    false,
                ));
            }
        }
    }

    // 6. Enemy retarget oracle, BattleEvent retarget oracle, Aha plan
    let mut enemy_retarget_oracle = Vec::new();
    let mut battle_event_retarget_oracle = Vec::new();
    let mut replay_aha_plan = Vec::new();
    let mut cur_aha_idx: Option<usize> = None;
    {
        let mut ti = 0usize;
        let mut di = 0usize;
        loop {
            let nt = log.turns.get(ti).map(|x| x.seq).unwrap_or(u64::MAX);
            let nd = log.damages.get(di).map(|x| x.seq).unwrap_or(u64::MAX);
            if nt == u64::MAX && nd == u64::MAX {
                break;
            }
            if nt <= nd {
                let t = &log.turns[ti];
                ti += 1;
                if t.av > final_av_cutoff {
                    cur_aha_idx = None;
                    continue;
                }
                if t.owner_name == "阿哈" || t.owner_uid == 70001 {
                    let flp = if has_cycle_aha_extra_turn && t.av >= 149.95 {
                        let rem = (t.av - 150.0) % 100.0;
                        if rem.abs() <= 0.05 || (rem - 100.0).abs() <= 0.05 {
                            20.0
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    cur_aha_idx = Some(replay_aha_plan.len());
                    replay_aha_plan.push((t.av, flp, Vec::new()));
                } else {
                    cur_aha_idx = None;
                }
            } else {
                let d = &log.damages[di];
                di += 1;
                if !d.battle_started || d.av > final_av_cutoff {
                    continue;
                }
                if let Some(ai) = cur_aha_idx {
                    if d.target_team == "Enemy" {
                        let vname = enemy_uid_map
                            .get(&d.target_uid)
                            .cloned()
                            .unwrap_or_else(|| d.target_name.clone());
                        replay_aha_plan[ai].2.push(("dark".to_string(), vname, false));
                        continue;
                    }
                }
                if matches!(
                    d.attacker_entity_type.as_str(),
                    "BattleEvent" | "LevelEntity"
                ) && d.target_team == "Enemy"
                {
                    let vname = enemy_uid_map
                        .get(&d.target_uid)
                        .cloned()
                        .unwrap_or_else(|| d.target_name.clone());
                    battle_event_retarget_oracle.push((d.av, vname, false));
                } else if d.attacker_team == "Player" && d.target_team == "Enemy" {
                    let cname = player_uid_to_name
                        .get(&d.attacker_uid)
                        .cloned()
                        .unwrap_or_else(|| format!("UID_{}", d.attacker_uid));
                    let vname = enemy_uid_map
                        .get(&d.target_uid)
                        .cloned()
                        .unwrap_or_else(|| d.target_name.clone());
                    let is_sv = d.attacker_is_servant || d.dmg_type == "Servant";
                    enemy_retarget_oracle.push((d.av, cname, vname, is_sv, false));
                }
            }
        }
    }

    // 7. Mid-battle enemy spawns
    let mut v2_enemy_spawns = Vec::new();
    for sp in &log.enemy_spawns {
        if sp.is_mid_battle_summon && sp.av <= final_av_cutoff && sp.monster_id > 0 {
            v2_enemy_spawns.push((sp.av, sp.monster_id as i32, sp.name.clone()));
        }
    }

    // 8. Card buff observations
    let enemy_names_set: FxHashSet<String> = enemy_uid_map.values().cloned().collect();
    let (card_buff_confirmed_light, card_buff_observed_dark) = infer_card_buff_oracle_observations(
        loader,
        &enemy_names_set,
        &player_shield_avs,
        &enemy_shield_avs,
        &v2_modifier_events_for_cb,
    );

    oracle_state.enemy_retarget_oracle = std::cell::RefCell::new(enemy_retarget_oracle);
    oracle_state.battle_event_retarget_oracle =
        std::cell::RefCell::new(battle_event_retarget_oracle);
    oracle_state.mod_add_retarget_oracle = std::cell::RefCell::new(mod_add_retarget_oracle);
    oracle_state.enemy_death_order_oracle = enemy_death_order;
    oracle_state.enemy_target_plan = enemy_target_plan;
    oracle_state.random_chance_oracle_enabled = true;
    oracle_state.v2_modifier_oracle_enabled = !v2_modifier_timeline.is_empty();
    oracle_state.v2_modifier_oracle_events = v2_modifier_oracle_events;
    oracle_state.v2_modifier_timeline = std::cell::RefCell::new(v2_modifier_timeline);
    oracle_state.v2_enemy_advance_avs = v2_enemy_advance_avs;
    oracle_state.v2_enemy_spawns = v2_enemy_spawns;
    oracle_state.card_buff_confirmed_light = card_buff_confirmed_light;
    oracle_state.card_buff_observed_dark = card_buff_observed_dark;
    oracle_state.enemy_action_delay_deltas = enemy_action_delay_deltas;

    out.oracle_state = oracle_state;
    out.enemy_attack_skip_plan = enemy_attack_skip_plan;
    out.enemy_windwalk_names = windwalk_names_set.into_iter().collect();
    out.enemy_windwalk_events = windwalk_events;
    out.replay_aha_plan = replay_aha_plan;

    let _ = (avatar_skill_effects, servant_skill_effects, avatar_skill_target_type);
    Ok(out)
}
