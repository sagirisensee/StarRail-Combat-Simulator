//! Enemy UID mapping, enemy target/skip plans, windwalk, and enemy death/delay tracking.

use crate::v2_log::{TargetRef, V2BattleLog};
use hsr_data::excel::unwrap_excel_f64;
use hsr_data::stage::CompiledStageSpec;
use hsr_data::GameDataLoader;
use rustc_hash::{FxHashMap, FxHashSet};
use super::resolve_ref_name;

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



pub(crate) struct EnemyPlansOutput {
    pub enemy_target_plan: Vec<(f64, String, Vec<Vec<String>>)>,
    pub enemy_attack_skip_plan: Vec<(f64, String)>,
    pub windwalk_names_set: FxHashSet<String>,
    pub windwalk_events: Vec<(f64, String)>,
    pub v2_enemy_advance_avs: Vec<f64>,
    pub enemy_death_order: Vec<(f64, String)>,
    pub enemy_action_delay_deltas: Vec<(f64, i32, f64, bool)>,
    pub player_shield_avs: Vec<f64>,
    pub enemy_shield_avs: Vec<f64>,
    pub player_max_sp_map: FxHashMap<i64, f64>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn extract_enemy_plans(
    loader: &GameDataLoader,
    log: &V2BattleLog,
    enemy_uid_map: &FxHashMap<i64, String>,
    player_uid_to_name: &FxHashMap<i64, String>,
) -> EnemyPlansOutput {
    let resolve_ref_name = |tr: &TargetRef| -> String {
        resolve_ref_name(tr, enemy_uid_map, player_uid_to_name)
    };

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
    let mut player_max_sp_map: FxHashMap<i64, f64> = FxHashMap::default();
    for m in &log.pre_battle_team {
        let msp = m
            .panel_stats
            .get("MaxSP")
            .or_else(|| m.panel_stats.get("MaxSpecialSP"))
            .copied()
            .unwrap_or(0.0);
        if msp > 0.0 {
            player_max_sp_map.insert(m.uid, msp);
        }
    }
    if let Some(avs) = &loader.tables.avatars {
        for (&aid, row) in avs {
            if !player_max_sp_map.contains_key(&aid) {
                let sp_need = unwrap_excel_f64(row.get("SPNeed"), 0.0);
                if sp_need > 0.0 {
                    player_max_sp_map.insert(aid, sp_need);
                }
            }
        }
    }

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
        let mut in_enemy_action_ad_window = false;
        let mut enemy_turn_ad_reset_seen = false;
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
                in_enemy_action_ad_window = !t.is_env && t.owner_team == "Enemy";
                enemy_turn_ad_reset_seen = false;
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
                if s.battle_started && s.actor_team == "Player" {
                    in_enemy_action_ad_window = false;
                }
                if let Some(ci) = cur_idx {
                    if s.actor_team == "Player" {
                        enemy_turns_build[ci].closed = true;
                    } else if s.actor_team == "Enemy" {
                        // Resume enemy turn if a player counter/ult interrupted between sub-actions
                        // (matches Python EnemyTurnTracker._maybe_resume_paused).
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
                if sc.battle_started && sc.prop_type == "ActionDelay" {
                    if in_enemy_action_ad_window && !enemy_turn_ad_reset_seen {
                        if sc.entity.team == "Enemy" && sc.prop_value > 10.0 {
                            enemy_turn_ad_reset_seen = true;
                        } else if sc.entity.team == "Player" && sc.prop_value <= 1e-6 {
                            enemy_turn_ad_reset_seen = true;
                        } else if sc.entity.team == "Player"
                            && sc.entity.uid > 0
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
                }
                if sc.battle_started && sc.entity.team == "Enemy" && sc.prop_type == "CurrentSP" && sc.prop_value > 0.0 {
                    in_enemy_action_ad_window = true;
                    enemy_turn_ad_reset_seen = false;
                }
                if sc.battle_started && sc.entity.team == "Player" && sc.prop_type == "CurrentSP" {
                    let max_sp = player_max_sp_map.get(&sc.entity.uid).copied().unwrap_or(0.0);
                    let min_ult_spend = if max_sp > 0.0 { max_sp * 0.8 } else { 50.0 };
                    if sc.prop_value < -min_ult_spend.max(1.0) {
                        in_enemy_action_ad_window = false;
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
        let mut sub_lists = et.sub_targets;
        for (i, sub) in sub_lists.iter_mut().enumerate() {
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
        let n_v2 = et.v2_selected_targets.len().max(et.v2_hit_targets.len());
        if n_v2 > 0 {
            while sub_lists.len() < n_v2 {
                sub_lists.push(Vec::new());
            }
            for idx in 0..n_v2 {
                let sr_sel = et.v2_selected_targets.get(idx).and_then(|o| o.as_ref());
                let sr_v2_hits = et.v2_hit_targets.get(idx).map(|v| v.as_slice()).unwrap_or(&[]);
                if !sr_v2_hits.is_empty() {
                    let mut ordered = Vec::new();
                    if let Some(s) = sr_sel {
                        ordered.push(s.clone());
                    }
                    for ht in sr_v2_hits {
                        if !ht.is_empty() && !ordered.contains(ht) {
                            ordered.push(ht.clone());
                        }
                    }
                    sub_lists[idx] = ordered;
                } else if let Some(s) = sr_sel {
                    let mut ordered = vec![s.clone()];
                    for x in &sub_lists[idx] {
                        if x != s {
                            ordered.push(x.clone());
                        }
                    }
                    sub_lists[idx] = ordered;
                }
            }
        }
        if sub_lists.iter().any(|v| !v.is_empty()) && !et.enemy_name.is_empty() {
            enemy_target_plan.push((et.av, et.enemy_name, sub_lists));
        }
    }
    for (f_av, f_caster, _f_sid, f_tgt) in v2_enemy_friend_targets {
        if !f_caster.is_empty() && !f_tgt.is_empty() {
            enemy_target_plan.push((f_av, f_caster, vec![vec![f_tgt]]));
        }
    }


    EnemyPlansOutput {
        enemy_target_plan,
        enemy_attack_skip_plan,
        windwalk_names_set,
        windwalk_events,
        v2_enemy_advance_avs,
        enemy_death_order,
        enemy_action_delay_deltas,
        player_shield_avs,
        enemy_shield_avs,
        player_max_sp_map,
    }
}
