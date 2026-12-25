#![allow(unused_imports)]
use crate::damage::{calculate_damage, CritMode, DamageBreakdown, DamageInput};
use crate::entity::{Entity, EntityId};
use crate::expr::{dotnet_hash, eval_compiled_expr};
use crate::priority_table::{ActionKind, ActionScheduleCategory, DamageType};
use crate::scheduler::ActionScheduler;
use crate::sp::SkillPointManager;
use crate::status::{StatType, StatusCategory, StatusManager, StatusTagMask};
use crate::vm::executor::{
    resolve_custom_str, AvatarChangeBlueprint, BattleEventBlueprint, BattleEventSkillMeta,
    BattleWorld, CommonSkillDef, DamageEventRecord, ElationSkillSpec, PendingAfterAttack,
    PendingElationEchoAdd, PendingElationStart, PendingElationUnit, PendingInsertAbility,
    PendingInsertAction, ServantBlueprint, SkillPropertyOverride, SummonMonsterBlueprint,
};
use crate::vm::ir::{
    parse_hash_from_value, parse_postfix_expr, CompiledAbilityBundle, DynamicFloatSpec,
};
use crate::vm::modifier_engine::{
    convert_property_pair, element_penetrate_prop, is_max_hp_affecting_prop, AddModifierParams,
    ModifierEngine,
};
use crate::vm::predicates::{
    compare_values, eval_predicate, normalize_element, str_val, PredicateWorld,
};
use crate::vm::target_alias::{
    resolve_target_type, ExecutionContext, TargetEntityView, TargetWorld,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

impl BattleWorld {
    pub fn record_infinite_seen_name(&mut self, full_name: &str) {
        let (base, num) = if let Some((b, s)) = full_name.rsplit_once('_') {
            if let Ok(n) = s.parse::<usize>() {
                (b, n)
            } else {
                (full_name, 1)
            }
        } else {
            (full_name, 1)
        };
        let entry = self
            .infinite_seen_names
            .entry(base.to_string())
            .or_insert(0);
        if num > *entry {
            *entry = num;
        }
    }

    pub fn alloc_infinite_enemy_name(&mut self, base_name: &str) -> String {
        let mut max_seen = self
            .infinite_seen_names
            .get(base_name)
            .copied()
            .unwrap_or(0);
        for e in &self.entities {
            if e.name == base_name {
                max_seen = max_seen.max(1);
            } else if let Some(rest) = e
                .name
                .strip_prefix(base_name)
                .and_then(|s| s.strip_prefix('_'))
            {
                if let Ok(n) = rest.parse::<usize>() {
                    max_seen = max_seen.max(n);
                }
            }
        }
        let next = max_seen + 1;
        self.infinite_seen_names.insert(base_name.to_string(), next);
        if next == 1 {
            base_name.to_string()
        } else {
            format!("{}_{}", base_name, next)
        }
    }


    pub(crate) fn exec_show_battle_card_buff_selection(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let Some(groups) = map.get("SelectItemGroups").and_then(Value::as_array) else {
            return Ok(());
        };
        if groups.is_empty() {
            return Ok(());
        }
        struct CardCandidate {
            index: usize,
            light_buff_id: i64,
            dark_buff_id: i64,
            weight: f64,
        }
        let mut candidates: Vec<CardCandidate> = Vec::with_capacity(groups.len());
        for (idx, grp_val) in groups.iter().enumerate() {
            let Some(grp) = grp_val.as_object() else {
                continue;
            };
            let l_id = grp
                .get("LightSelection")
                .and_then(Value::as_object)
                .map(|m| self.eval_dynamic_value(m.get("MazeBuffID"), ctx, 0.0).round() as i64)
                .unwrap_or(0);
            let d_id = grp
                .get("DarkSelection")
                .and_then(Value::as_object)
                .map(|m| self.eval_dynamic_value(m.get("MazeBuffID"), ctx, 0.0).round() as i64)
                .unwrap_or(0);
            let weight = self.eval_dynamic_value(grp.get("AutoSelectWeight"), ctx, 0.0);
            candidates.push(CardCandidate {
                index: idx,
                light_buff_id: l_id,
                dark_buff_id: d_id,
                weight,
            });
        }
        if candidates.is_empty() {
            return Ok(());
        }
        let pick_by_weight = |slice: &[&CardCandidate]| -> usize {
            let mut best_idx = slice[0].index;
            let mut best_w = slice[0].weight;
            for c in slice.iter().skip(1) {
                if c.weight > best_w {
                    best_w = c.weight;
                    best_idx = c.index;
                }
            }
            best_idx
        };
        let chosen_idx = if !self.oracle.card_buff_confirmed_light.is_empty()
            || !self.oracle.card_buff_observed_dark.is_empty()
        {
            let av = self.current_av;
            let surviving: Vec<&CardCandidate> = candidates
                .iter()
                .filter(|c| {
                    !self
                        .oracle
                        .card_buff_observed_dark
                        .iter()
                        .any(|&(oav, mid)| (oav - av).abs() <= 0.5 && mid == c.dark_buff_id)
                })
                .collect();
            if let Some(confirmed) = surviving.iter().find(|c| {
                self.oracle.card_buff_confirmed_light
                    .iter()
                    .any(|&(oav, mid)| (oav - av).abs() <= 0.5 && mid == c.light_buff_id)
            }) {
                confirmed.index
            } else if surviving.len() == 1 {
                surviving[0].index
            } else if !surviving.is_empty() {
                pick_by_weight(&surviving)
            } else {
                let all_refs: Vec<&CardCandidate> = candidates.iter().collect();
                pick_by_weight(&all_refs)
            }
        } else {
            let all_refs: Vec<&CardCandidate> = candidates.iter().collect();
            pick_by_weight(&all_refs)
        };

        let Some(chosen_group) = groups.get(chosen_idx).and_then(Value::as_object) else {
            return Ok(());
        };
        self.apply_card_buff_selection(chosen_group.get("LightSelection"), ctx)?;
        for (idx, grp_val) in groups.iter().enumerate() {
            if idx != chosen_idx {
                if let Some(grp) = grp_val.as_object() {
                    self.apply_card_buff_selection(grp.get("DarkSelection"), ctx)?;
                }
            }
        }
        if let Some(Value::Array(on_select)) = chosen_group.get("OnSelect") {
            if !on_select.is_empty() {
                let tasks = on_select.clone();
                self.execute_tasks(&tasks, ctx)?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply_card_buff_selection(
        &mut self,
        sel: Option<&Value>,
        ctx: &ExecutionContext,
    ) -> Result<(), String> {
        let Some(sel_map) = sel.and_then(Value::as_object) else {
            return Ok(());
        };
        let mb_id = self
            .eval_dynamic_value(sel_map.get("MazeBuffID"), ctx, 0.0)
            .round() as i64;
        if mb_id <= 0 {
            return Ok(());
        }
        let Some(affixes) = self.maze_buff_abilities.get(&mb_id).cloned() else {
            return Ok(());
        };
        if affixes.is_empty() {
            return Ok(());
        }
        self.sync_views();
        let mut targets = if sel_map.get("UseTarget").is_some() {
            resolve_target_type(self, sel_map.get("UseTarget"), ctx)
        } else {
            Vec::new()
        };
        if targets.is_empty() {
            targets.push(if ctx.caster_id.is_empty() {
                "__LEVEL__".to_string()
            } else {
                ctx.caster_id.clone()
            });
        }
        const MAZE_BUFF_PARAM_HASHES: [i32; 5] =
            [462955996, 59671469, 1625755410, 866240523, -1862642832];
        for tid in &targets {
            for (ab_name, params) in &affixes {
                if !self.bundle.abilities.contains_key(ab_name) {
                    continue;
                }
                let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
                for (pidx, &val) in params.iter().enumerate() {
                    if pidx < MAZE_BUFF_PARAM_HASHES.len() {
                        let h = MAZE_BUFF_PARAM_HASHES[pidx];
                        init_dyn.insert(h, val);
                        self.set_equip_dynamic(tid.clone(), ab_name.clone(), h, val);
                        if tid != "__LEVEL__" {
                            self.entity_dynamics.insert((tid.clone(), h), val);
                        }
                    }
                }
                let before_uids: FxHashSet<u64> = self
                    .modifier_engine
                    .get_owner_modifier_uids(tid, None)
                    .into_iter()
                    .collect();
                let mut a_ctx = ExecutionContext::new(tid, ab_name);
                a_ctx.ability_target_ids = vec![tid.clone()];
                a_ctx.modifier_owner_id = Some(tid.clone());
                a_ctx.local_dynamics = init_dyn;
                self.added_abilities.remove(&(tid.clone(), ab_name.clone()));
                self.execute_ability(ab_name, a_ctx, "OnAdd")?;
                let after_uids = self.modifier_engine.get_owner_modifier_uids(tid, None);
                for uid in after_uids {
                    if !before_uids.contains(&uid) {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            if m.ability_name == *ab_name {
                                for (pidx, &val) in params.iter().enumerate() {
                                    if pidx < MAZE_BUFF_PARAM_HASHES.len() {
                                        m.dynamic_values
                                            .insert(MAZE_BUFF_PARAM_HASHES[pidx], val);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }


    pub(crate) fn exec_summon_monster(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        const MAX_ENEMY_SLOTS: usize = 5;
        let Some(Value::Array(data_list)) = map.get("SummonMonsterDataList") else {
            return Ok(());
        };
        let delay_ratio_override = map.get("DelayRatio");
        let inherit_summoner_weakness = map
            .get("InheritSummonerWeakness")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let caster_id = ctx.caster_id.clone();
        let summoner_weaknesses = if inherit_summoner_weakness {
            self.get_entity(&caster_id).map(|e| e.weaknesses.clone())
        } else {
            None
        };
        let mut spawned_entries: Vec<(String, SummonMonsterBlueprint)> = Vec::new();

        if self.is_infinite_wave
            && data_list
                .first()
                .and_then(Value::as_object)
                .and_then(|em| em.get("LocationType"))
                .and_then(Value::as_str)
                == Some("FormationRecord")
        {
            let em = data_list[0].as_object().unwrap();
            let limit = self.infinite_wave_pool.len().min(self.infinite_wave_max_count);
            if self.infinite_wave_cursor < limit {
                let (bp, _eg) = self.infinite_wave_pool[self.infinite_wave_cursor].clone();
                self.infinite_wave_cursor += 1;
                let summon_name = self.alloc_infinite_enemy_name(&bp.name);
                let slot_val = em
                    .get("MonsterSlot")
                    .map(|s| self.eval_dynamic_value(Some(s), ctx, -1.0).round() as i32)
                    .unwrap_or(-1);
                let init_dist = if let Some(dr_spec) = delay_ratio_override {
                    let dr = self.eval_dynamic_value(Some(dr_spec), ctx, 0.3);
                    (10000.0 * dr).max(0.0)
                } else {
                    bp.initial_distance
                };
                let eid = EntityId(self.next_summon_eid);
                self.next_summon_eid += 1;
                let mut ent = Entity::new(eid, summon_name.clone(), bp.base_speed, bp.max_hp, true);
                ent.base_atk = bp.base_atk;
                ent.base_def = bp.base_def;
                ent.base_effect_res = bp.effect_res;
                ent.level = bp.level;
                ent.max_toughness = bp.max_toughness;
                ent.current_toughness = bp.max_toughness;
                ent.max_stance_count = bp.stance_count.max(1);
                ent.current_stance_count = bp.stance_count.max(1);
                ent.distance_remaining = init_dist;
                ent.is_boss = bp.is_boss;
                ent.weaknesses = summoner_weaknesses
                    .clone()
                    .unwrap_or_else(|| bp.weaknesses.clone());
                ent.damage_res = bp.damage_res.clone();
                ent.monster_id = bp.monster_id;
                ent.monster_template_id = bp.monster_template_id;
                ent.summon_ids = bp.summon_ids.clone();
                ent.monster_rank = bp.rank.clone();
                ent.custom_value_tag_hashes = bp.custom_value_tag_hashes.clone();

                let max_field = self.infinite_wave_max_field.max(1);
                let target_slot: usize = if slot_val >= 0 {
                    slot_val as usize
                } else {
                    let mut occupied = FxHashSet::default();
                    let mut fallback_idx = 0usize;
                    for e in &self.entities {
                        if !e.is_enemy
                            || e.is_stage_controller
                            || e.is_battle_event
                            || e.is_countdown
                            || e.not_in_formation
                            || self.removed_from_formation.contains(&e.name)
                        {
                            continue;
                        }
                        if e.current_hp > 0.0 || e.in_deathrattle_limbo {
                            let s = e.infinite_formation_slot.unwrap_or(fallback_idx);
                            occupied.insert(s);
                        }
                        fallback_idx += 1;
                    }
                    (0..max_field)
                        .find(|s| !occupied.contains(s))
                        .unwrap_or(max_field)
                };
                ent.infinite_formation_slot = Some(target_slot);
                if self.diag.trace_enabled {
                    self.diag.infinite_spawn_diag.push((
                        self.current_av,
                        summon_name.clone(),
                        target_slot,
                        self.recorded_formation_slots.clone(),
                    ));
                }

                let mut replace_idx: Option<(usize, String)> = None;
                let mut fallback_idx = 0usize;
                for (idx, e) in self.entities.iter().enumerate() {
                    if !e.is_enemy
                        || e.is_stage_controller
                        || e.is_battle_event
                        || e.is_countdown
                        || e.not_in_formation
                        || self.removed_from_formation.contains(&e.name)
                    {
                        continue;
                    }
                    let cur_slot = e.infinite_formation_slot.unwrap_or(fallback_idx);
                    fallback_idx += 1;
                    if e.current_hp <= 0.0 && !e.in_deathrattle_limbo && cur_slot == target_slot {
                        replace_idx = Some((idx, e.name.clone()));
                        break;
                    }
                }

                let insert_idx = if let Some((idx, dead_name)) = replace_idx {
                    self.removed_from_formation.insert(dead_name);
                    idx
                } else {
                    let mut chosen: Option<usize> = None;
                    let mut last_in_fmt_idx: Option<usize> = None;
                    let mut fb = 0usize;
                    for (idx, e) in self.entities.iter().enumerate() {
                        if !e.is_enemy
                            || e.is_stage_controller
                            || e.is_battle_event
                            || e.is_countdown
                            || e.not_in_formation
                            || self.removed_from_formation.contains(&e.name)
                        {
                            continue;
                        }
                        last_in_fmt_idx = Some(idx);
                        let cur_slot = e.infinite_formation_slot.unwrap_or(fb);
                        fb += 1;
                        if cur_slot > target_slot {
                            chosen = Some(idx);
                            break;
                        }
                    }
                    chosen
                        .or_else(|| last_in_fmt_idx.map(|i| i + 1))
                        .unwrap_or(self.entities.len())
                };
                self.next_spawn_seq += 1;
                let seq = self.next_spawn_seq;
                self.entities.insert(insert_idx, ent);
                self.entities[insert_idx].spawn_seq = seq;
                for (&dk, &dv) in &bp.initial_dynamics {
                    self.entity_dynamics.insert((summon_name.clone(), dk), dv);
                }
                self.newly_summoned_enemies
                    .push((summon_name.clone(), bp.ai_spec_json.clone()));
                spawned_entries.push((summon_name, bp));
            }
        } else {
        for entry in data_list {
            let Some(em) = entry.as_object() else {
                continue;
            };
            let in_formation_count = self
                .entities
                .iter()
                .filter(|e| {
                    e.is_enemy
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                        && !e.is_stage_controller
                        && !e.is_battle_event
                        && !e.is_countdown
                        && !e.not_in_formation
                        && !self.removed_from_formation.contains(&e.name)
                })
                .count();
            if in_formation_count >= MAX_ENEMY_SLOTS {
                break;
            }

            let mut mid = self
                .eval_dynamic_value(em.get("MonsterID"), ctx, 0.0)
                .round_ties_even() as i32;
            if mid <= 0 {
                if let Some(cv) = em.get("MonsterIDFromCustomValue") {
                    if let Some(h) = parse_hash_from_value(cv) {
                        let v = self.resolve_hash_value(h, ctx);
                        if v > 0.0 {
                            mid = v.round_ties_even() as i32;
                        }
                    }
                }
            }
            let caster_summon_ids: Vec<i32> = self
                .get_entity(&caster_id)
                .map(|e| e.summon_ids.clone())
                .unwrap_or_default();
            let explicit_mid = mid > 0;
            if mid <= 0 {
                if let Some(&first_caster_sid) = caster_summon_ids.first() {
                    mid = first_caster_sid;
                }
            }
            if mid <= 0 && !self.summon_blueprints.is_empty() {
                // Match Python stage_runner.py:721-722 fallback when MonsterID hash (e.g. SummonID01) is unset:
                // prefer v2_enemy_spawns near current_av if available, else first deterministic wave summon blueprint.
                let cur_av = self.current_av;
                for (idx, (sp_av, sp_id, _sp_name)) in self.oracle.v2_enemy_spawns.iter().enumerate() {
                    if self.oracle.used_v2_spawn_indices.contains(&idx) {
                        continue;
                    }
                    if (*sp_av - cur_av).abs() <= 0.15 {
                        if self.summon_blueprints.contains_key(sp_id) {
                            mid = *sp_id;
                            self.oracle.used_v2_spawn_indices.insert(idx);
                            break;
                        }
                        let sp_str = sp_id.to_string();
                        if let Some((&cid, _)) = self.summon_blueprints.iter().find(|(&cid, bp)| {
                            bp.monster_template_id == *sp_id || cid.to_string().starts_with(&sp_str)
                        }) {
                            mid = cid;
                            self.oracle.used_v2_spawn_indices.insert(idx);
                            break;
                        }
                    }
                }
                if mid <= 0 {
                    if let Some(&first_mid) = self.summon_blueprints.keys().min() {
                        mid = first_mid;
                    }
                }
            }
            if mid <= 0 {
                if self.diag.trace_enabled {
                    self.diag.delay_diag.push((
                        self.current_av,
                        caster_id.clone(),
                        0.0,
                        0.0,
                        format!("summon_skip_mid0(ab={})", ctx.ability_name),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        self.summon_blueprints.keys().map(|k| k.to_string()).collect(),
                    ));
                }
                continue;
            }
            if !self.oracle.v2_enemy_spawns.is_empty()
                && self.infinite_wave_pool.is_empty()
                && self.summon_blueprints.len() > 1
                && (!explicit_mid || self.summon_blueprints.contains_key(&mid))
            {
                let cur_av = self.current_av;
                let mut picked_mid: Option<i32> = None;
                let mut picked_idx: Option<usize> = None;
                for (idx, (sp_av, sp_id, _sp_name)) in self.oracle.v2_enemy_spawns.iter().enumerate() {
                    if self.oracle.used_v2_spawn_indices.contains(&idx) {
                        continue;
                    }
                    if (*sp_av - cur_av).abs() <= 0.15 {
                        if self.summon_blueprints.contains_key(sp_id) {
                            picked_mid = Some(*sp_id);
                            picked_idx = Some(idx);
                            break;
                        }
                        let sp_str = sp_id.to_string();
                        if let Some((&cid, _)) = self.summon_blueprints.iter().find(|(&cid, bp)| {
                            bp.monster_template_id == *sp_id || cid.to_string().starts_with(&sp_str)
                        }) {
                            picked_mid = Some(cid);
                            picked_idx = Some(idx);
                            break;
                        }
                    }
                }
                if let (Some(pm), Some(pidx)) = (picked_mid, picked_idx) {
                    self.oracle.used_v2_spawn_indices.insert(pidx);
                    mid = pm;
                }
            }

            let bp_opt = self
                .summon_blueprints
                .get(&mid)
                .or_else(|| {
                    self.summon_blueprints
                        .values()
                        .find(|b| b.monster_template_id == mid)
                })
                .cloned();
            let Some(bp) = bp_opt else {
                if self.diag.trace_enabled {
                    self.diag.delay_diag.push((
                        self.current_av,
                        caster_id.clone(),
                        0.0,
                        0.0,
                        format!("summon_no_bp(mid={mid})"),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        self.summon_blueprints.keys().map(|k| k.to_string()).collect(),
                    ));
                }
                continue;
            };

            let caster_seq = {
                let c = self
                    .summon_seq_by_caster
                    .entry(caster_id.clone())
                    .or_insert(0);
                *c += 1;
                *c
            };
            let mut summon_name = {
                let s = self
                    .summon_seq_by_name
                    .entry(bp.name.clone())
                    .or_insert(0);
                *s += 1;
                format!("{}_{}", bp.name, *s)
            };
            while self.entities.iter().any(|e| e.name == summon_name) {
                let s = self
                    .summon_seq_by_name
                    .entry(bp.name.clone())
                    .or_insert(0);
                *s += 1;
                summon_name = format!("{}_{}", bp.name, *s);
            }

            let init_dist = if let Some(dr_spec) = delay_ratio_override {
                let dr = self.eval_dynamic_value(Some(dr_spec), ctx, bp.initial_delay_ratio);
                (10000.0 * dr).max(0.0)
            } else {
                bp.initial_distance
            };

            let eid = EntityId(self.next_summon_eid);
            self.next_summon_eid += 1;
            let mut ent = Entity::new(eid, summon_name.clone(), bp.base_speed, bp.max_hp, true);
            ent.base_atk = bp.base_atk;
            ent.base_def = bp.base_def;
            ent.base_effect_res = bp.effect_res;
            ent.level = bp.level;
            ent.max_toughness = bp.max_toughness;
            ent.current_toughness = bp.max_toughness;
            ent.max_stance_count = bp.stance_count.max(1);
            ent.current_stance_count = bp.stance_count.max(1);
            ent.distance_remaining = init_dist;
            ent.is_boss = bp.is_boss;
            ent.weaknesses = summoner_weaknesses
                .clone()
                .unwrap_or_else(|| bp.weaknesses.clone());
            ent.damage_res = bp.damage_res.clone();
            ent.monster_id = bp.monster_id;
            ent.monster_template_id = bp.monster_template_id;
            ent.summon_ids = bp.summon_ids.clone();
            ent.monster_rank = bp.rank.clone();
            ent.master_name = Some(caster_id.clone());
            if let Some(gl_spec) = em.get("GroupLeader") {
                let gl_targets = resolve_target_type(self, Some(gl_spec), ctx);
                if let Some(gl_name) = gl_targets.into_iter().next() {
                    ent.group_leader_name = Some(gl_name);
                }
            }
            ent.custom_value_tag_hashes = bp.custom_value_tag_hashes.clone();
            ent.max_phase = bp.max_phase.max(bp.phase_max_hps.len() as i32).max(1);
            ent.phase_max_hps = bp.phase_max_hps.clone();
            ent.phase_max_toughnesses = bp.phase_max_toughnesses.clone();

            let loc_type = em
                .get("LocationType")
                .and_then(Value::as_str)
                .unwrap_or("");
            let caster_idx = self
                .entities
                .iter()
                .position(|e| {
                    e.name == caster_id
                        && e.is_enemy
                        && !e.is_battle_event
                        && !e.is_countdown
                })
                .or_else(|| {
                    self.entities.iter().position(|e| {
                        e.is_enemy
                            && e.is_boss
                            && e.current_hp > 0.0
                            && !e.is_battle_event
                            && !e.is_countdown
                    })
                })
                .or_else(|| {
                    self.entities.iter().position(|e| {
                        e.is_enemy
                            && e.current_hp > 0.0
                            && !e.is_battle_event
                            && !e.is_countdown
                    })
                })
                .unwrap_or(self.entities.len());
            let first_enemy_idx = self
                .entities
                .iter()
                .position(|e| e.is_enemy && !e.is_battle_event && !e.is_countdown)
                .unwrap_or(self.entities.len());

            let insert_idx = match loc_type {
                "KeepOnEdge" => {
                    if caster_seq % 2 == 0 {
                        caster_idx
                    } else {
                        (caster_idx + 1).min(self.entities.len())
                    }
                }
                "AroundCaster" => match (caster_seq - 1) % 3 + 1 {
                    1 => first_enemy_idx,
                    2 => (caster_idx + 1).min(self.entities.len()),
                    _ => caster_idx,
                },
                "BeforeCaster" => caster_idx,
                "AfterCaster" => (caster_idx + 1).min(self.entities.len()),
                "First" | "KeepOnFirst" => first_enemy_idx,
                "Last" | "KeepOnLast" => self.entities.len(),
                _ => self.entities.len(),
            };
            self.next_spawn_seq += 1;
            let seq = self.next_spawn_seq;
            self.entities.insert(insert_idx, ent);
            self.entities[insert_idx].spawn_seq = seq;
            for (&dk, &dv) in &bp.initial_dynamics {
                self.entity_dynamics.insert((summon_name.clone(), dk), dv);
            }
            self.newly_summoned_enemies
                .push((summon_name.clone(), bp.ai_spec_json.clone()));
            spawned_entries.push((summon_name, bp));
        }
        }

        if !spawned_entries.is_empty() {
            self.sync_views();
            let spawned_names: Vec<String> = spawned_entries.iter().map(|(n, _)| n.clone()).collect();
            self.named_targets_map
                .insert("LastSummonMonsters".to_string(), spawned_names);
            for (sname, bp) in spawned_entries {
                self.init_spawned_monster(&sname, &bp)?;
            }
            self.sync_views();
        }
        Ok(())
    }

    /// Initialize a newly spawned monster (OnListenCharacterCreate, halos, MaxHP sync,
    /// AbilityList OnAdd, PassiveSkillInitiate / passive_start_abilities OnStart,
    /// and Monster_Common_PassiveSkill_StanceBreak_Action).
    pub fn init_spawned_monster(
        &mut self,
        sname: &str,
        bp: &SummonMonsterBlueprint,
    ) -> Result<(), String> {
        let pre_max_hp = self.calculate_entity_stat(sname, StatType::MaxHpPercent, false, None);
        let mut create_ctx = ExecutionContext::new(sname, "");
        create_ctx.param_entity_id = Some(sname.to_string());
        self.dispatch_param_flag_callback("CallBackBefore_OnListenCharacterCreate", &create_ctx)?;
        self.dispatch_event("OnListenCharacterCreate", None, &mut create_ctx)?;
        self.attach_halos_to_new_entity(sname)?;

        // Scale HP proportionally only if MaxHP increased during OnListenCharacterCreate / halos,
        // preserving any HP loss applied by OnListenCharacterCreate (e.g. LoseHPByRatio).
        let new_max_hp = self.calculate_entity_stat(sname, StatType::MaxHpPercent, false, None);
        if new_max_hp > pre_max_hp + 1e-6 {
            if let Some(e) = self.get_entity_mut(sname) {
                if pre_max_hp > 0.0 {
                    e.current_hp = (e.current_hp * (new_max_hp / pre_max_hp)).min(new_max_hp);
                } else {
                    e.current_hp = new_max_hp;
                }
            }
        }

        // Pass 1: AbilityList OnAdd (skipping Camera/BGM/MuteHitFly/StanceBreak_Action)
        let mut has_stance_break_action = false;
        let mut triggered: FxHashSet<String> = FxHashSet::default();
        for ab_name in &bp.ability_list {
            if ab_name.contains("StanceBreak_Action") {
                has_stance_break_action = true;
            }
            if ab_name.is_empty()
                || ab_name.ends_with("_Camera")
                || ab_name.contains("_Camera_")
                || ab_name.contains("BGM")
                || ab_name.contains("MuteHitFly")
                || ab_name.contains("StanceBreak_Action")
            {
                continue;
            }
            if self.bundle.abilities.contains_key(ab_name) {
                let mut sub = ExecutionContext::new(sname, ab_name);
                sub.ability_target_ids = vec![sname.to_string()];
                sub.modifier_owner_id = Some(sname.to_string());
                self.execute_ability(ab_name, sub, "OnAdd")?;
            }
        }

        // Pass 2: PassiveSkillInitiate & Passive SkillList EntryAbility OnStart
        for ab_name in &bp.ability_list {
            if ab_name.contains("PassiveSkillInitiate")
                && !triggered.contains(ab_name)
                && self.bundle.abilities.contains_key(ab_name)
            {
                triggered.insert(ab_name.clone());
                let mut sub = ExecutionContext::new(sname, ab_name);
                sub.ability_target_ids = vec![sname.to_string()];
                sub.modifier_owner_id = Some(sname.to_string());
                self.execute_ability(ab_name, sub, "OnStart")?;
            }
        }
        for ab_name in &bp.passive_start_abilities {
            if ab_name.contains("StanceBreak_Action") {
                has_stance_break_action = true;
                continue;
            }
            if ab_name.is_empty()
                || ab_name.contains("BGM")
                || ab_name.contains("MuteHitFly")
                || triggered.contains(ab_name)
            {
                continue;
            }
            if self.bundle.abilities.contains_key(ab_name) {
                triggered.insert(ab_name.clone());
                let mut sub = ExecutionContext::new(sname, ab_name);
                sub.ability_target_ids = vec![sname.to_string()];
                sub.modifier_owner_id = Some(sname.to_string());
                self.execute_ability(ab_name, sub, "OnStart")?;
            }
        }
        if has_stance_break_action
            && self
                .bundle
                .abilities
                .contains_key("Monster_Common_PassiveSkill_StanceBreak_Action")
        {
            let mut st_ctx = ExecutionContext::new(
                sname,
                "Monster_Common_PassiveSkill_StanceBreak_Action",
            );
            st_ctx.ability_target_ids = vec![sname.to_string()];
            st_ctx.modifier_owner_id = Some(sname.to_string());
            self.add_modifier_with_lifecycle(
                sname,
                "Local_ListenRedStance",
                "",
                None,
                None,
                None,
                false,
                None,
                false,
                FxHashMap::default(),
                FxHashMap::default(),
                &st_ctx,
            )?;
        }
        Ok(())
    }

    pub(crate) fn exec_create_battle_event(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let event_id = self
            .eval_dynamic_value(map.get("EventID"), ctx, 0.0)
            .round_ties_even() as i32;
        if event_id <= 0 {
            return Ok(());
        }
        let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                init_dyn.insert(dh, self.eval_dynamic_value(Some(dv), ctx, 0.0));
            }
        }

        let be_name = format!("BattleEvent_{event_id}");
        let Some(bp) = self.battle_event_blueprints.get(&event_id).cloned() else {
            self.active_battle_event_ids.insert(event_id);
            return Ok(());
        };

        let robin_spd = init_dyn
            .get(&dotnet_hash("BattleEvent_RobinS_00_BaseSpeed"))
            .copied()
            .unwrap_or(0.0);
        let dv_be_spd = init_dyn
            .get(&dotnet_hash("DV_BE_BaseSpeed"))
            .copied()
            .unwrap_or(0.0);
        let top_spd = self.eval_dynamic_value(map.get("OverrideSpeed"), ctx, 0.0);
        let init_ov_spd = if top_spd > 0.0 { top_spd } else { 0.0 };
        let spd = if top_spd > 0.0 {
            top_spd
        } else if robin_spd > 0.0 {
            robin_spd
        } else if dv_be_spd > 0.0 {
            dv_be_spd
        } else {
            bp.base_speed
        }
        .max(1.0);

        let team_str = map
            .get("Team")
            .and_then(Value::as_str)
            .unwrap_or(&bp.team);
        let is_enemy_team = team_str == "TeamDark";
        let prop_from = if map.contains_key("PropertyFromTarget") {
            resolve_target_type(self, map.get("PropertyFromTarget"), ctx)
        } else {
            Vec::new()
        };
        let eff_level = if prop_from.as_slice() == ["__LEVEL__"] {
            0
        } else {
            bp.level
        };
        let specified_caster = if map.contains_key("SpecifyCaster") {
            self.sync_views_fast();
            resolve_target_type(self, map.get("SpecifyCaster"), ctx)
                .into_iter()
                .next()
                .unwrap_or_else(|| ctx.caster_id.clone())
        } else {
            ctx.caster_id.clone()
        };
        let is_dummy = bp.event_sub_type == "DummyCharacter";
        let init_dist = if bp.have_action_delay { 10000.0 } else { 1e12 };

        if let Some(ent) = self.get_entity_mut(&be_name) {
            ent.level = eff_level;
            ent.is_enemy = is_enemy_team;
            ent.base_speed = spd;
            ent.initial_override_base_speed = init_ov_spd;
            ent.base_atk = bp.base_atk;
            ent.base_max_hp = bp.max_hp;
            ent.current_hp = bp.max_hp;
            ent.max_energy = bp.max_sp;
            ent.element = bp.element.clone();
            ent.have_action_delay = bp.have_action_delay;
            ent.distance_remaining = init_dist;
            ent.master_name = Some(specified_caster.clone());
            ent.is_battle_event = true;
            ent.is_countdown = true;
            ent.battle_event_sub_type = bp.event_sub_type.clone();
            ent.is_dummy = is_dummy;
            ent.removed_from_battle = false;
            self.views_meta_epoch = self.views_meta_epoch.wrapping_add(1);
        } else {
            let eid = EntityId(self.next_summon_eid);
            self.next_summon_eid += 1;
            let mut ent = Entity::new(eid, be_name.clone(), spd, bp.max_hp, is_enemy_team);
            ent.avatar_id = event_id as u32;
            ent.level = eff_level;
            ent.initial_override_base_speed = init_ov_spd;
            ent.base_atk = bp.base_atk;
            ent.base_crit_rate = 0.0;
            ent.base_crit_dmg = 0.5;
            ent.max_energy = bp.max_sp;
            ent.element = bp.element.clone();
            ent.have_action_delay = bp.have_action_delay;
            ent.distance_remaining = init_dist;
            ent.master_name = Some(specified_caster.clone());
            ent.is_battle_event = true;
            ent.is_countdown = true;
            ent.battle_event_sub_type = bp.event_sub_type.clone();
            ent.is_dummy = is_dummy;
            self.next_spawn_seq += 1;
            ent.spawn_seq = self.next_spawn_seq;
            self.entities.push(ent);
            self.views_meta_epoch = self.views_meta_epoch.wrapping_add(1);
        }

        for (&dk, &dv) in &bp.initial_dynamics {
            self.entity_dynamics.insert((be_name.clone(), dk), dv);
        }
        for (&dk, &dv) in &init_dyn {
            self.entity_dynamics.insert((be_name.clone(), dk), dv);
        }
        self.active_battle_event_ids.insert(event_id);
        if !bp.skills.is_empty() {
            self.battle_event_skills
                .insert(be_name.clone(), bp.skills.clone());
            self.battle_event_default_skill
                .insert(be_name.clone(), bp.default_skill_key.clone());
        }
        if !bp.elation_skills.is_empty() {
            self.entity_elation_skills
                .insert(be_name.clone(), bp.elation_skills.clone());
        }
        if !bp.skill_list.is_empty() {
            self.entity_skill_lists
                .insert(be_name.clone(), bp.skill_list.clone());
        }
        if !bp.skill_tags.is_empty() {
            if let Some(ent) = self.get_entity_mut(&be_name) {
                for (sk_k, tags) in &bp.skill_tags {
                    let entry = ent.skill_tags.entry(sk_k.clone()).or_default();
                    for &tg in tags {
                        if !entry.contains(&tg) {
                            entry.push(tg);
                        }
                    }
                }
            }
        }
        self.named_targets_map
            .insert("BattleEventCaster".to_string(), vec![ctx.caster_id.clone()]);
        let be_list = self
            .named_targets_map
            .entry("BattleEventEntityList".to_string())
            .or_default();
        if !be_list.contains(&be_name) {
            be_list.push(be_name.clone());
        }
        self.sync_views();

        let mut triggered: FxHashSet<String> = FxHashSet::default();
        for ab_name in bp.passive_start_abilities.iter().chain(bp.ability_list.iter()) {
            if ab_name.is_empty()
                || !triggered.insert(ab_name.clone())
                || !self.bundle.abilities.contains_key(ab_name)
            {
                continue;
            }
            let mut sub = ExecutionContext::new(&be_name, ab_name);
            sub.ability_target_ids = vec![be_name.clone()];
            sub.modifier_owner_id = Some(be_name.clone());
            self.execute_ability(ab_name, sub, "OnStart")?;
        }
        if let Some(Value::Array(on_create)) = map.get("OnBattleEventCreate") {
            if !on_create.is_empty() {
                let mut create_ctx = ctx.clone_with_param(Some(be_name.clone()));
                self.execute_tasks(on_create, &mut create_ctx)?;
            }
        }
        let mut listen_ctx = ExecutionContext::new(&ctx.caster_id, "");
        listen_ctx.param_entity_id = Some(be_name);
        self.dispatch_event("OnListenBattleEventCreate", None, &mut listen_ctx)?;
        self.sync_views();
        Ok(())
    }

    pub(crate) fn exec_change_battle_event_owner(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views();
        let be_targets = resolve_target_type(self, map.get("BattleEvent"), ctx);
        if be_targets.is_empty() {
            return Ok(());
        }
        let Some(new_owner) = resolve_target_type(self, map.get("Owner"), ctx)
            .into_iter()
            .next()
        else {
            return Ok(());
        };
        let mut dyn_updates: Vec<(i32, f64)> = Vec::new();
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                dyn_updates.push((dh, self.eval_dynamic_value(Some(dv), ctx, 0.0)));
            }
        }
        for be_id in be_targets {
            if let Some(ent) = self.get_entity_mut(&be_id) {
                ent.master_name = Some(new_owner.clone());
                self.views_meta_epoch = self.views_meta_epoch.wrapping_add(1);
            } else {
                continue;
            }
            for &(dh, dv) in &dyn_updates {
                self.entity_dynamics.insert((be_id.clone(), dh), dv);
            }
            self.sync_views();
            let mut ev_ctx = ExecutionContext::new(&be_id, &ctx.ability_name);
            ev_ctx.modifier_owner_id = Some(be_id.clone());
            ev_ctx.param_entity_id = Some(new_owner.clone());
            self.dispatch_event("OnOwnerChanged", Some(&be_id), &mut ev_ctx)?;
        }
        self.sync_views();
        Ok(())
    }

    pub(crate) fn exec_create_servant(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let sv_id = self
            .eval_dynamic_value(map.get("ServantID"), ctx, 0.0)
            .round_ties_even() as i32;
        if sv_id <= 0 {
            return Ok(());
        }
        let already_alive = self.entities.iter().any(|e| {
            e.is_memosprite
                && e.master_name.as_deref() == Some(ctx.caster_id.as_str())
                && e.current_hp > 0.0
        });
        if already_alive {
            return Ok(());
        }
        let Some(bp) = self.servant_blueprints.get(&sv_id).cloned() else {
            return Ok(());
        };
        let Some(master) = self.get_entity(&ctx.caster_id).cloned() else {
            return Ok(());
        };

        let master_white_hp = if master.base_white_hp > 0.0 {
            master.base_white_hp
        } else {
            master.base_max_hp
        };
        let sv_max_hp = master.base_max_hp * bp.hp_inherit + bp.hp_base;
        let sv_white_hp = master_white_hp * bp.hp_inherit;
        let sv_speed = master.base_speed * bp.speed_inherit + bp.speed_base;
        let sv_white_speed = master.base_white_speed * bp.speed_inherit + bp.speed_base;
        let eff_speed = if sv_speed > 0.0 { sv_speed.max(1.0) } else { 1.0 };
        let init_dist = if sv_speed <= 0.0 { 1e12 } else { 10000.0 };

        if let Some(pos) = self.entities.iter().position(|e| e.name == bp.name) {
            let was_dead = self.entities[pos].current_hp <= 0.0;
            let mut ent = if was_dead {
                self.entities.remove(pos)
            } else {
                std::mem::replace(&mut self.entities[pos], Entity::new(EntityId(0), String::new(), 1.0, 1.0, false))
            };
            ent.avatar_id = sv_id as u32;
            ent.level = master.level;
            ent.element = master.element.clone();
            ent.path = master.path.clone();
            ent.avatar_base_type = if master.path.is_empty() {
                "Remembrance".to_string()
            } else {
                master.path.clone()
            };
            ent.eidolon = master.eidolon;
            ent.is_enemy = false;
            ent.is_memosprite = true;
            ent.is_player_controlled = bp.is_player_controlled;
            ent.master_name = Some(ctx.caster_id.clone());
            ent.have_action_delay = sv_speed > 0.0;
            ent.base_speed = eff_speed;
            ent.base_white_speed = sv_white_speed;
            ent.base_max_hp = sv_max_hp;
            ent.base_white_hp = sv_white_hp;
            ent.current_hp = sv_max_hp;
            ent.shield = 0.0;
            ent.max_energy = 0.0;
            ent.energy = 0.0;
            ent.distance_remaining = init_dist;
            ent.base_atk = master.base_atk;
            ent.base_white_atk = master.base_white_atk;
            ent.base_def = master.base_def;
            ent.base_white_def = master.base_white_def;
            ent.base_crit_rate = master.base_crit_rate;
            ent.base_crit_dmg = master.base_crit_dmg;
            ent.base_outgoing_healing = master.base_outgoing_healing;
            ent.base_effect_res = master.base_effect_res;
            ent.base_effect_hit_rate = master.base_effect_hit_rate;
            ent.base_break_effect = master.base_break_effect;
            ent.base_err = master.base_err;
            ent.base_dmg_boost = master.base_dmg_boost;
            ent.base_elem_dmg_boost = master.base_elem_dmg_boost;
            ent.base_elation = master.base_elation;
            ent.base_aggro = master.base_aggro;
            ent.in_deathrattle_limbo = false;
            ent.deathrattle_stripped = false;
            ent.vm_limbo_pending = false;
            ent.is_unselectable = false;
            ent.unselectable_by_teams.clear();
            ent.static_unselectable = false;
            ent.static_unselectable_by_teams.clear();
            ent.locked_hp_thresholds.clear();
            if was_dead {
                self.next_spawn_seq += 1;
                ent.spawn_seq = self.next_spawn_seq;
                self.entities.push(ent);
            } else {
                self.entities[pos] = ent;
            }
            self.mark_views_dirty();
        } else {
            let eid = EntityId(self.next_summon_eid);
            self.next_summon_eid += 1;
            let mut ent = Entity::new(eid, bp.name.clone(), eff_speed, sv_max_hp, false);
            ent.avatar_id = sv_id as u32;
            ent.level = master.level;
            ent.element = master.element.clone();
            ent.path = master.path.clone();
            ent.avatar_base_type = if master.path.is_empty() {
                "Remembrance".to_string()
            } else {
                master.path.clone()
            };
            ent.eidolon = master.eidolon;
            ent.is_memosprite = true;
            ent.is_player_controlled = bp.is_player_controlled;
            ent.master_name = Some(ctx.caster_id.clone());
            ent.have_action_delay = sv_speed > 0.0;
            ent.base_white_speed = sv_white_speed;
            ent.base_white_hp = sv_white_hp;
            ent.max_energy = 0.0;
            ent.energy = 0.0;
            ent.distance_remaining = init_dist;
            ent.base_atk = master.base_atk;
            ent.base_white_atk = master.base_white_atk;
            ent.base_def = master.base_def;
            ent.base_white_def = master.base_white_def;
            ent.base_crit_rate = master.base_crit_rate;
            ent.base_crit_dmg = master.base_crit_dmg;
            ent.base_outgoing_healing = master.base_outgoing_healing;
            ent.base_effect_res = master.base_effect_res;
            ent.base_effect_hit_rate = master.base_effect_hit_rate;
            ent.base_break_effect = master.base_break_effect;
            ent.base_err = master.base_err;
            ent.base_dmg_boost = master.base_dmg_boost;
            ent.base_elem_dmg_boost = master.base_elem_dmg_boost;
            ent.base_elation = master.base_elation;
            ent.base_aggro = master.base_aggro;
            self.next_spawn_seq += 1;
            ent.spawn_seq = self.next_spawn_seq;
            self.entities.push(ent);
        }

        for (&dk, &dv) in &bp.initial_dynamics {
            self.entity_dynamics.insert((bp.name.clone(), dk), dv);
        }
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                let val = self.eval_dynamic_value(Some(dv), ctx, 0.0);
                self.entity_dynamics.insert((bp.name.clone(), dh), val);
            }
        }
        self.control_skill_mapping
            .retain(|(oid, _), _| oid != &bp.name);
        self.turn_control_skill_snapshot.remove(&bp.name);
        if let Some(e) = self.get_entity_mut(&bp.name) {
            e.hp_explicitly_set = false;
            e.in_servant_init = true;
        }
        self.sync_views();

        let mut triggered: FxHashSet<String> = FxHashSet::default();
        for ab_name in bp
            .ability_list
            .iter()
            .filter(|a| a.contains("PassiveSkill"))
            .chain(bp.passive_start_abilities.iter())
        {
            if ab_name.is_empty()
                || !triggered.insert(ab_name.clone())
                || !self.bundle.abilities.contains_key(ab_name)
            {
                continue;
            }
            let mut sub = ExecutionContext::new(&bp.name, ab_name);
            sub.ability_target_ids = vec![bp.name.clone()];
            sub.modifier_owner_id = Some(bp.name.clone());
            self.execute_ability(ab_name, sub, "OnStart")?;
        }
        if let Some(e) = self.get_entity_mut(&bp.name) {
            e.in_servant_init = false;
            if sv_speed <= 0.0 {
                e.distance_remaining = 1e12;
            }
        }
        self.sync_views();

        let mut listen_ctx = ExecutionContext::new(&bp.name, "");
        listen_ctx.param_entity_id = Some(bp.name.clone());
        self.dispatch_param_flag_callback("CallBackBefore_OnListenCharacterCreate", &listen_ctx)?;
        self.dispatch_event("OnListenCharacterCreate", None, &mut listen_ctx)?;
        self.attach_halos_to_new_entity(&bp.name)?;

        let full_hp = self.calculate_entity_stat(&bp.name, StatType::MaxHpPercent, false, None);
        if full_hp > 0.0 {
            if let Some(e) = self.get_entity_mut(&bp.name) {
                if !e.hp_explicitly_set {
                    e.current_hp = full_hp;
                } else if e.current_hp > full_hp {
                    e.current_hp = full_hp;
                }
            }
        }
        self.newly_summoned_servants
            .push((bp.name.clone(), bp.clone()));
        self.sync_views();

        if let Some(Value::Array(on_create)) = map.get("OnServantCreate") {
            if !on_create.is_empty() {
                let mut create_ctx = ctx.clone_with_param(Some(bp.name.clone()));
                self.execute_tasks(on_create, &mut create_ctx)?;
            }
        }
        self.sync_views();
        Ok(())
    }

    pub(crate) fn exec_attach_avatar_change(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let src_id = ctx
            .modifier_owner_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(ctx.caster_id.as_str())
            .to_string();
        let Some(source) = self.get_entity(&src_id).cloned() else {
            return Ok(());
        };
        if source.avatar_change_target_id.is_some() {
            return Ok(());
        }
        let new_avatar_id = self
            .eval_dynamic_value(map.get("NewAvatarID"), ctx, 0.0)
            .round() as i32;
        if new_avatar_id <= 0 {
            return Ok(());
        }
        let new_name = format!("UID_{new_avatar_id}");
        self.entities.retain(|e| e.name != new_name);

        let eid = EntityId(self.next_summon_eid);
        self.next_summon_eid += 1;
        let mut new_ent = Entity::new(
            eid,
            new_name.clone(),
            source.base_speed,
            source.base_max_hp,
            false,
        );
        new_ent.avatar_id = new_avatar_id as u32;
        new_ent.level = source.level;
        new_ent.path = source.path.clone();
        new_ent.base_white_hp = source.base_white_hp;
        new_ent.base_atk = source.base_atk;
        new_ent.base_white_atk = source.base_white_atk;
        new_ent.base_def = source.base_def;
        new_ent.base_white_def = source.base_white_def;
        new_ent.base_white_speed = source.base_white_speed;
        new_ent.base_crit_rate = source.base_crit_rate;
        new_ent.base_crit_dmg = source.base_crit_dmg;
        new_ent.base_err = source.base_err;
        new_ent.max_energy = source.max_energy;
        new_ent.is_avatar_change_target = true;
        new_ent.avatar_change_source_id = Some(source.name.clone());
        new_ent.avatar_change_group = str_val(map.get("ConfigGroupName"));
        new_ent.policy = "A".to_string();
        self.next_spawn_seq += 1;
        new_ent.spawn_seq = self.next_spawn_seq;

        if let Some(src_mut) = self.get_entity_mut(&source.name) {
            src_mut.avatar_change_target_id = Some(new_name.clone());
            src_mut.saved_unselectable_before_avatar_change = Some(src_mut.is_unselectable);
            src_mut.saved_distance_before_avatar_change = Some(src_mut.distance_remaining);
            src_mut.is_unselectable = true;
            src_mut.distance_remaining = 1e12;
        }
        self.entities.push(new_ent);
        self.sync_views();

        // Copy non-debuff, non-self-cast, non-halo HP modifiers from source to new_name
        let copy_candidates: Vec<(String, String, String, Option<f64>, FxHashMap<i32, f64>)> = self
            .modifier_engine
            .get_owner_modifier_uids(&source.name, None)
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed
                    || m.properties.is_empty()
                    || m.caster_id == source.name
                    || m.status_type == "Debuff"
                    || m.halo_parent_uid.is_some()
                    || !(m.properties.contains_key("HPAddedRatio")
                        || m.properties.contains_key("HPDelta"))
                {
                    return None;
                }
                let cfg_ok = self
                    .bundle
                    .lookup_modifier(&m.name, &m.ability_name)
                    .map(|mc| {
                        mc.callbacks_by_event.keys().all(|ev| {
                            matches!(ev.as_str(), "OnCreate" | "OnStack" | "OnDestroy")
                        })
                    })
                    .unwrap_or(true);
                if !cfg_ok {
                    return None;
                }
                Some((
                    m.name.clone(),
                    m.caster_id.clone(),
                    m.ability_name.clone(),
                    m.life_time,
                    m.dynamic_values.clone(),
                ))
            })
            .collect();
        for (mname, mcaster, mab, mlt, mdyn) in copy_candidates {
            let copy_ctx = ExecutionContext::new(mcaster, mab);
            let _ = self.add_modifier_with_lifecycle(
                &new_name,
                &mname,
                &mname,
                mlt,
                Some(1),
                None,
                false,
                None,
                false,
                mdyn,
                FxHashMap::default(),
                &copy_ctx,
            );
        }
        let max_hp1 = self.calculate_entity_stat(&new_name, StatType::MaxHpPercent, false, None);
        if max_hp1 > 0.0 {
            if let Some(e) = self.get_entity_mut(&new_name) {
                e.current_hp = max_hp1;
            }
        }

        let bp_opt = self.avatar_change_blueprints.get(&new_avatar_id).cloned();
        if let Some(ref bp) = bp_opt {
            for (&dh, &dv) in &bp.initial_dynamics {
                self.entity_dynamics.insert((new_name.clone(), dh), dv);
            }
        }

        self.sync_views();
        let mut create_listen_ctx = ExecutionContext::new(&new_name, "");
        create_listen_ctx.param_entity_id = Some(new_name.clone());
        self.dispatch_param_flag_callback(
            "CallBackBefore_OnListenCharacterCreate",
            &create_listen_ctx,
        )?;
        self.dispatch_event("OnListenCharacterCreate", None, &mut create_listen_ctx)?;
        self.attach_halos_to_new_entity(&new_name)?;
        let mut btype_ctx = ExecutionContext::new(&new_name, "");
        btype_ctx.param_entity_id = Some(new_name.clone());
        self.dispatch_event("OnListenAvatarBaseTypeChange", None, &mut btype_ctx)?;
        let max_hp2 = self.calculate_entity_stat(&new_name, StatType::MaxHpPercent, false, None);
        if max_hp2 > 0.0 {
            if let Some(e) = self.get_entity_mut(&new_name) {
                e.current_hp = max_hp2;
            }
        }
        self.sync_views();

        if let Some(Value::Array(on_create)) = map.get("OnNewAvatarCreate") {
            if !on_create.is_empty() {
                let mut create_ctx = ctx.clone_with_param(Some(new_name.clone()));
                self.execute_tasks(on_create, &mut create_ctx)?;
            }
        }

        if let Some(ref bp) = bp_opt {
            if !bp.passive_ability.is_empty() && self.bundle.abilities.contains_key(&bp.passive_ability) {
                let mut sub = ExecutionContext::new(&new_name, &bp.passive_ability);
                sub.ability_target_ids = vec![new_name.clone()];
                sub.modifier_owner_id = Some(new_name.clone());
                self.execute_ability(&bp.passive_ability, sub, "OnStart")?;
            }
        }
        self.sync_views();
        Ok(())
    }

    pub(crate) fn exec_detach_avatar_change(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views();
        let targets = resolve_target_type(self, map.get("NewAvatar"), ctx);
        for tid in targets {
            let (already_detaching, src_id) = match self.get_entity(&tid) {
                Some(e) => (e.detaching_avatar_change, e.avatar_change_source_id.clone()),
                None => continue,
            };
            if already_detaching {
                continue;
            }
            if let Some(e) = self.get_entity_mut(&tid) {
                e.detaching_avatar_change = true;
            }
            if let Some(ref sid) = src_id {
                if let Some(source) = self.get_entity_mut(sid) {
                    source.avatar_change_target_id = None;
                    source.is_unselectable = source
                        .saved_unselectable_before_avatar_change
                        .unwrap_or(false);
                    if let Some(sd) = source.saved_distance_before_avatar_change {
                        source.distance_remaining = sd;
                    }
                }
                let sheep_uids: Vec<u64> = self
                    .modifier_engine
                    .get_owner_modifier_uids(sid, None)
                    .into_iter()
                    .filter(|&uid| {
                        self.modifier_engine
                            .get_modifier(uid)
                            .is_some_and(|m| m.name.contains("SheepStatus"))
                    })
                    .collect();
                for uid in sheep_uids {
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
            if let Some(e) = self.get_entity_mut(&tid) {
                e.current_hp = 0.0;
                e.distance_remaining = 1e12;
            }
            self.entities.retain(|e| e.name != tid);
            self.sync_views();
            self.modifier_engine.destroy_all_for_entity(&self.bundle, &tid);
            let mut die_ctx = ExecutionContext::new(&tid, "");
            die_ctx.param_entity_id = Some(tid.clone());
            self.dispatch_event("OnListenCharacterDie", None, &mut die_ctx)?;
            self.sync_views();
        }
        Ok(())
    }


    pub(crate) fn exec_arm_set_monster_phase(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let mode = map
            .get("SetMode")
            .or_else(|| map.get("Mode"))
            .and_then(Value::as_str)
            .unwrap_or("Set");
        let val_spec = map
            .get("PhaseValue")
            .or_else(|| map.get("PhaseNum"))
            .or_else(|| map.get("Value"));
        let val = if val_spec.is_some() {
            Some(self.eval_dynamic_value(val_spec, ctx, 1.0).round() as i32)
        } else if mode == "Set" {
            Some(1)
        } else {
            None
        };
        let mut targets = if let Some(tt_spec) = map.get("TargetType") {
            resolve_target_type(self, Some(tt_spec), ctx)
        } else {
            vec![ctx.caster_id.clone()]
        };
        if targets.is_empty() {
            targets.push(ctx.caster_id.clone());
        }
        for tid in targets {
            let Some((old_phase, max_phase, old_hp, was_broken_before, was_limbo_before)) = self
                .get_entity(&tid)
                .map(|e| {
                    (
                        e.monster_phase.max(1),
                        e.max_phase.max(e.phase_max_hps.len() as i32).max(1),
                        e.current_hp,
                        e.is_broken,
                        e.vm_limbo_pending,
                    )
                })
            else {
                continue;
            };
            let new_phase = if mode == "Set" {
                val.unwrap_or(1).max(1)
            } else {
                (old_phase + 1).clamp(1, max_phase)
            };
            if new_phase == old_phase {
                continue;
            }

            let mut new_hp = old_hp;
            let mut now_broken = was_broken_before;
            if let Some(e) = self.get_entity_mut(&tid) {
                e.monster_phase = new_phase;
                e.hp_lock_ratio = 0.0;
                e.locked_hp_thresholds.remove("__lock_hp_stage__");
                e.vm_limbo_pending = false;
                let idx = (new_phase - 1) as usize;
                if new_phase >= 1 && idx < e.phase_max_hps.len() {
                    let ph_hp = e.phase_max_hps[idx];
                    e.base_max_hp = ph_hp;
                    e.current_hp = ph_hp;
                    new_hp = ph_hp;
                    if idx < e.phase_max_toughnesses.len() {
                        let new_t = e.phase_max_toughnesses[idx];
                        if new_t > 0.0 {
                            let old_t = e.max_toughness;
                            e.max_toughness = new_t;
                            if old_t > 0.0
                                && e.max_red_stance > 0.0
                                && (new_t - old_t).abs() > 1e-6
                            {
                                e.max_red_stance *= new_t / old_t;
                            }
                        }
                    }
                    let was_broken_stance = e.is_broken || e.current_toughness <= 0.0;
                    e.is_broken = false;
                    e.current_toughness = e.max_toughness;
                    e.current_stance_count = e.max_stance_count.max(1);
                    if e.max_red_stance > 0.0 {
                        e.current_red_stance = e.max_red_stance;
                    }
                    if new_phase >= 2 && was_broken_stance {
                        if e.phase_saved_toughness_dmg_reduction.is_none() {
                            e.phase_saved_toughness_dmg_reduction =
                                Some(e.toughness_dmg_reduction);
                        }
                        e.toughness_dmg_reduction = 0.0;
                    }
                } else {
                    e.current_hp = e.base_max_hp;
                    new_hp = e.current_hp;
                    e.is_broken = false;
                    e.current_toughness = e.max_toughness;
                    e.current_stance_count = e.max_stance_count.max(1);
                }
                now_broken = e.is_broken;
            }
            self.sync_views_fast();
            if was_broken_before && !now_broken {
                if was_limbo_before {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.current_hp = old_hp;
                        e.vm_limbo_pending = true;
                    }
                    self.sync_views_fast();
                }
                let mut br_ctx = ExecutionContext::new(tid.clone(), "");
                br_ctx.param_entity_id = Some(tid.clone());
                let br_res = self
                    .dispatch_event("OnEndBreak", Some(&tid), &mut br_ctx)
                    .and_then(|_| self.dispatch_event("OnListenEndBreak", None, &mut br_ctx));
                if was_limbo_before {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.current_hp = new_hp;
                        e.vm_limbo_pending = false;
                    }
                    self.sync_views_fast();
                }
                br_res?;
            }
            self.sync_hp_shared_subtargets(&tid);
            if new_hp > old_hp + 1e-6 {
                let delta_hp = new_hp - old_hp;
                let mut hp_ctx = ExecutionContext::new(tid.clone(), "");
                hp_ctx.param_entity_id = Some(tid.clone());
                hp_ctx.change_value = delta_hp;
                self.dispatch_event("OnHPChange", Some(&tid), &mut hp_ctx)?;
                self.dispatch_event("OnListenHPChange", None, &mut hp_ctx)?;
            }
            if was_limbo_before {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.current_hp = old_hp;
                    e.vm_limbo_pending = true;
                }
                self.sync_views_fast();
            }
            let mut ph_ctx = ExecutionContext::new(tid.clone(), "");
            ph_ctx.param_entity_id = Some(tid.clone());
            let ph_res = self
                .dispatch_event("OnMonsterPhaseChanged", Some(&tid), &mut ph_ctx)
                .and_then(|_| self.dispatch_event("OnListenMonsterPhaseChanged", None, &mut ph_ctx));
            if was_limbo_before {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.current_hp = new_hp;
                    e.vm_limbo_pending = false;
                }
                self.sync_views_fast();
            }
            ph_res?;
            self.recompute_dirty_hp_ratio(&tid)?;
        }
        Ok(())
    }

    pub(crate) fn exec_arm_destroy_battle_character(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let uniq = map
            .get("CharacterUniqueName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let targets: Vec<String> = if !uniq.is_empty() {
            let mut t = self
                .named_targets_map
                .get(&uniq)
                .cloned()
                .unwrap_or_default();
            if t.is_empty() && self.get_entity(&uniq).is_some() {
                t.push(uniq.clone());
            }
            t
        } else if let Some(tt_spec) = map.get("TargetType") {
            resolve_target_type(self, Some(tt_spec), ctx)
        } else {
            Vec::new()
        };
        for tid in targets {
            let mut should_remove = false;
            if let Some(ent) = self.get_entity_mut(&tid) {
                ent.current_hp = 0.0;
                should_remove = (ent.is_battle_event || ent.is_countdown)
                    && self.current_turn_entity.as_deref() != Some(tid.as_str());
            }
            self.destroy_all_modifiers_with_lifecycle(&tid)?;
            self.ready_queue.retain(|x| x != &tid);
            self.natural_due_names.remove(&tid);
            if should_remove {
                self.entities.retain(|e| e.name != tid);
                self.mark_entities_dirty();
            }
            let keys: Vec<String> = self.named_targets_map.keys().cloned().collect();
            for k in keys {
                if let Some(v) = self.named_targets_map.get_mut(&k) {
                    v.retain(|x| x != &tid);
                    if v.is_empty() {
                        self.named_targets_map.remove(&k);
                    }
                }
            }
        }
        if !uniq.is_empty() {
            self.named_targets_map.remove(&uniq);
        }
        Ok(())
    }

    pub(crate) fn exec_arm_change_character_row_data(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = if map.get("TargetType").is_some_and(|v| !v.is_null()) {
            resolve_target_type(self, map.get("TargetType"), ctx)
        } else {
            let fallback = ctx
                .modifier_owner_id
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ctx.caster_id.clone());
            vec![fallback]
        };
        let sp_need_set = map
            .get("SPNeedSet")
            .filter(|v| !v.is_null())
            .map(|v| self.eval_dynamic_value(Some(v), ctx, 0.0));
        let mut skill_overrides: Vec<(String, Option<f64>, Vec<(usize, f64)>)> = Vec::new();
        if let Some(Value::Array(skills)) = map.get("Skills") {
            for sk in skills {
                let Some(skm) = sk.as_object() else {
                    continue;
                };
                let tkey = skm
                    .get("TriggerKey")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if tkey.is_empty() {
                    continue;
                }
                let sk_sp = skm
                    .get("SPNeedSet")
                    .filter(|v| !v.is_null())
                    .map(|v| self.eval_dynamic_value(Some(v), ctx, 0.0));
                let mut pmap: Vec<(usize, f64)> = Vec::new();
                if let Some(Value::Object(raw_plist)) = skm.get("ParamList") {
                    for (raw_k, raw_v) in raw_plist {
                        let Ok(raw_i) = raw_k.parse::<i64>() else {
                            continue;
                        };
                        let zero_idx = if raw_i >= 1 { (raw_i - 1) as usize } else { 0 };
                        let val = self.eval_dynamic_value(Some(raw_v), ctx, 0.0);
                        pmap.push((zero_idx, val));
                    }
                }
                skill_overrides.push((tkey, sk_sp, pmap));
            }
        }
        for tid in targets {
            if tid.is_empty() {
                continue;
            }
            if let Some(sp_val) = sp_need_set {
                self.character_row_sp_need_overrides
                    .insert(tid.clone(), sp_val);
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.max_energy = sp_val;
                }
            }
            let servant_names: Vec<String> = self
                .entities
                .iter()
                .filter(|e| e.master_name.as_deref() == Some(tid.as_str()) && e.name != tid)
                .map(|e| e.name.clone())
                .collect();
            for (tkey, sk_sp, pmap) in &skill_overrides {
                if let Some(sk_val) = *sk_sp {
                    self.skill_row_sp_need_overrides
                        .insert((tid.clone(), tkey.clone()), sk_val);
                    self.entity_skill_props
                        .entry((tid.clone(), tkey.clone()))
                        .or_default()
                        .insert("SPNeed".to_string(), sk_val);
                    if tkey == "Skill03" && sp_need_set.is_none() {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.max_energy = sk_val;
                        }
                    }
                }
                if !pmap.is_empty() {
                    let mut sync_targets = vec![tid.clone()];
                    sync_targets.extend(servant_names.iter().cloned());
                    for st in sync_targets {
                        if let Some(bindings) = self
                            .skill_param_dyn_bindings
                            .get(&(st.clone(), tkey.clone()))
                            .cloned()
                        {
                            for (b_idx, h) in bindings {
                                if let Some((_, v)) = pmap.iter().find(|(pi, _)| *pi == b_idx) {
                                    self.set_entity_dynamic_and_notify(&st, h, *v)?;
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_set_versus_bar(
        &mut self,
        _map: &serde_json::Map<String, Value>,
        _ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.versus_bar = crate::vm::world::VersusBarState {
            active: true,
            locked: false,
            light_progress: 50.0,
            dark_progress: 50.0,
            max_value: 100.0,
        };
        Ok(())
    }

    pub(crate) fn exec_arm_lock_versus_bar(
        &mut self,
        map: &serde_json::Map<String, Value>,
        _ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let is_unlock = map
            .get("IsUnlock")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.versus_bar.locked = !is_unlock;
        Ok(())
    }

    pub(crate) fn exec_arm_modify_versus_bar_property(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        if self.versus_bar.locked {
            return Ok(());
        }
        let team = map
            .get("Team")
            .and_then(Value::as_str)
            .unwrap_or("TeamLight");
        let op = map.get("ModifyOp").and_then(Value::as_str).unwrap_or("Add");
        let val = self.eval_dynamic_value(map.get("ModifyValue"), ctx, 0.0);
        let max_v = self.versus_bar.max_value.max(1.0);
        let slot = if team == "TeamDark" {
            &mut self.versus_bar.dark_progress
        } else {
            &mut self.versus_bar.light_progress
        };
        match op {
            "Set" => *slot = val.clamp(0.0, max_v),
            "Sub" => *slot = (*slot - val).clamp(0.0, max_v),
            _ => *slot = (*slot + val).clamp(0.0, max_v),
        }
        Ok(())
    }

    pub(crate) fn exec_arm_change_mechanism_bar_value(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let id = map.get("ID").and_then(Value::as_i64).unwrap_or(0) as i32;
        let delta = self.eval_dynamic_value(map.get("DeltaValue"), ctx, 0.0);
        *self.mechanism_bars.entry(id).or_insert(0.0) += delta;
        Ok(())
    }

    pub(crate) fn exec_arm_character_leave_stage(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let alive_only = map
            .get("AliveOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let mut changed = false;
        for tid in targets {
            if let Some(e) = self.get_entity_mut(&tid) {
                if alive_only && e.current_hp <= 0.0 && !e.is_infinite_hp {
                    continue;
                }
                e.is_departed = true;
                changed = true;
            }
        }
        if changed {
            self.mark_entities_dirty();
            self.sync_views();
        }
        Ok(())
    }

}
