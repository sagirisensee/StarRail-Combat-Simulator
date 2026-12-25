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
    pub(crate) fn trigger_or_defer_limbo(&mut self, owner_id: &str, killer_id: &str) -> Result<(), String> {
        if self.attack_scope_depth > 0 || self.in_after_attack || self.merged_attack_scope_active {
            if !self
                .pending_limbo_after_dying
                .iter()
                .any(|(tid, _)| tid == owner_id)
            {
                self.pending_limbo_after_dying
                    .push((owner_id.to_string(), killer_id.to_string()));
            }
            return Ok(());
        }
        self.dispatch_limbo_wait_heal(owner_id, killer_id)
    }

    pub(crate) fn dispatch_limbo_wait_heal(&mut self, owner_id: &str, killer_id: &str) -> Result<(), String> {
        // Keep e.vm_limbo_pending = true while OnLimboWaitHeal executes so SetMonsterPhase
        // sees was_limbo_before == true and AliveOnly=true modifiers added during
        // OnEndBreak/OnListenEndBreak/OnMonsterPhaseChanged respect pre-heal limbo
        // (matching official Monster_ChangePhase and Python stage_director.py).
        let prev_include = self.include_phase_limbo;
        self.include_phase_limbo = true;
        let mut limbo_ctx = ExecutionContext::new(owner_id, "");
        if !killer_id.is_empty() {
            limbo_ctx.param_entity_id = Some(killer_id.to_string());
        }
        let res = self.dispatch_event("OnLimboWaitHeal", Some(owner_id), &mut limbo_ctx);
        self.include_phase_limbo = prev_include;
        res
    }

    pub(crate) fn flush_pending_limbo(&mut self) -> Result<(), String> {
        if self.merged_attack_scope_active {
            return Ok(());
        }
        while !self.pending_limbo_after_dying.is_empty() {
            let batch = std::mem::take(&mut self.pending_limbo_after_dying);
            for (limbo_tid, limbo_killer) in batch {
                self.dispatch_limbo_wait_heal(&limbo_tid, &limbo_killer)?;
            }
        }
        Ok(())
    }

    pub(crate) fn drain_dying_entities(&mut self, finalized_dead: &mut Vec<String>) -> Result<(), String> {
        while !self.pending_dying_entities.is_empty() {
            let batch = std::mem::take(&mut self.pending_dying_entities);
            let mut die_events: Vec<(String, String)> = Vec::new();
            for (dead_tid, killer_id) in batch {
                let is_dead = self
                    .get_entity(&dead_tid)
                    .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp);
                if !is_dead {
                    continue;
                }
                if self.defer_insert_death_if_needed(&dead_tid, &killer_id) {
                    continue;
                }
                let mut obd_ctx = ExecutionContext::new(&dead_tid, "");
                obd_ctx.param_entity_id = Some(killer_id.clone());
                self.dispatch_event("OnBeforeDying", Some(&dead_tid), &mut obd_ctx)?;
                self.dispatch_event("OnBeingLimbo", Some(&dead_tid), &mut obd_ctx)?;
                let mut limbo_listen_ctx = ExecutionContext::new(&dead_tid, "");
                limbo_listen_ctx.param_entity_id = Some(dead_tid.clone());
                self.dispatch_event("OnListenCharacterLimbo", None, &mut limbo_listen_ctx)?;
                let is_limbo = self
                    .get_entity(&dead_tid)
                    .is_some_and(|e| e.in_deathrattle_limbo);
                if is_limbo {
                    self.strip_for_deathrattle_with_lifecycle(&dead_tid)?;
                    self.active_deathrattle_entities.insert(dead_tid.clone());
                    let dr_res = self.dispatch_event("OnDeathrattle", Some(&dead_tid), &mut obd_ctx);
                    self.active_deathrattle_entities.remove(&dead_tid);
                    dr_res?;
                    if !killer_id.is_empty() {
                        let mut tdr_ctx = ExecutionContext::new(&killer_id, "");
                        tdr_ctx.param_entity_id = Some(dead_tid.clone());
                        self.dispatch_event("OnTriggerDeathrattle", Some(&killer_id), &mut tdr_ctx)?;
                    }
                    let held_by_elation = self.in_elation_time
                        && self
                            .get_entity(&dead_tid)
                            .is_some_and(|e| e.elation_insert_limbo);
                    let has_pending_insert = self.pending_deathrattle_together > 0
                        || held_by_elation
                        || self
                            .get_entity(&dead_tid)
                            .is_some_and(|e| e.pending_deathrattle_actions > 0)
                        || self
                            .scheduler
                            .staging_intents
                            .iter()
                            .any(|it| it.actor_id == dead_tid);
                    if !has_pending_insert {
                        if let Some(e) = self.get_entity_mut(&dead_tid) {
                            e.in_deathrattle_limbo = false;
                            e.elation_insert_limbo = false;
                            e.die_immediately_after_deathrattle = false;
                        }
                    }
                }
                let dead_info = self
                    .get_entity(&dead_tid)
                    .filter(|e| e.current_hp <= 0.0 && !e.is_infinite_hp)
                    .map(|e| (e.is_enemy, e.is_memosprite, e.in_deathrattle_limbo));
                if let Some((is_enemy, is_memosprite, still_limbo)) = dead_info {
                    self.ready_queue.retain(|n| n != &dead_tid);
                    self.natural_due_names.remove(&dead_tid);
                    if is_enemy || is_memosprite {
                        if still_limbo {
                            if let Some(e) = self.get_entity_mut(&dead_tid) {
                                e.deferred_listen_die = true;
                                e.deferred_listen_die_killer = killer_id;
                            }
                        } else {
                            die_events.push((dead_tid.clone(), killer_id));
                        }
                    }
                    if !finalized_dead.contains(&dead_tid) {
                        finalized_dead.push(dead_tid);
                    }
                }
            }
            for (dead_tid, killer_id) in die_events {
                self.dispatch_listen_die_once(&dead_tid, &killer_id)?;
            }
        }
        Ok(())
    }


    pub(crate) fn destroy_all_modifiers_with_lifecycle(&mut self, owner_id: &str) -> Result<(), String> {
        let own_uids = self.modifier_engine.get_owner_modifier_uids(owner_id, None);
        for uid in own_uids {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        let caster_bound: Vec<u64> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter(|&uid| {
                self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                    m.caster_id == owner_id && m.behavior_flags.contains("RemoveWhenCasterDead")
                })
            })
            .collect();
        for uid in caster_bound {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        self.added_abilities.retain(|(owner, _)| owner != owner_id);
        self.active_bp_features.retain(|_, (o, _)| o != owner_id);
        Ok(())
    }

    pub fn strip_for_deathrattle_with_lifecycle(&mut self, owner_id: &str) -> Result<(), String> {
        if self
            .modifier_engine
            .has_behavior_flag(owner_id, "KeepAllModifierOnDeathRattle", None)
        {
            return Ok(());
        }
        let to_strip: Vec<u64> = self
            .modifier_engine
            .get_owner_modifier_uids(owner_id, None)
            .into_iter()
            .filter(|&u| {
                self.modifier_engine.get_modifier(u).is_some_and(|m| {
                    !m.behavior_flags.contains("KeepOnDeathrattle")
                        && !m.behavior_flags.contains("Deathrattle")
                })
            })
            .collect();
        for uid in to_strip {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        if let Some(e) = self.get_entity_mut(owner_id) {
            e.deathrattle_stripped = true;
        }
        Ok(())
    }


    pub fn defer_insert_death_if_needed(&mut self, tid: &str, killer_id: &str) -> bool {
        let (is_enemy, in_limbo, already_deferred) = match self.get_entity(tid) {
            Some(e) => (
                e.is_enemy,
                e.in_deathrattle_limbo,
                !e.deferred_insert_death_killer.is_empty(),
            ),
            None => return false,
        };
        if !is_enemy || in_limbo {
            return false;
        }
        let has_elation = self.has_pending_elation_insert();
        let has_non_limbo = self.has_pending_non_limbo_insert(tid);
        let do_defer = already_deferred || (!has_elation && has_non_limbo);
        if self.diag.trace_enabled && (has_non_limbo || already_deferred) {
            let mut qparts: Vec<String> = Vec::new();
            for it in &self.scheduler.staging_intents {
                qparts.push(format!("stg:{}:{:?}", it.name, it.priority_key));
            }
            for it in &self.scheduler.immediate_queue {
                qparts.push(format!("imm:{}:{:?}", it.name, it.priority_key));
            }
            for it in &self.scheduler.reserved_queue {
                qparts.push(format!("res:{}:{:?}", it.name, it.priority_key));
            }
            let qsum = format!("in_el={} [{}]", self.in_elation_time, qparts.join(", "));
            self.diag.defer_kill_diag.push((
                self.current_av,
                tid.to_string(),
                killer_id.to_string(),
                has_elation,
                do_defer,
                qsum,
            ));
        }
        if do_defer {
            if !already_deferred {
                if let Some(e) = self.get_entity_mut(tid) {
                    e.deferred_insert_death_killer = if killer_id.is_empty() {
                        "__LEVEL__".to_string()
                    } else {
                        killer_id.to_string()
                    };
                }
            }
            return true;
        }
        false
    }

    pub(crate) fn has_enemy_cast_trigger_death_modifier(&self, owner_id: &str) -> bool {
        self.modifier_engine
            .get_owner_modifier_uids(owner_id, None)
            .into_iter()
            .any(|uid| {
                let Some(m) = self.modifier_engine.get_modifier(uid) else {
                    return false;
                };
                if m.destroyed {
                    return false;
                }
                let caster_is_enemy = self
                    .get_entity(&m.caster_id)
                    .is_some_and(|e| e.is_enemy);
                if !caster_is_enemy {
                    return false;
                }
                self.bundle
                    .lookup_modifier(&m.name, &m.ability_name)
                    .is_some_and(|def| def.callbacks_by_event.contains_key("OnTriggerDeath"))
            })
    }

    pub fn dispatch_listen_die_once(&mut self, dead_tid: &str, killer_id: &str) -> Result<(), String> {
        if let Some(e) = self.get_entity(dead_tid) {
            if e.listen_die_dispatched {
                return Ok(());
            }
        }
        if let Some(e) = self.get_entity_mut(dead_tid) {
            e.listen_die_dispatched = true;
        }
        let (dead_is_enemy, dead_is_memosprite, dead_master) = self
            .get_entity(dead_tid)
            .map(|e| (e.is_enemy, e.is_memosprite, e.master_name.clone().unwrap_or_default()))
            .unwrap_or((false, false, String::new()));
        if dead_is_memosprite {
            if self.has_enemy_cast_trigger_death_modifier(dead_tid) {
                let mut td_ctx = ExecutionContext::new(dead_tid, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(dead_tid), &mut td_ctx)?;
            } else if !dead_master.is_empty()
                && self.has_enemy_cast_trigger_death_modifier(&dead_master)
            {
                let mut td_ctx = ExecutionContext::new(&dead_master, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(&dead_master), &mut td_ctx)?;
            }
        } else if dead_is_enemy {
            let killer_info = if !killer_id.is_empty() {
                self.get_entity(killer_id)
                    .map(|e| (e.is_enemy, e.current_hp > 0.0 || e.is_infinite_hp))
            } else {
                None
            };
            let killer_has_enemy_td = !killer_id.is_empty()
                && self.has_enemy_cast_trigger_death_modifier(killer_id);
            if killer_info.is_some() && killer_has_enemy_td {
                let mut td_ctx = ExecutionContext::new(killer_id, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(killer_id), &mut td_ctx)?;
            } else if matches!(killer_info, Some((true, _))) {
                let mut td_ctx = ExecutionContext::new(killer_id, "");
                td_ctx.param_entity_id = Some(dead_tid.to_string());
                self.dispatch_event("OnTriggerDeath", Some(killer_id), &mut td_ctx)?;
            } else {
                if matches!(killer_info, Some((_, true))) {
                    let mut td_ctx = ExecutionContext::new(killer_id, "");
                    td_ctx.param_entity_id = Some(dead_tid.to_string());
                    self.dispatch_event("OnTriggerDeath", Some(killer_id), &mut td_ctx)?;
                }
                let fallback_ally = self
                    .entities
                    .iter()
                    .find(|e| {
                        !e.is_enemy
                            && e.current_hp > 0.0
                            && self.has_enemy_cast_trigger_death_modifier(&e.name)
                    })
                    .map(|e| e.name.clone());
                if let Some(ally_name) = fallback_ally {
                    let mut td_ctx = ExecutionContext::new(&ally_name, "");
                    td_ctx.param_entity_id = Some(dead_tid.to_string());
                    self.dispatch_event("OnTriggerDeath", Some(&ally_name), &mut td_ctx)?;
                }
            }
        }
        let mut die_ctx = ExecutionContext::new(dead_tid, "");
        die_ctx.param_entity_id = Some(dead_tid.to_string());
        die_ctx.param_entity2_id = Some(killer_id.to_string());
        self.dispatch_event("OnListenCharacterDie", None, &mut die_ctx)
    }

    pub fn finalize_deferred_insert_death(&mut self, tid: &str) -> Result<(), String> {
        let killer_id = match self.get_entity(tid) {
            Some(e) if !e.deferred_insert_death_killer.is_empty() => {
                e.deferred_insert_death_killer.clone()
            }
            _ => return Ok(()),
        };
        if self.has_pending_non_limbo_insert(tid) {
            return Ok(());
        }
        if let Some(e) = self.get_entity_mut(tid) {
            e.deferred_insert_death_killer.clear();
            if e.current_hp > 0.0 || e.is_infinite_hp {
                return Ok(());
            }
        }
        if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
            self.pending_dying_entities.push((tid.to_string(), killer_id));
        }
        let mut finalized_dead: Vec<String> = Vec::new();
        self.drain_dying_entities(&mut finalized_dead)?;
        for dead_tid in finalized_dead {
            let still_dead = self
                .get_entity(&dead_tid)
                .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
            if still_dead {
                self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
            }
        }
        Ok(())
    }

    pub fn finalize_limbo_entity(&mut self, tid: &str) -> Result<(), String> {
        let (was_deferred_die, killer_id, is_memosprite) = if let Some(e) = self.get_entity_mut(tid) {
            let wd = e.deferred_listen_die;
            let kl = std::mem::take(&mut e.deferred_listen_die_killer);
            let is_ms = e.is_memosprite;
            e.deferred_listen_die = false;
            e.current_hp = 0.0;
            e.in_deathrattle_limbo = false;
            e.elation_insert_limbo = false;
            e.die_immediately_after_deathrattle = false;
            e.pending_deathrattle_actions = 0;
            e.locked_hp_thresholds.clear();
            (wd, kl, is_ms)
        } else {
            (false, String::new(), false)
        };
        if was_deferred_die {
            self.dispatch_listen_die_once(tid, &killer_id)?;
        }
        self.destroy_all_modifiers_with_lifecycle(tid)?;
        if is_memosprite && self.current_turn_entity.as_deref() == Some(tid) {
            self.current_turn_entity = None;
        }
        Ok(())
    }

}
