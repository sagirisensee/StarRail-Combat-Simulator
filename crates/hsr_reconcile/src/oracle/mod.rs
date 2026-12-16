//! Mechanical RNG truth extraction (`AutoRngOracle`, `FullV2Oracles`, `AbilityRetargetProfile`)
//! from a parsed V2 battle log + `GameDataLoader`.

pub mod enemy;
pub mod replay;
pub mod rng;

pub use enemy::{base_enemy_name, build_enemy_uid_map};
pub use rng::{AbilityRetargetProfile, AutoRngOracle, DetScope, DetScopeKind, RetargetMode};

use crate::v2_log::{TargetRef, V2BattleLog};
use hsr_data::stage::load_stage;
use hsr_data::GameDataLoader;
use hsr_kernel::simulator::ReplayPlan;
use hsr_kernel::vm::replay_oracle::ReplayOracleState;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;

use enemy::extract_enemy_plans;
use replay::{
    build_replay_plan, collect_skill_classification, infer_entry_technique_stance_from_log,
    resolve_v2_maze_buffs_and_entry,
};
use rng::{extract_retarget_and_aha_oracles, infer_card_buff_oracle_observations};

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



pub(crate) fn resolve_ref_name(
    tr: &TargetRef,
    enemy_uid_map: &FxHashMap<i64, String>,
    player_uid_to_name: &FxHashMap<i64, String>,
) -> String {
    if tr.entity_type == "Snapshot" {
        return String::new();
    }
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
        if tr.is_servant && !tr.name.is_empty() {
            return tr.name.clone();
        }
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
}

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
        avatar_skill_stance_pairs,
        avatar_skill_trigger_keys,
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

    // Auto extra maze buffs + entry element/toughness (combine stance inference with V2 MazeBuff)
    let (mut entry_element, mut entry_toughness_val) = infer_entry_technique_stance_from_log(
        stage_spec.as_ref(),
        &enemy_uid_map,
        log,
        &avatar_damage_types,
        &avatar_skill_stance_pairs,
    );
    let (auto_extra_maze_buff_ids, v2_entry_elem, v2_entry_toughness, mut entry_actor_uid) =
        resolve_v2_maze_buffs_and_entry(
            loader,
            log,
            &team_uids,
            &avatar_damage_types,
            &skill_maze_show_stance,
        );
    if let Some(ref v2_ee) = v2_entry_elem {
        entry_element = Some(v2_ee.clone());
        let has_delta = log.meta.pre_battle_stance.iter().any(|(euid, &st)| {
            log.meta.wave0_max_stance.get(euid).copied().unwrap_or(0.0) > st && st > 0.0
        });
        if has_delta {
            entry_toughness_val = v2_entry_toughness;
        } else if v2_ee == "NoWeakness" {
            entry_toughness_val = 0.0;
        }
    }
    if log.meta.entry_element.is_some() {
        entry_element = log.meta.entry_element.clone();
    }
    if let Some(et) = log.meta.entry_toughness {
        entry_toughness_val = et;
    }
    if log.meta.entry_actor_uid.is_some() {
        entry_actor_uid = log.meta.entry_actor_uid;
    }
    let mut v2_enter_battle_owner_uid: Option<i64> = None;
    for me in &log.modifier_events {
        if !me.battle_started && !me.is_resist {
            if let Some(rest) = me
                .modifier_name
                .strip_prefix("StageAbility_MazeCommon_EnterBattle_")
            {
                if let Some(raw_elem) = rest.strip_suffix("_Modifier") {
                    if raw_elem != "MarkTeamLeader" {
                        if v2_enter_battle_owner_uid.is_none() && me.owner.uid > 0 {
                            v2_enter_battle_owner_uid = Some(me.owner.uid);
                        }
                        if entry_element.is_none() {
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
                                entry_element = Some(el.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    if entry_actor_uid.is_none() {
        entry_actor_uid = v2_enter_battle_owner_uid;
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


    let resolve_ref_name_local = |tr: &TargetRef| -> String {
        resolve_ref_name(tr, &enemy_uid_map, &player_uid_to_name)
    };

    // 3. Extract Player/Servant targets & Timeline (for ReplayPlan)
    let (plan, battle_event_action_plan) = build_replay_plan(
        loader,
        log,
        &enemy_uid_map,
        &player_uid_to_name,
        &player_actors,
        &friend_select_all,
        &enemy_select_ultra,
        &common_ultra,
        &servant_trajectory_skills,
        &avatar_skill_effects,
        &servant_skill_effects,
        &avatar_skill_target_type,
        final_av_cutoff,
    );
    out.replay_plan = plan;
    out.battle_event_action_plan = battle_event_action_plan;

    // 4. Enemy target plan, skip plan, windwalk, action delay deltas, enemy advance AVs, enemy deaths
    let enemy::EnemyPlansOutput {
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
    } = extract_enemy_plans(loader, log, &enemy_uid_map, &player_uid_to_name);

    // 5. Modifier timeline & oracle events
    let mut v2_modifier_timeline = Vec::new();
    let mut v2_modifier_oracle_events = Vec::new();
    let mut mod_add_retarget_oracle = Vec::new();
    let mut v2_modifier_events_for_cb = Vec::new();
    let mut last_add_key: Option<(i64, String, String, i32)> = None;
    let mut last_add_is_stack = false;
    for me in &log.modifier_events {
        if me.av > final_av_cutoff {
            continue;
        }
        if !me.is_resist && me.modifier_name.is_empty() {
            continue;
        }
        let caster_name = if me.caster.uid > 0 {
            resolve_ref_name_local(&me.caster)
        } else {
            String::new()
        };
        let owner_name = if me.owner.uid > 0 {
            resolve_ref_name_local(&me.owner)
        } else {
            String::new()
        };
        if owner_name.is_empty() {
            continue;
        }
        let av_r = (me.av * 100.0).round() / 100.0;
        let av_cents = (av_r * 100.0).round() as i64;
        if !me.is_resist {
            let cur_key = (av_cents, owner_name.clone(), me.modifier_name.clone(), me.layer);
            if !me.is_stack && last_add_is_stack && last_add_key.as_ref() == Some(&cur_key) {
                continue;
            }
            last_add_key = Some(cur_key);
            last_add_is_stack = me.is_stack;
        } else {
            last_add_key = None;
            last_add_is_stack = false;
        }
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
        if !me.is_resist {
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
            mod_add_retarget_oracle.push((
                av_r,
                caster_name,
                owner_name,
                me.modifier_name.clone(),
                false,
            ));
        }
    }



    // 6. Enemy retarget oracle, BattleEvent retarget oracle, Aha plan
    let rng::RetargetAndAhaOutput {
        enemy_retarget_oracle,
        bound_followup_retarget_oracle,
        battle_event_retarget_oracle,
        random_config_oracle,
        random_chance_oracle,
        ally_retarget_oracle,
        replay_aha_plan,
    } = extract_retarget_and_aha_oracles(
        loader,
        log,
        &enemy_uid_map,
        &player_uid_to_name,
        &avatar_skill_effects,
        &servant_skill_effects,
        &avatar_skill_target_type,
        &avatar_skill_trigger_keys,
        &player_max_sp_map,
        has_cycle_aha_extra_turn,
        final_av_cutoff,
    );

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
    oracle_state.bound_followup_retarget_oracle =
        std::cell::RefCell::new(bound_followup_retarget_oracle);
    oracle_state.battle_event_retarget_oracle =
        std::cell::RefCell::new(battle_event_retarget_oracle);
    oracle_state.random_config_oracle = std::cell::RefCell::new(random_config_oracle);
    oracle_state.random_chance_oracle = std::cell::RefCell::new(random_chance_oracle);
    oracle_state.ally_retarget_oracle = std::cell::RefCell::new(ally_retarget_oracle);
    oracle_state.ally_retarget_enemy_uids = enemy_uid_map.keys().map(|&k| k as i32).collect();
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

    Ok(out)
}
