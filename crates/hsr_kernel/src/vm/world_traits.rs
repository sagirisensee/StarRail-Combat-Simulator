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

impl TargetWorld for BattleWorld {
    fn entities(&self) -> &[TargetEntityView] {
        &self.entity_views
    }

    fn current_turn_entity(&self) -> Option<&str> {
        self.current_turn_entity.as_deref()
    }

    fn override_turn_action_entity(&self) -> Option<&str> {
        self.override_turn_action_entity_id.as_deref()
    }

    fn current_turn_skill_targets(&self) -> &[String] {
        &self.current_turn_skill_targets
    }

    fn named_targets(&self, name: &str) -> Option<&[String]> {
        self.named_targets_map.get(name).map(Vec::as_slice)
    }

    fn dynamic_entity_params(&self, owner_id: &str, key: &str) -> Option<&[String]> {
        self.dynamic_entity_params
            .get(&(owner_id.to_string(), key.to_string()))
            .map(Vec::as_slice)
    }

    fn modifier_caster_id(&self, mod_uid: u64) -> Option<&str> {
        self.modifier_engine
            .get_modifier(mod_uid)
            .map(|m| m.caster_id.as_str())
    }

    fn eval_dynamic_num(&self, spec: &Value, ctx: &ExecutionContext, default: f64) -> f64 {
        self.eval_dynamic_value(Some(spec), ctx, default)
    }

    fn eval_filter_predicate(&self, pred: &Value, ctx: &ExecutionContext) -> bool {
        eval_predicate(self, Some(pred), ctx).unwrap_or(false)
    }

    fn include_limbo(&self) -> bool {
        self.include_limbo
    }

    fn include_phase_limbo(&self) -> bool {
        self.include_phase_limbo
    }

    fn include_pending_dead_enemies(&self) -> bool {
        self.include_pending_dead_enemies
    }

    fn has_any_modifier(&self, entity_id: &str) -> bool {
        !self
            .modifier_engine
            .owner_modifier_uids_slice(entity_id, None)
            .is_empty()
    }

    fn is_pending_dead_enemy(&self, entity_id: &str) -> bool {
        self.pending_dying_entities
            .iter()
            .any(|(id, _)| id == entity_id)
    }

    fn has_pending_deathrattle_action(&self, entity_id: &str) -> bool {
        self.get_entity(entity_id)
            .is_some_and(|e| e.pending_deathrattle_actions > 0)
    }

    fn resolve_global_target_alias(&self, name: &str) -> Option<&Value> {
        if self.bundle.global_target_aliases.is_empty() {
            return None;
        }
        if !self.bundle.global_alias_shadows_atomic
            && matches!(
                name,
                "Caster"
                    | "ParamEntity"
                    | "ModifierOwnerEntity"
                    | "ParamEntity2"
                    | "AllEnemy"
                    | "AllTeamMember"
                    | "AllLightTeam"
                    | "SkillTarget"
                    | "AbilityTargetEntity"
                    | "AttackTarget"
            )
        {
            return None;
        }
        self.bundle.global_target_aliases.get(name)
    }

    fn relation_group_map(&self, rel: &str) -> Option<&FxHashMap<String, String>> {
        self.relation_groups.get(rel).or_else(|| {
            if rel == "HPShare" {
                Some(&self.hp_shared_groups)
            } else {
                None
            }
        })
    }

    fn modifier_value_for_entity(
        &self,
        entity_id: &str,
        mod_name: &str,
        value_type: &str,
    ) -> f64 {
        let mut total = 0.0;
        let uids = self
            .modifier_engine
            .owner_modifier_uids_slice(entity_id, Some(mod_name));
        for &uid in uids {
            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                total += m.read_value(value_type);
            }
        }
        total
    }

    fn modifier_status_count(&self, entity_id: &str, status_type: &str) -> usize {
        let mut count = 0usize;
        let uids = self
            .modifier_engine
            .owner_modifier_uids_slice(entity_id, None);
        for &uid in uids {
            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                if m.status_type.eq_ignore_ascii_case(status_type) {
                    count += 1;
                }
            }
        }
        count
    }

    fn entity_dynamic_value(&self, entity_id: &str, key_hash: i32) -> f64 {
        self.entity_dynamics
            .get_str(entity_id, key_hash)
            .unwrap_or(0.0)
    }

    fn elation_time_units(&self) -> &[String] {
        &self.elation_time_units
    }

    fn enemy_blast_adjoin(&self, caster_id: &str, primary_id: &str) -> Option<Vec<String>> {
        if self.oracle.enemy_target_plan.is_empty() {
            return None;
        }
        let extract_adjoin = |subs: &[Vec<String>]| -> Option<Vec<String>> {
            let tlist = subs
                .get(self.oracle.current_enemy_sub_idx)
                .or_else(|| subs.first())?;
            let mut out: Vec<String> = Vec::new();
            for t in tlist {
                if t != primary_id && !out.iter().any(|x| x == t) {
                    if self
                        .get_entity(t)
                        .is_some_and(|e| !e.is_enemy && e.current_hp > 0.0)
                    {
                        out.push(t.clone());
                    }
                }
            }
            Some(out)
        };
        if let Some(pidx) = self.oracle.current_enemy_plan_idx {
            if let Some((_, _, subs)) = self.oracle.enemy_target_plan.get(pidx) {
                return extract_adjoin(subs);
            }
        }
        let now_av = self.current_av;
        for (p_av, p_enemy, subs) in &self.oracle.enemy_target_plan {
            if (p_av - now_av).abs() < 1.0 && (p_enemy.is_empty() || p_enemy == caster_id) {
                if let Some(out) = extract_adjoin(subs) {
                    return Some(out);
                }
            }
        }
        None
    }

    fn entity_elation_priority(&self, entity_id: &str) -> i32 {
        self.entity_elation_skills
            .get(entity_id)
            .and_then(|v| v.first())
            .map(|s| s.priority)
            .unwrap_or(9999)
    }

    fn entity_property(&self, entity_id: &str, prop_name: &str) -> f64 {
        self.read_property(entity_id, prop_name)
    }

    fn pick_enemy_retarget(&self, caster_id: &str, candidates: &[String]) -> Option<String> {
        self.pick_enemy_retarget_oracle(caster_id, candidates)
    }
    fn pick_ally_retarget(&self, caster_id: &str, candidates: &[String]) -> Option<String> {
        self.pick_ally_retarget_oracle(caster_id, candidates)
    }
}

impl PredicateWorld for BattleWorld {
    fn get_dynamic_value(&self, entity_id: &str, key_hash: i32, ctx: &ExecutionContext) -> f64 {
        if let Some(td) = &ctx.template_dynamics {
            if let Some(&v) = td.get(&key_hash) {
                return v;
            }
        }
        if let Some(&v) = ctx.local_dynamics.get(&key_hash) {
            return v;
        }
        let mut mod_ability: Option<&str> = None;
        if let Some(uid) = ctx.modifier_uid {
            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                if let Some(bv) = m.resolve_bound_value(key_hash) {
                    return bv;
                }
                if let Some(&v) = m.dynamic_values.get(&key_hash) {
                    return v;
                }
                if !m.ability_name.is_empty() {
                    mod_ability = Some(m.ability_name.as_str());
                }
            }
        }
        let eff_ab = if !ctx.ability_name.is_empty() {
            ctx.ability_name.as_str()
        } else {
            mod_ability.unwrap_or("")
        };
        if !eff_ab.is_empty() {
            if let Some(v) = self.get_equip_dynamic(entity_id, eff_ab, key_hash) {
                return v;
            }
            if let Some(master) = self.get_entity(entity_id).and_then(|e| e.master_name.as_deref()) {
                if let Some(v) = self.get_equip_dynamic(master, eff_ab, key_hash) {
                    return v;
                }
            }
        }
        if let Some(entries) = self.entity_dynamics.get_hash_entries(key_hash) {
            if let Some((_, v)) = entries.iter().find(|(o, _)| o == entity_id) {
                return *v;
            }
            if let Some(master) = self.get_entity(entity_id).and_then(|e| e.master_name.as_deref()) {
                if let Some((_, v)) = entries.iter().find(|(o, _)| o == master) {
                    return *v;
                }
            }
        }
        self.resolve_hash_value(key_hash, ctx)
    }

    fn has_modifier(&self, owner_id: &str, mod_name: &str, caster_filter: Option<&str>) -> bool {
        self.modifier_engine.has_modifier(owner_id, mod_name, caster_filter)
    }

    fn has_behavior_flag(
        &self,
        owner_id: &str,
        flag: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> bool {
        if flag == "Break"
            && caster_filter.is_none()
            && self.get_entity(owner_id).is_some_and(|e| e.is_broken)
        {
            return true;
        }
        self.modifier_engine
            .has_behavior_flag(owner_id, flag, caster_filter)
    }

    fn read_modifier_value(
        &self,
        owner_id: &str,
        mod_name: &str,
        value_type: &str,
        ctx_mod_uid: Option<u64>,
    ) -> Option<f64> {
        if mod_name.is_empty() {
            return ctx_mod_uid
                .and_then(|u| self.modifier_engine.get_modifier(u))
                .map(|m| m.read_value(value_type));
        }
        let uids = self
            .modifier_engine
            .owner_modifier_uids_slice(owner_id, Some(mod_name));
        uids.iter()
            .filter_map(|&u| self.modifier_engine.get_modifier(u))
            .next()
            .map(|m| m.read_value(value_type))
    }

    fn read_modifier_dynamic(&self, mod_uid: u64, key_hash: i32) -> f64 {
        self.modifier_engine
            .get_modifier(mod_uid)
            .and_then(|m| {
                m.resolve_bound_value(key_hash)
                    .or_else(|| m.dynamic_values.get(&key_hash).copied())
            })
            .unwrap_or(0.0)
    }

    fn is_modifier_alive(&self, mod_uid: u64) -> bool {
        self.modifier_engine.get_modifier(mod_uid).is_some()
    }

    fn count_status_by_type(
        &self,
        owner_id: &str,
        status_type: &str,
        caster_filter: Option<&FxHashSet<String>>,
    ) -> usize {
        let uids = self.modifier_engine.owner_modifier_uids_slice(owner_id, None);
        uids.iter()
            .filter(|&&u| {
                self.modifier_engine.get_modifier(u).is_some_and(|m| {
                    m.status_type == status_type
                        && caster_filter.map_or(true, |cf| cf.contains(&m.caster_id))
                })
            })
            .count()
    }

    fn current_sp(&self) -> i32 {
        self.sp.current_sp
    }

    fn current_wave(&self) -> i32 {
        self.current_wave
    }

    fn has_more_waves(&self) -> bool {
        self.pending_wave_count > 0
    }

    fn in_elation_time(&self) -> bool {
        self.in_elation_time
    }

    fn elation_points_for_query(&self, owner_id: &str, query_type: Option<&str>) -> f64 {
        if query_type == Some("KGCEIIJFCKE") {
            return self.elation_points as f64;
        }
        if self.in_elation_time && self.elation_time_override_points > 0.0 {
            return self.elation_time_override_points;
        }
        if !self.in_elation_time && !owner_id.is_empty() && owner_id != "__LEVEL__" {
            let echo_pt = self.entity_property(owner_id, "ElationEchoPoint");
            if echo_pt > 0.0 {
                return echo_pt;
            }
        }
        self.elation_points as f64
    }

    fn is_rank_activated(&self, entity_id: &str, trigger_hash: i32) -> bool {
        if self
            .rank_activated
            .contains(&(entity_id.to_string(), trigger_hash))
        {
            return true;
        }
        if let Some(master) = self
            .get_entity(entity_id)
            .and_then(|e| e.master_name.as_deref())
        {
            return self
                .rank_activated
                .contains(&(master.to_string(), trigger_hash));
        }
        false
    }

    fn is_skill_point_activated(&self, caster_id: &str, point_trigger_key: &str) -> bool {
        if let Some(disabled) = self.disabled_traces.get(caster_id) {
            !disabled.contains(point_trigger_key)
        } else {
            true
        }
    }

    fn is_rank_activated_from_lineup(&self, avatar_id: i32, req_rank: i32) -> bool {
        self.entities.iter().any(|e| {
            !e.is_enemy
                && !e.is_memosprite
                && !e.is_countdown
                && !e.is_battle_event
                && e.avatar_id as i32 == avatar_id
                && (e.eidolon as i32 >= req_rank
                    || self.rank_activated.contains(&(e.name.clone(), req_rank)))
        })
    }

    fn stage_type(&self) -> &str {
        &self.stage_type
    }
    fn stage_id(&self) -> i32 {
        self.stage_id
    }

    fn eval_random_chance(&self, ctx: &ExecutionContext, chance: f64) -> Option<bool> {
        if chance <= 1e-9 {
            return Some(false);
        }
        if chance >= 1.0 - 1e-9 {
            if self.oracle.random_chance_oracle_enabled {
                let caster_uid = self
                    .get_entity(&ctx.caster_id)
                    .map(|e| e.avatar_id as i32)
                    .unwrap_or(0);
                if caster_uid != 0 {
                    let cur_av = self.current_av;
                    let mut oracle = self.oracle.random_chance_oracle.borrow_mut();
                    for entry in oracle.iter_mut() {
                        let (c_av, c_uid, ref mut used) = *entry;
                        if !*used && c_uid == caster_uid && (cur_av - c_av).abs() <= 0.25 {
                            *used = true;
                            break;
                        }
                    }
                }
            }
            return Some(true);
        }
        if !self.pending_chance_hint_mods.is_empty()
            && !self.oracle.random_chance_mod_oracle.borrow().is_empty()
        {
            let caster_uid = self
                .get_entity(&ctx.caster_id)
                .map(|e| e.avatar_id as i32)
                .unwrap_or(0);
            if caster_uid != 0 {
                let cur_av = self.current_av;
                let mut oracle = self.oracle.random_chance_mod_oracle.borrow_mut();
                for entry in oracle.iter_mut() {
                    let (c_av, c_uid, ref mod_name, outcome, ref mut used) = *entry;
                    if !*used
                        && c_uid == caster_uid
                        && (cur_av - c_av).abs() <= 0.25
                        && self.pending_chance_hint_mods.iter().any(|m| m == mod_name)
                    {
                        *used = true;
                        return Some(outcome);
                    }
                }
            }
        }
        let mut rc_res: Option<bool> = None;
        if self.oracle.random_chance_oracle_enabled {
            let caster_uid = self
                .get_entity(&ctx.caster_id)
                .map(|e| e.avatar_id as i32)
                .unwrap_or(0);
            if caster_uid != 0 {
                let cur_av = self.current_av;
                let mut oracle = self.oracle.random_chance_oracle.borrow_mut();
                let mut matched = false;
                for entry in oracle.iter_mut() {
                    let (c_av, c_uid, ref mut used) = *entry;
                    if !*used && c_uid == caster_uid && (cur_av - c_av).abs() <= 0.25 {
                        *used = true;
                        matched = true;
                        break;
                    }
                }
                rc_res = Some(matched);
            }
        }
        if rc_res == Some(true) {
            return Some(true);
        }
        if self.oracle.v2_modifier_oracle_enabled {
            let target_id = ctx
                .param_entity_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| ctx.modifier_owner_id.as_deref().filter(|s| !s.is_empty()))
                .unwrap_or("");
            if !target_id.is_empty() {
                if let Some((ref lh_mods, lh_hash)) = self.pending_layer_bonus_hint {
                    if let Some(res) = self.peek_v2_mod_layer_bonus(&ctx.caster_id, target_id, lh_mods, lh_hash, ctx) {
                        return Some(res);
                    }
                }
                if !self.pending_chance_hint_mods.is_empty() {
                    let tgt_is_enemy = self.get_entity(target_id).map(|e| e.is_enemy);
                    let cst_is_enemy = if !ctx.caster_id.is_empty() {
                        self.get_entity(&ctx.caster_id).map(|e| e.is_enemy)
                    } else {
                        None
                    };
                    let is_cross_or_enemy = tgt_is_enemy == Some(true)
                        || (tgt_is_enemy.is_some() && cst_is_enemy.is_some() && tgt_is_enemy != cst_is_enemy);
                    if is_cross_or_enemy {
                        return Some(self.consume_v2_mod_outcome(
                            &ctx.caster_id,
                            target_id,
                            &self.pending_chance_hint_mods,
                            &ctx.ability_name,
                        ));
                    }
                }
            }
        }
        rc_res
    }

    fn current_skill_name(&self) -> &str {
        &self.current_skill_name
    }

    fn current_skill_actor(&self) -> &str {
        &self.current_skill_actor
    }

    fn skill_effect_is_damaging(&self, entity_id: &str, skill: &str) -> bool {
        !skill.is_empty()
            && self
                .entities
                .iter()
                .find(|e| e.name == entity_id)
                .is_some_and(|e| e.damaging_skill_keys.contains(skill))
    }

    fn is_action_delay_locked_for(&self, target_id: &str, sources: &[String]) -> bool {
        let Some(e) = self.get_entity(target_id) else {
            return false;
        };
        if !e.action_delay_locked {
            return false;
        }
        if sources.is_empty() {
            return true;
        }
        !sources
            .iter()
            .any(|s| e.action_delay_lock_whitelist.contains(s))
    }

    fn turn_primary_action_done(&self) -> bool {
        self.turn_primary_action_done
    }

    fn custom_string_for_ctx(&self, key: &str, ctx: &ExecutionContext) -> Option<String> {
        if let Some(s) = ctx.custom_strings.get(key) {
            return Some(s.clone());
        }
        if let Some(muid) = ctx.modifier_uid {
            if let Some(m) = self.modifier_engine.get_modifier(muid) {
                if let Some(s) = m.custom_strings.get(key) {
                    return Some(s.clone());
                }
            }
        }
        None
    }

    fn regard_as_attack_types(&self, attacker_id: &str, orig_attack_type: &str) -> Vec<String> {
        self.regard_as_attack_types
            .iter()
            .filter_map(|((r_tid, r_orig, _), r_mapped)| {
                if r_tid == attacker_id && r_orig == orig_attack_type {
                    Some(r_mapped.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    fn regard_as_skill_types(&self, actor_id: &str, orig_skill_type: &str) -> Vec<String> {
        self.regard_as_skill_types
            .iter()
            .filter_map(|((r_tid, r_orig, _), r_mapped)| {
                if r_tid == actor_id && r_orig == orig_skill_type {
                    Some(r_mapped.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    fn has_relation_group(&self, rel: &str) -> bool {
        if rel == "HPShare" {
            !self.hp_shared_groups.is_empty()
        } else {
            self.relation_groups.get(rel).is_some_and(|m| !m.is_empty())
        }
    }

    fn is_relation_group_member(&self, rel: &str, member_type: &str, targets: &[String]) -> bool {
        let rel_map = if rel == "HPShare" {
            Some(&self.hp_shared_groups)
        } else {
            self.relation_groups.get(rel)
        };
        let Some(rm) = rel_map else {
            return false;
        };
        if rm.is_empty() {
            return false;
        }
        match member_type {
            "Main" => targets.iter().any(|tid| rm.values().any(|m| m == tid)),
            "Sub" => targets.iter().any(|tid| rm.contains_key(tid)),
            _ => false,
        }
    }

    fn is_in_character_id_group(&self, group_name: &str, avatar_id: i32) -> bool {
        self.character_id_groups
            .get(group_name)
            .is_some_and(|set| set.contains(&avatar_id))
    }

    fn is_hit_blocked(&self, entity_id: &str) -> bool {
        self.attack_blocked_targets.contains(entity_id)
    }

    fn is_top_action_delay_target(&self, targets: &[String], compare_pool: &[String]) -> bool {
        let mut pool_set: FxHashSet<&str> = FxHashSet::default();
        for tid in compare_pool {
            if let Some(e) = self.get_entity(tid) {
                if (e.current_hp > 0.0 || e.is_infinite_hp)
                    && !e.is_departed
                    && e.have_action_delay
                {
                    pool_set.insert(tid.as_str());
                }
            }
        }
        if pool_set.is_empty() || targets.is_empty() {
            return false;
        }
        let cur = self.current_turn_entity.as_deref();
        let mut ordered: Vec<&TargetEntityView> = self
            .entity_views
            .iter()
            .filter(|v| v.current_hp > 0.0 || v.is_infinite_hp)
            .collect();
        ordered.sort_by(|a, b| {
            let key = |v: &TargetEntityView| {
                let is_cur = if cur == Some(v.name.as_str()) { 0u8 } else { 1u8 };
                if let Some(q_idx) = self.ready_queue.iter().position(|n| n == &v.name) {
                    (is_cur, 0u8, q_idx, 0i64, 0i64, 0usize)
                } else {
                    let av_r4 = (v.remaining_av * 10000.0).round() as i64;
                    let neg_spd = -(v.speed * 10000.0).round() as i64;
                    (is_cur, 1u8, 0usize, av_r4, neg_spd, v.spawn_seq)
                }
            };
            key(a).cmp(&key(b))
        });
        let top_id = ordered
            .into_iter()
            .find(|v| pool_set.contains(v.name.as_str()))
            .map(|v| v.name.as_str());
        top_id.is_some_and(|top| targets.iter().any(|t| t == top))
    }

    fn unused_ultra_skill_count(&self, include_insert_action: bool) -> usize {
        self.scheduler
            .all_pending_intents()
            .filter(|it| {
                matches!(it.category, ActionScheduleCategory::Ultimate)
                    || (include_insert_action
                        && matches!(
                            it.category,
                            ActionScheduleCategory::ImmediateExtraTurn
                                | ActionScheduleCategory::ReservedExtraTurn
                                | ActionScheduleCategory::VoyageExtraTurn
                        ))
            })
            .count()
    }

    fn unused_insert_ability_count(&self) -> usize {
        self.scheduler
            .all_pending_intents()
            .filter(|it| {
                matches!(
                    it.category,
                    ActionScheduleCategory::FollowUp
                        | ActionScheduleCategory::AutoSkill
                        | ActionScheduleCategory::ElationSkill
                )
            })
            .count()
    }

    fn next_unused_insert_action(&self) -> Option<(String, String, Vec<String>)> {
        self.scheduler
            .all_pending_intents()
            .filter_map(|it| {
                if let Some(crate::vm::executor::ScheduledPayload::InsertAction { action }) =
                    self.scheduled_payloads.get(&it.payload_id)
                {
                    let kind_str = match action.action_kind {
                        ActionKind::Basic => "Normal",
                        ActionKind::Skill => "BPSkill",
                        ActionKind::Ultimate => "Ultra",
                        ActionKind::FollowUp => "Insert",
                        _ => "Normal",
                    };
                    Some((
                        it.category,
                        it.phase,
                        it.enqueue_seq,
                        action.name.clone(),
                        kind_str.to_string(),
                        action.custom_tags.clone(),
                    ))
                } else {
                    None
                }
            })
            .min_by_key(|(cat, sp, seq, _, _, _)| (*cat, *sp, *seq))
            .map(|(_, _, _, name, kind, tags)| (name, kind, tags))
    }

    fn check_insert_action(
        &self,
        caster_filter: Option<&[String]>,
        action_type: Option<&str>,
        custom_tag: Option<&str>,
        selection: &str,
        ctx: &ExecutionContext,
    ) -> bool {
        let matches_filters = |actor: &str, tags: &[String], is_insert: bool| -> bool {
            if let Some(cf) = caster_filter {
                if !cf.iter().any(|c| c == actor) {
                    return false;
                }
            }
            if let Some(ct) = custom_tag {
                if !tags.iter().any(|t| t == ct) {
                    return false;
                }
            }
            if let Some(at) = action_type {
                let ok_at = match at {
                    "Insert" => is_insert,
                    _ => true,
                };
                if !ok_at {
                    return false;
                }
            }
            true
        };
        if selection == "Pending" {
            return self.scheduler.all_pending_intents().any(|it| {
                if let Some(crate::vm::executor::ScheduledPayload::InsertAction { action }) =
                    self.scheduled_payloads.get(&it.payload_id)
                {
                    matches_filters(&action.name, &action.custom_tags, true)
                } else {
                    false
                }
            });
        }
        let is_insert = self.in_insert_action
            || matches!(ctx.current_attack_type.as_str(), "Insert" | "Pursued");
        is_insert && matches_filters(&ctx.caster_id, &ctx.param_strings, is_insert)
    }

    fn turn_owner_has_pending_one_more(&self) -> bool {
        let Some(owner) = self.current_turn_entity.as_deref() else {
            return false;
        };
        self.scheduler.all_pending_intents().any(|it| {
            it.actor_id == owner
                && matches!(
                    it.category,
                    ActionScheduleCategory::ReservedExtraTurn
                        | ActionScheduleCategory::VoyageExtraTurn
                )
        })
    }

    fn is_in_charm_action(&self) -> bool {
        self.in_charm_action
    }

    fn in_insert_action(&self) -> bool {
        self.in_insert_action
    }

    fn is_control_skill_disabled(&self, entity_id: &str, control_skill_type: &str) -> bool {
        let keys: &[&str] = match control_skill_type {
            "ControlSkill02" => &["ControlSkill02", "BPSkill", "Skill"],
            "ControlSkill03" => &["ControlSkill03", "Ultra"],
            "ControlSkill01" | "" => &["ControlSkill01", "Normal", "Basic"],
            other => return self.direct_skill_type_disables
                .get(entity_id)
                .is_some_and(|s| s.contains(other))
                || self
                    .modifier_engine
                    .owner_modifier_uids_slice(entity_id, None)
                    .iter()
                    .any(|&u| {
                        self.modifier_engine
                            .get_modifier(u)
                            .is_some_and(|m| !m.destroyed && m.disabled_skill_types.contains(other))
                    }),
        };
        if self
            .direct_skill_type_disables
            .get(entity_id)
            .is_some_and(|s| keys.iter().any(|k| s.contains(*k)))
        {
            return true;
        }
        self.modifier_engine
            .owner_modifier_uids_slice(entity_id, None)
            .iter()
            .any(|&u| {
                self.modifier_engine.get_modifier(u).is_some_and(|m| {
                    !m.destroyed && keys.iter().any(|k| m.disabled_skill_types.contains(*k))
                })
            })
    }

    fn has_infinite_monster_wave_left(&self) -> bool {
        if !self.is_infinite_wave {
            return false;
        }
        let limit = self.infinite_wave_pool.len().min(self.infinite_wave_max_count);
        if self.infinite_wave_cursor >= limit {
            return false;
        }
        if !self.recorded_formation_slots.is_empty() {
            return true;
        }
        let living_fmt = self
            .entities
            .iter()
            .filter(|e| {
                e.is_enemy
                    && e.current_hp > 0.0
                    && !e.is_stage_controller
                    && !e.is_battle_event
                    && !e.is_countdown
                    && !self.removed_from_formation.contains(&e.name)
            })
            .count();
        living_fmt < self.infinite_wave_max_field.max(1)
    }

    fn check_skill_usage_limit(&self, actor_id: &str, skill_key: &str, delay_req: i64) -> bool {
        if let Some(&(sk_id, tpl_id)) = self
            .skill_meta_for_cooldown
            .get(&(actor_id.to_string(), skill_key.to_string()))
        {
            let gkey = if sk_id > 0 {
                (sk_id, String::new())
            } else {
                (-tpl_id, skill_key.to_string())
            };
            if let Some(&last) = self.global_skill_usage_turn.get(&gkey) {
                return (self.current_turn_id - last) >= delay_req.max(1);
            }
        }
        match self
            .skill_usage_turn
            .get(&(actor_id.to_string(), skill_key.to_string()))
        {
            None => true,
            Some(&last) => (self.current_turn_id - last) >= delay_req.max(1),
        }
    }

    fn in_turn_phase1_end(&self) -> bool {
        self.in_turn_phase1_end
    }

    fn has_active_battle_event_id(&self, event_id: i32) -> bool {
        self.active_battle_event_ids.contains(&event_id)
            || self
                .entities
                .iter()
                .any(|e| (e.is_battle_event || e.is_countdown) && e.avatar_id as i32 == event_id)
    }

    fn has_avatar_or_appended(&self, avatar_id: u32) -> bool {
        self.entities.iter().any(|e| {
            !e.is_enemy
                && !e.is_memosprite
                && !e.is_battle_event
                && !e.is_countdown
                && e.avatar_id == avatar_id
        }) || self.appended_global_avatar_ids.contains(&avatar_id)
    }

    fn check_invasion_target(&self, entity_id: &str) -> bool {
        if let Some(&cached) = self.invasion_target_cache.borrow().get(entity_id) {
            return cached;
        }
        let Some(e) = self.get_entity(entity_id) else {
            return false;
        };
        if self.invasion_monster_rules.is_empty() {
            return false;
        }
        let rule_key = if self.invasion_monster_rules.contains_key(&e.monster_id) {
            Some(e.monster_id)
        } else if self.invasion_monster_rules.contains_key(&e.monster_template_id) {
            Some(e.monster_template_id)
        } else if self.invasion_monster_rules.contains_key(&0) {
            Some(0)
        } else {
            None
        };
        let hit = if let Some(rk) = rule_key {
            let pat = &self.invasion_monster_rules[&rk];
            if pat.is_empty() {
                true
            } else {
                let mut counts = self.invasion_spawn_counts.borrow_mut();
                let idx = *counts.get(&rk).unwrap_or(&0);
                counts.insert(rk, idx + 1);
                pat[idx % pat.len()]
            }
        } else {
            false
        };
        self.invasion_target_cache
            .borrow_mut()
            .insert(entity_id.to_string(), hit);
        hit
    }
    fn has_target_lock_hp(&self, entity_id: &str, lock_key: &str) -> bool {
        let Some(e) = self.get_entity(entity_id) else {
            return false;
        };
        if !e.locked_hp_thresholds.is_empty() {
            if lock_key.is_empty() || e.locked_hp_thresholds.contains_key(lock_key) {
                return true;
            }
        }
        lock_key.is_empty() && e.hp_lock_ratio > 0.0
    }
    fn min_locked_hp_floor(&self, entity_id: &str) -> f64 {
        self.get_entity(entity_id)
            .map(|e| e.min_locked_hp_floor())
            .unwrap_or(0.0)
    }
}
