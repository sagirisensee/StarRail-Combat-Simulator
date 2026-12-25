//! Official ConfigAbility Task Executor (Phase 2 Part 2).
//!
//! Core `BattleWorld` state and view/stat helpers live in `vm::world`; large
//! categorized task handlers live in `vm::ops::{combat,dynamic,modifier,stage,turn}`.

pub use crate::vm::world::*;

use crate::expr::dotnet_hash;
use crate::status::StatType;
use crate::vm::ir::parse_hash_from_value;
use crate::vm::predicates::{compare_values, eval_predicate, normalize_element, str_val, PredicateWorld};
use crate::vm::target_alias::{resolve_target_type, ExecutionContext, TargetWorld};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

impl BattleWorld {
    /// Execute a compiled `ConfigAbility` (`OnAdd` / `OnStart`) by name.
    pub fn execute_ability(
        &mut self,
        ability_name: &str,
        mut ctx: ExecutionContext,
        phase: &str,
    ) -> Result<(), String> {
        ctx.ability_name = ability_name.to_string();
        let (
            on_add_tasks,
            on_start_tasks,
            on_insert_abort_tasks,
            c_on_add,
            c_on_start,
            c_on_insert_abort,
            use_skill_targets,
            def_dyns,
        ) = {
            let Some(ab) = self.bundle.abilities.get(ability_name) else {
                return Ok(());
            };
            (
                ab.on_add.clone(),
                ab.on_start.clone(),
                ab.on_insert_abort.clone(),
                ab.compiled_on_add.clone(),
                ab.compiled_on_start.clone(),
                ab.compiled_on_insert_abort.clone(),
                ab.target_info_type == "SkillTargetEntityList",
                ab.default_dynamic_floats.clone(),
            )
        };
        for (dh, dv) in def_dyns {
            ctx.local_dynamics.entry(dh).or_insert(dv);
        }
        if use_skill_targets && !ctx.skill_target_ids.is_empty() {
            ctx.ability_target_ids = ctx.skill_target_ids.clone();
        }
        let is_top_level = self.attack_scope_depth == 0;
        self.attack_scope_depth += 1;
        if is_top_level && !self.merged_attack_scope_active {
            self.attack_seq += 1;
            self.prepare_attack_fired.clear();
            self.before_being_attacked_fired.clear();
            self.attack_blocked_targets.clear();
            self.attack_targets_by_attacker.clear();
            self.pending_after_attack = None;
        }
        let use_raw = self.oracle.v2_modifier_oracle_enabled;
        let add_key = (ctx.caster_id.clone(), ability_name.to_string());
        let res = if phase == "OnAdd" {
            if !c_on_add.is_empty() && self.added_abilities.insert(add_key) {
                if use_raw && on_add_tasks.len() >= 2 {
                    self.execute_tasks(&on_add_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_add, &mut ctx)
                }
            } else {
                Ok(())
            }
        } else if phase == "OnInsertAbort" {
            if !c_on_insert_abort.is_empty() {
                if use_raw && on_insert_abort_tasks.len() >= 2 {
                    self.execute_tasks(&on_insert_abort_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_insert_abort, &mut ctx)
                }
            } else {
                Ok(())
            }
        } else {
            let r1 = if !c_on_add.is_empty() && self.added_abilities.insert(add_key) {
                if use_raw && on_add_tasks.len() >= 2 {
                    self.execute_tasks(&on_add_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_add, &mut ctx)
                }
            } else {
                Ok(())
            };
            if r1.is_ok() && !c_on_start.is_empty() {
                if use_raw && on_start_tasks.len() >= 2 {
                    self.execute_tasks(&on_start_tasks, &mut ctx)
                } else {
                    self.execute_compiled_tasks(&c_on_start, &mut ctx)
                }
            } else {
                r1
            }
        };
        self.attack_scope_depth = self.attack_scope_depth.saturating_sub(1);
        if is_top_level && res.is_ok() {
            if !self.merged_attack_scope_active {
                self.settle_attack_boundary()?;
            } else if !self.pending_dying_entities.is_empty() {
                let batch = std::mem::take(&mut self.pending_dying_entities);
                for item in batch {
                    if !self.pending_skip_dead_enemies.iter().any(|x| x.0 == item.0) {
                        self.pending_skip_dead_enemies.push(item);
                    }
                }
            }
        }
        res
    }

    /// Flush deferred post-attack lifecycle hooks (`OnAfterAttack` / `OnAfterBeingAttacked` / `End`).
    pub fn settle_attack_boundary(&mut self) -> Result<(), String> {
        if self.attack_scope_depth == 0 && !self.pending_skip_dead_enemies.is_empty() {
            let skip_batch = std::mem::take(&mut self.pending_skip_dead_enemies);
            let cur_batch = std::mem::take(&mut self.pending_dying_entities);
            let mut merged: Vec<(String, String)> = Vec::with_capacity(skip_batch.len() + cur_batch.len());
            for item in skip_batch.into_iter().chain(cur_batch) {
                if !merged.iter().any(|x| x.0 == item.0) {
                    merged.push(item);
                }
            }
            self.pending_dying_entities = merged;
        }
        let Some(pending) = self.pending_after_attack.take() else {
            if !self.pending_dying_entities.is_empty() {
                let mut finalized_dead: Vec<String> = Vec::new();
                self.drain_dying_entities(&mut finalized_dead)?;
                for dead_tid in finalized_dead {
                    let still_dead = self
                        .get_entity(&dead_tid)
                        .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
                    if still_dead {
                        let is_memosprite = self.get_entity(&dead_tid).is_some_and(|e| e.is_memosprite);
                        self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
                        if is_memosprite && self.current_turn_entity.as_deref() == Some(dead_tid.as_str()) {
                            self.current_turn_entity = None;
                        }
                    }
                }
            }
            self.flush_pending_limbo()?;
            return Ok(());
        };
        let prev_in_after = self.in_after_attack;
        self.in_after_attack = true;
        let prev_settling_targets =
            std::mem::replace(&mut self.settling_attack_targets, pending.target_ids.clone());
        let mut after_ctx = ExecutionContext::new(&pending.attacker_id, &pending.ability_name);
        after_ctx.attack_target_ids = pending.target_ids.clone();
        after_ctx.ability_target_ids = pending.target_ids.clone();
        after_ctx.current_attack_type = pending.attack_type.clone();
        after_ctx.current_skill_type = pending.skill_type.clone();
        let mut final_dd = pending.base_ddata;
        final_dd.insert("FinalDamage".to_string(), pending.total_damage);
        final_dd.insert("Result_FinalDamageBase".to_string(), pending.total_damage);
        after_ctx.damage_data = Some(final_dd);

        let mut res = self.dispatch_event("OnAfterAttack", Some(&pending.attacker_id), &mut after_ctx);
        if res.is_ok() {
            res = self.dispatch_event_with_p1(
                "OnListenAfterAttack",
                None,
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        for tid in &pending.target_ids {
            if res.is_err() {
                break;
            }
            res = self.dispatch_event_with_p1(
                "OnAfterBeingAttacked",
                Some(tid),
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        let mut finalized_dead: Vec<String> = Vec::new();
        if res.is_ok() {
            res = self.drain_dying_entities(&mut finalized_dead);
        }
        if res.is_ok() {
            res = self.flush_pending_limbo();
        }
        for tid in &pending.target_ids {
            if res.is_err() {
                break;
            }
            res = self.dispatch_event_with_p1(
                "OnAfterBeingAttackedEnd",
                Some(tid),
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        if res.is_ok() {
            res = self.dispatch_event_with_p1(
                "OnListenAfterAttackEnd",
                None,
                &mut after_ctx,
                Some(pending.attacker_id.clone()),
            );
        }
        if res.is_ok() {
            res = self.drain_dying_entities(&mut finalized_dead);
        }
        if res.is_ok() {
            res = self.flush_pending_limbo();
        }
        if res.is_ok() {
            for dead_tid in finalized_dead {
                let still_dead = self
                    .get_entity(&dead_tid)
                    .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
                if still_dead {
                    let is_memosprite = self.get_entity(&dead_tid).is_some_and(|e| e.is_memosprite);
                    self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
                    if is_memosprite && self.current_turn_entity.as_deref() == Some(dead_tid.as_str()) {
                        self.current_turn_entity = None;
                    }
                }
            }
        }
        if !prev_in_after {
            self.restore_pending_exit_break_tdr();
        }
        self.settling_attack_targets = prev_settling_targets;
        self.in_after_attack = prev_in_after;
        res
    }

    pub(crate) fn restore_pending_exit_break_tdr(&mut self) {
        if !self.pending_exit_break_tdr_restore.is_empty() {
            let restores = std::mem::take(&mut self.pending_exit_break_tdr_restore);
            for (rtid, saved_tdr) in restores {
                if let Some(e) = self.get_entity_mut(&rtid) {
                    if !e.is_broken
                        && e.phase_saved_toughness_dmg_reduction.is_none()
                        && e.toughness_dmg_reduction == 0.0
                    {
                        e.toughness_dmg_reduction = saved_tdr;
                    }
                }
            }
        }
    }


    /// Dispatch a modifier lifecycle or combat event in exact official priority order.
    pub fn dispatch_event(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.dispatch_event_ex(event_name, owner_id, None, ctx)
    }

    #[inline]
    pub(crate) fn dispatch_event_with_p1(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        ctx: &mut ExecutionContext,
        p1: Option<String>,
    ) -> Result<(), String> {
        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, p1);
        let res = self.dispatch_event(event_name, owner_id, ctx);
        ctx.param_entity_id = prev_p1;
        res
    }

    #[inline]
    pub(crate) fn dispatch_event_with_p12(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        ctx: &mut ExecutionContext,
        p1: Option<String>,
        p2: Option<String>,
    ) -> Result<(), String> {
        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, p1);
        let prev_p2 = std::mem::replace(&mut ctx.param_entity2_id, p2);
        let res = self.dispatch_event(event_name, owner_id, ctx);
        ctx.param_entity_id = prev_p1;
        ctx.param_entity2_id = prev_p2;
        res
    }

    pub fn dispatch_param_flag_callback(
        &mut self,
        flag: &str,
        base_ctx: &ExecutionContext,
    ) -> Result<(), String> {
        if !self
            .modifier_engine
            .has_event_listeners("CheckParamFlagCallBack", None)
        {
            return Ok(());
        }
        let mut cb_ctx = base_ctx.clone();
        if !cb_ctx.param_flags.iter().any(|f| f == flag) {
            cb_ctx.param_flags.push(flag.to_string());
        }
        self.dispatch_event("CheckParamFlagCallBack", None, &mut cb_ctx)
    }

    pub fn dispatch_event_ex(
        &mut self,
        event_name: &str,
        owner_id: Option<&str>,
        exclude_uid: Option<u64>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        if !self.modifier_engine.has_event_listeners(event_name, owner_id) {
            if event_name == "OnEndBreak" {
                if let Some(oid) = owner_id {
                    if let Some(eb_ent) = self.get_entity_mut(oid) {
                        if !eb_ent.is_broken {
                            eb_ent.red_stance_active = false;
                            eb_ent.current_red_stance = 0.0;
                            eb_ent.red_stance_count = if eb_ent.max_red_stance > 0.0 {
                                eb_ent.base_red_stance_count.max(0)
                            } else {
                                0
                            };
                        }
                    }
                }
            }
            return Ok(());
        }
        self.sync_views_fast();
        let entity_positions: Option<FxHashMap<String, usize>> = if event_name == "OnEnterBattle" {
            Some(
                self.entities
                    .iter()
                    .enumerate()
                    .map(|(i, e)| (e.name.clone(), i))
                    .collect(),
            )
        } else {
            None
        };
        let propagate_newly_added = matches!(
            event_name,
            "OnBeforeHitAll" | "OnBeforeBeingHitAll" | "OnBeforeHit" | "OnBeforeBeingHit"
        );
        let mod_lifecycle_event_tag: Option<u8> = match event_name {
            "OnListenModifierAdd" => Some(0),
            "OnListenModifierOnStack" => Some(1),
            "OnListenModifierRemove" => Some(2),
            "OnModifierAdd" => Some(3),
            "OnModifierOnStack" => Some(4),
            "OnModifierRemove" => Some(5),
            "OnAddModifierSuc" => Some(6),
            _ => None,
        };
        let mut initial_next_uid = self.modifier_engine.next_uid_snapshot();
        let mut dispatched_cbs: Vec<(u64, usize)> = Vec::new();
        let max_passes = if propagate_newly_added { 5 } else { 1 };
        let need_raw_multi = self.oracle.v2_modifier_oracle_enabled;

        for pass in 0..max_passes {
            if pass > 0 {
                let cur_next_uid = self.modifier_engine.next_uid_snapshot();
                if cur_next_uid == initial_next_uid {
                    break;
                }
                initial_next_uid = cur_next_uid;
            }
            let cbs = self.modifier_engine.collect_event_callbacks_compact(
                &self.bundle,
                event_name,
                owner_id,
                None,
                ctx.param_entity_id.as_deref(),
                exclude_uid,
                None,
                entity_positions.as_ref(),
                Some(&self.entities),
                need_raw_multi,
            );
            if cbs.is_empty() {
                break;
            }
            let mut ran_any = false;
            for cb_ref in cbs {
                if pass > 0 && dispatched_cbs.contains(&(cb_ref.mod_uid, cb_ref.cb_idx)) {
                    continue;
                }
                ran_any = true;
                if propagate_newly_added {
                    dispatched_cbs.push((cb_ref.mod_uid, cb_ref.cb_idx));
                }
                let guard_key = if let Some(ev_tag) = mod_lifecycle_event_tag {
                    let gk = (cb_ref.mod_uid, ev_tag);
                    if self.active_listener_events.contains(&gk) {
                        continue;
                    }
                    Some(gk)
                } else {
                    None
                };
                // Re-check liveness before executing each callback (no redundant modifier def lookup!)
                let (m_caster, m_owner, m_ability) = {
                    let Some(m_inst) = self.modifier_engine.get_modifier(cb_ref.mod_uid) else {
                        continue;
                    };
                    (
                        m_inst.caster_id.clone(),
                        m_inst.owner_id.clone(),
                        m_inst.ability_name.clone(),
                    )
                };
                let saved_caster = std::mem::replace(&mut ctx.caster_id, m_caster);
                let saved_owner = std::mem::replace(&mut ctx.modifier_owner_id, Some(m_owner));
                let saved_muid = std::mem::replace(&mut ctx.modifier_uid, Some(cb_ref.mod_uid));
                let saved_ability = std::mem::replace(&mut ctx.ability_name, m_ability);
                let saved_local_dyn = if ctx.local_dynamics.is_empty() {
                    None
                } else {
                    Some(ctx.local_dynamics.clone())
                };
                let saved_tpl_dyn = ctx.template_dynamics.clone();
                let saved_custom_str = if ctx.custom_strings.is_empty() {
                    None
                } else {
                    Some(ctx.custom_strings.clone())
                };
                let saved_delay_batch = if ctx.set_delay_zero_batch.is_empty() {
                    None
                } else {
                    Some(ctx.set_delay_zero_batch.clone())
                };
                let saved_delay_prev_av = if ctx.set_delay_zero_prev_av.is_empty() {
                    None
                } else {
                    Some(ctx.set_delay_zero_prev_av.clone())
                };
                if let Some(gk) = guard_key {
                    self.active_listener_events.insert(gk);
                }
                let is_on_phase1 = event_name == "OnPhase1";
                let phase1_top_level = is_on_phase1 && self.attack_scope_depth == 0;
                if is_on_phase1 {
                    self.in_modifier_phase1_depth += 1;
                    self.attack_scope_depth += 1;
                }
                // Note: damage_data & heal_data mutations intentionally stay on `ctx`.
                let mut exec_res = if let Some(raw_tasks) = cb_ref.raw_tasks.as_deref() {
                    self.execute_tasks(raw_tasks, ctx)
                } else {
                    self.execute_compiled_tasks(&cb_ref.compiled_tasks, ctx)
                };
                if is_on_phase1 {
                    self.attack_scope_depth = self.attack_scope_depth.saturating_sub(1);
                    if phase1_top_level && exec_res.is_ok() && !self.merged_attack_scope_active {
                        exec_res = self.settle_attack_boundary();
                    }
                    self.in_modifier_phase1_depth = self.in_modifier_phase1_depth.saturating_sub(1);
                }
                if let Some(gk) = guard_key {
                    self.active_listener_events.remove(&gk);
                }
                ctx.caster_id = saved_caster;
                ctx.modifier_owner_id = saved_owner;
                ctx.modifier_uid = saved_muid;
                ctx.ability_name = saved_ability;
                if let Some(prev) = saved_local_dyn {
                    ctx.local_dynamics = prev;
                } else if !ctx.local_dynamics.is_empty() {
                    ctx.local_dynamics.clear();
                }
                ctx.template_dynamics = saved_tpl_dyn;
                if let Some(prev) = saved_custom_str {
                    ctx.custom_strings = prev;
                } else if !ctx.custom_strings.is_empty() {
                    ctx.custom_strings.clear();
                }
                if let Some(prev) = saved_delay_batch {
                    ctx.set_delay_zero_batch = prev;
                } else if !ctx.set_delay_zero_batch.is_empty() {
                    ctx.set_delay_zero_batch.clear();
                }
                if let Some(prev) = saved_delay_prev_av {
                    ctx.set_delay_zero_prev_av = prev;
                } else if !ctx.set_delay_zero_prev_av.is_empty() {
                    ctx.set_delay_zero_prev_av.clear();
                }
                exec_res?;
            }
            if !ran_any {
                break;
            }
        }
        if event_name == "OnEndBreak" {
            if let Some(oid) = owner_id {
                if let Some(eb_ent) = self.get_entity_mut(oid) {
                    if !eb_ent.is_broken {
                        eb_ent.red_stance_active = false;
                        eb_ent.current_red_stance = 0.0;
                        eb_ent.red_stance_count = if eb_ent.max_red_stance > 0.0 {
                            eb_ent.base_red_stance_count.max(0)
                        } else {
                            0
                        };
                    }
                }
            }
        }
        Ok(())
    }

    pub fn execute_compiled_tasks(
        &mut self,
        tasks: &[crate::vm::ir::CompiledTask],
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        if self.task_depth >= 120 {
            let trace = self.task_trace.join(" -> ");
            return Err(format!(
                "max task_depth exceeded (ab={}, muid={:?}): {}",
                ctx.ability_name, ctx.modifier_uid, trace
            ));
        }
        self.task_depth += 1;
        if self.task_depth >= 100 {
            let mname = ctx
                .modifier_uid
                .and_then(|u| self.modifier_engine.get_modifier(u))
                .map(|m| m.name.as_str())
                .unwrap_or("");
            self.task_trace
                .push(format!("compiled[{}|{}]", ctx.ability_name, mname));
        }
        let mut res = Ok(());
        for task in tasks {
            if let Err(e) = self.execute_compiled_task(task, ctx) {
                res = Err(e);
                break;
            }
        }
        if self.task_depth >= 100 {
            self.task_trace.pop();
        }
        self.task_depth = self.task_depth.saturating_sub(1);
        res
    }

    #[inline]
    fn execute_compiled_task(
        &mut self,
        task: &crate::vm::ir::CompiledTask,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        use crate::vm::ir::CompiledTask as CT;
        match task {
            CT::Sequence(list) => {
                self.task_count += 1;
                self.execute_compiled_tasks(list, ctx)
            }
            CT::PredicateTaskList {
                pred,
                success,
                failed,
            } => {
                self.task_count += 1;
                self.sync_views_fast();
                let passed = crate::vm::predicates::eval_compiled_pred_node(self, pred, ctx)?;
                let branch = if passed { success } else { failed };
                if !branch.is_empty() {
                    self.execute_compiled_tasks(branch, ctx)?;
                }
                Ok(())
            }
            CT::DamageByAttackProperty(v) => {
                self.task_count += 1;
                if let Some(m) = v.as_object() {
                    self.exec_damage_by_attack_property(m, ctx)?;
                }
                Ok(())
            }
            CT::IncludeTemplate(tpl) => {
                self.task_count += 1;
                self.exec_compiled_include_template(tpl, ctx)
            }
            CT::SetDynamicValue(sdv) => {
                self.task_count += 1;
                self.sync_views_fast();
                let mut val = sdv.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                if let Some(map) = sdv.raw.as_object() {
                    if val < 0.0 && !self.non_negative_dynamics.is_empty() {
                        if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                            if self.non_negative_dynamics.contains(&(tid, sdv.key_hash)) {
                                val = 0.0;
                            }
                        }
                    }
                    self.write_dynamic_scoped(map, ctx, sdv.key_hash, val)?;
                }
                Ok(())
            }
            CT::SetDynamicValueByAddValue(sdv) => {
                self.task_count += 1;
                self.sync_views_fast();
                let Some(map) = sdv.raw.as_object() else {
                    return Ok(());
                };
                let kh = sdv.key_hash;
                let scope = sdv.scope.as_ref();
                let delta = sdv.delta.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                let lo = sdv
                    .min
                    .as_ref()
                    .map(|s| s.eval(|h| self.resolve_hash_value(h, ctx), -1e18));
                let hi = sdv
                    .max
                    .as_ref()
                    .map(|s| s.eval(|h| self.resolve_hash_value(h, ctx), 1e18));
                if scope == "ContextTaskTemplate"
                    || (scope.is_empty()
                        && ctx
                            .template_dynamics
                            .as_ref()
                            .is_some_and(|td| td.contains_key(&kh)))
                {
                    let cur = self.resolve_hash_value(kh, ctx);
                    let mut nxt = cur + delta;
                    if let Some(mv) = lo {
                        nxt = nxt.max(mv);
                    }
                    if let Some(mv) = hi {
                        nxt = nxt.min(mv);
                    }
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(kh, nxt);
                    } else {
                        ctx.local_dynamics.insert(kh, nxt);
                    }
                } else {
                    let targets = self.dyn_scope_entities(map, ctx);
                    for tid in targets {
                        let mod_cur = if let Some(uid) = ctx.modifier_uid {
                            if scope == "Modifier" || scope == "ContextModifier" {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.dynamic_values.get(&kh).copied())
                            } else if !matches!(
                                scope,
                                "ContextCaster" | "SummonerEntity" | "TargetEntity"
                            ) {
                                self.modifier_engine.get_modifier(uid).and_then(|m| {
                                    let owner_ok =
                                        !map.contains_key("TargetType") || tid == m.owner_id;
                                    let belongs = owner_ok
                                        && (m.dynamic_values.contains_key(&kh)
                                            || self
                                                .bundle
                                                .lookup_modifier(&m.name, &m.ability_name)
                                                .is_some_and(|def| {
                                                    def.dynamic_float_keys.contains(&kh)
                                                }));
                                    if belongs {
                                        m.dynamic_values.get(&kh).copied()
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let cur = mod_cur
                            .or_else(|| self.entity_dynamics.get_str(&tid, kh))
                            .unwrap_or_else(|| self.resolve_hash_value(kh, ctx));
                        let mut nxt = cur + delta;
                        if let Some(mv) = lo {
                            nxt = nxt.max(mv);
                        }
                        if let Some(mv) = hi {
                            nxt = nxt.min(mv);
                        }
                        self.write_dynamic_to_target(map, ctx, &tid, kh, nxt)?;
                    }
                }
                Ok(())
            }
            CT::ModifyDamageData(entries) => {
                self.task_count += 1;
                if ctx.damage_data.is_none() || entries.is_empty() {
                    return Ok(());
                }
                let n = entries.len();
                if n <= 8 {
                    let mut vals = [0.0f64; 8];
                    for (i, entry) in entries.iter().enumerate() {
                        vals[i] = entry.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                    }
                    if let Some(dd) = ctx.damage_data.as_mut() {
                        for (entry, &val) in entries.iter().zip(&vals[..n]) {
                            if let Some(slot) = dd.get_mut(entry.key.as_ref()) {
                                *slot = if entry.is_set { val } else { *slot + val };
                            } else {
                                dd.insert(entry.key.to_string(), val);
                            }
                        }
                    }
                } else {
                    let vals: Vec<f64> = entries
                        .iter()
                        .map(|entry| entry.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0))
                        .collect();
                    if let Some(dd) = ctx.damage_data.as_mut() {
                        for (entry, val) in entries.iter().zip(vals) {
                            if let Some(slot) = dd.get_mut(entry.key.as_ref()) {
                                *slot = if entry.is_set { val } else { *slot + val };
                            } else {
                                dd.insert(entry.key.to_string(), val);
                            }
                        }
                    }
                }
                Ok(())
            }
            CT::StackProperty(sp) => {
                self.task_count += 1;
                let val = sp.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                if let Some(uid) = ctx.modifier_uid {
                    let is_deferred = self.deferred_hp_sync_uids.contains(&uid);
                    let owner_opt = self
                        .modifier_engine
                        .get_modifier(uid)
                        .map(|m| m.owner_id.clone());
                    if sp.alive_only_check {
                        if let Some(oid) = owner_opt.as_deref() {
                            if oid != "__LEVEL__"
                                && oid != "__LIGHT_TEAM__"
                                && self.get_entity(oid).is_some_and(|e| e.vm_limbo_pending)
                            {
                                return Ok(());
                            }
                        }
                    }
                    let old_max = if !is_deferred && sp.is_max_hp_prop {
                        owner_opt.as_deref().map(|oid| {
                            self.calculate_entity_stat(oid, StatType::MaxHpPercent, false, None)
                        })
                    } else {
                        None
                    };
                    self.modifier_engine.stack_property(
                        uid,
                        sp.prop_name.as_ref(),
                        val,
                        sp.is_convert,
                        sp.is_refresh || ctx.stack_property_force_refresh,
                    );
                    if !is_deferred {
                        if let Some(oid) = owner_opt {
                            if sp.is_dirty_hp_ratio {
                                self.recompute_dirty_hp_ratio(&oid)?;
                            } else if sp.is_speed_override {
                                let cur_val = self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.properties.get("SpeedOverride").copied())
                                    .unwrap_or(val);
                                self.apply_speed_override_side_effect(&oid, cur_val);
                            } else if sp.is_base_speed {
                                self.recompute_countdown_base_speed(&oid);
                            }
                            if let Some(om) = old_max {
                                self.sync_entity_hp_after_max_hp_change(&oid, om, false);
                            }
                            self.check_property_changes(Some(&oid))?;
                        }
                    }
                }
                Ok(())
            }
            CT::SetModifierDynamicValue(smdv) => {
                self.task_count += 1;
                if let Some(uid) = ctx.modifier_uid {
                    let val = smdv.value.eval(|h| self.resolve_hash_value(h, ctx), 0.0);
                    let old_val = self
                        .modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| m.dynamic_values.get(&smdv.key_hash).copied())
                        .unwrap_or(0.0);
                    let new_val = match smdv.func {
                        crate::vm::ir::ModDynFunc::Add => old_val + val,
                        crate::vm::ir::ModDynFunc::Sub => old_val - val,
                        crate::vm::ir::ModDynFunc::Mul => old_val * val,
                        crate::vm::ir::ModDynFunc::MaxSet => old_val.max(val),
                        crate::vm::ir::ModDynFunc::MinSet => old_val.min(val),
                        crate::vm::ir::ModDynFunc::Set => val,
                    };
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.dynamic_values.insert(smdv.key_hash, new_val);
                    }
                    if (new_val - old_val).abs() > 1e-12 {
                        self.check_dynamic_value_changes(
                            None,
                            Some(uid),
                            smdv.key_hash,
                            old_val,
                            new_val,
                        )?;
                    }
                }
                Ok(())
            }
            CT::Raw(v) => self.execute_task(v, ctx),
        }
    }

    pub fn execute_tasks(&mut self, tasks: &[Value], ctx: &mut ExecutionContext) -> Result<(), String> {
        if self.task_depth >= 120 {
            let trace = self.task_trace.join(" -> ");
            return Err(format!("max task_depth exceeded (ab={}, muid={:?}): {}", ctx.ability_name, ctx.modifier_uid, trace));
        }
        self.task_depth += 1;
        if self.task_depth >= 100 {
            let first_t = tasks
                .first()
                .and_then(Value::as_object)
                .and_then(|m| m.get("$type"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            let mname = ctx
                .modifier_uid
                .and_then(|u| self.modifier_engine.get_modifier(u))
                .map(|m| m.name.as_str())
                .unwrap_or("");
            self.task_trace.push(format!("{}[{}|{}]", first_t, ctx.ability_name, mname));
        }
        let mut res = Ok(());
        let check_layer_hint = self.oracle.v2_modifier_oracle_enabled && tasks.len() >= 2;
        for (idx, task) in tasks.iter().enumerate() {
            if check_layer_hint && idx + 1 < tasks.len() {
                let tt = task.get("$type").and_then(Value::as_str).unwrap_or("");
                if tt == "RPG.GameCore.LoopExecuteTaskList" || tt == "RPG.GameCore.PredicateTaskList" {
                    let mut hashes = Vec::new();
                    Self::find_random_chance_written_dyn_hashes(task, &mut hashes);
                    let mut matched_hint: Option<(Vec<String>, i32)> = None;
                    for kh in hashes {
                        let mut mods = Vec::new();
                        Self::find_layer_add_mods_for_hash(&tasks[idx + 1..], kh, &mut mods);
                        if !mods.is_empty() {
                            matched_hint = Some((mods, kh));
                            break;
                        }
                    }
                    if let Some(hint) = matched_hint {
                        let prev_hint = std::mem::replace(&mut self.pending_layer_bonus_hint, Some(hint));
                        let r = self.execute_task(task, ctx);
                        self.pending_layer_bonus_hint = prev_hint;
                        if let Err(e) = r {
                            res = Err(e);
                            break;
                        }
                        continue;
                    }
                }
            }
            if let Err(e) = self.execute_task(task, ctx) {
                res = Err(e);
                break;
            }
        }
        if self.task_depth >= 100 {
            self.task_trace.pop();
        }
        self.task_depth = self.task_depth.saturating_sub(1);
        res
    }

    fn eval_predicate_task_list_chance(
        &mut self,
        pred_val: Option<&Value>,
        succ_val: Option<&Value>,
        fail_val: Option<&Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<bool, String> {
        let mut action_delay_override: Option<bool> = None;
        if !self.oracle.enemy_action_delay_deltas.is_empty() {
            if let (Some(Value::Array(succ_l)), Some(Value::Array(fail_l))) = (succ_val, fail_val) {
                if succ_l.len() == 1 && fail_l.len() == 1 {
                    if let (Some(s0), Some(f0)) = (succ_l[0].as_object(), fail_l[0].as_object()) {
                        if s0.get("$type").and_then(Value::as_str)
                            == Some("RPG.GameCore.ModifyActionDelay")
                            && f0.get("$type").and_then(Value::as_str)
                                == Some("RPG.GameCore.ModifyActionDelay")
                            && s0.get("AddNormalizedValue").is_some()
                            && f0.get("AddNormalizedValue").is_some()
                        {
                            let v_s =
                                self.eval_dynamic_value(s0.get("AddNormalizedValue"), ctx, 0.0);
                            let v_f =
                                self.eval_dynamic_value(f0.get("AddNormalizedValue"), ctx, 0.0);
                            if (v_s - v_f).abs() > 1e-6 {
                                let resolved = s0
                                    .get("TargetType")
                                    .map(|ts| resolve_target_type(self, Some(ts), ctx))
                                    .unwrap_or_default();
                                let tgt_id = resolved
                                    .into_iter()
                                    .next()
                                    .or_else(|| ctx.param_entity_id.clone())
                                    .or_else(|| ctx.modifier_owner_id.clone())
                                    .unwrap_or_default();
                                let t_uid = self
                                    .get_entity(&tgt_id)
                                    .map(|e| e.avatar_id as i32)
                                    .unwrap_or(0);
                                let spd = if t_uid != 0 {
                                    self.calculate_entity_stat(
                                        &tgt_id,
                                        StatType::Speed,
                                        false,
                                        None,
                                    )
                                } else {
                                    0.0
                                };
                                if t_uid != 0 && spd > 0.0 {
                                    let cur_av = self.current_av;
                                    for (d_av, d_uid, d_val, used) in
                                        self.oracle.enemy_action_delay_deltas.iter_mut()
                                    {
                                        if *used || *d_uid != t_uid || (cur_av - *d_av).abs() > 0.30
                                        {
                                            continue;
                                        }
                                        let obs_norm = *d_val * spd / 10000.0;
                                        let err_s = (obs_norm - v_s).abs();
                                        let err_f = (obs_norm - v_f).abs();
                                        if err_s.min(err_f) <= 2e-3 {
                                            *used = true;
                                            action_delay_override = Some(err_s <= err_f);
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(ov) = action_delay_override {
            return Ok(ov);
        }
        if self.oracle.v2_modifier_oracle_enabled
            || !self.oracle.random_chance_mod_oracle.borrow().is_empty()
        {
            let mut hint_mods = Vec::new();
            if let Some(sl) = succ_val {
                Self::collect_task_modifier_names(sl, &mut hint_mods);
            }
            let prev = std::mem::replace(&mut self.pending_chance_hint_mods, hint_mods);
            let r = eval_predicate(self, pred_val, ctx);
            self.pending_chance_hint_mods = prev;
            return r;
        }
        eval_predicate(self, pred_val, ctx)
    }

    fn check_skipped_random_config_oracle(
        &mut self,
        taken: &[Value],
        skipped: &[Value],
        caster_id: &str,
    ) {
        for sk in skipped {
            let Some(sk_obj) = sk.as_object() else {
                continue;
            };
            if sk_obj.get("$type").and_then(Value::as_str) != Some("RPG.GameCore.RandomConfig") {
                continue;
            }
            let Some(Value::Array(rc_tlist)) = sk_obj.get("TaskList") else {
                continue;
            };
            let mut matched_idx: Option<usize> = None;
            for (idx, rc_item) in rc_tlist.iter().enumerate() {
                let matches = (taken.len() == 1 && rc_item == &taken[0])
                    || rc_item
                        .as_array()
                        .is_some_and(|arr| arr.as_slice() == taken);
                if matches {
                    matched_idx = Some(idx);
                    break;
                }
            }
            if let Some(midx) = matched_idx {
                self.skip_random_config_oracle(caster_id, midx);
                break;
            }
        }
    }

    fn exec_set_dynamic_value_by_add_value(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let mut dk_val: Option<&Value> = None;
        let mut k_val: Option<&Value> = None;
        let mut add_val: Option<&Value> = None;
        let mut val_v: Option<&Value> = None;
        let mut min_v: Option<&Value> = None;
        let mut max_v: Option<&Value> = None;
        let mut scope = "";
        for (k, v) in map {
            let kb = k.as_bytes();
            match (kb.len(), kb.first().copied()) {
                (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                (8, Some(b'A')) if kb == b"AddValue" => add_val = Some(v),
                (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                (3, Some(b'M')) if kb == b"Min" => min_v = Some(v),
                (3, Some(b'M')) if kb == b"Max" => max_v = Some(v),
                (12, Some(b'C')) if kb == b"ContextScope" => scope = v.as_str().unwrap_or(""),
                _ => {}
            }
        }
        let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
        let delta = self.eval_dynamic_value(add_val.or(val_v), ctx, 0.0);
        let lo = min_v.map(|v| self.eval_dynamic_value(Some(v), ctx, -1e18));
        let hi = max_v.map(|v| self.eval_dynamic_value(Some(v), ctx, 1e18));
        if scope == "ContextTaskTemplate"
            || (scope.is_empty()
                && ctx
                    .template_dynamics
                    .as_ref()
                    .is_some_and(|td| td.contains_key(&kh)))
        {
            let cur = self.resolve_hash_value(kh, ctx);
            let mut nxt = cur + delta;
            if let Some(mv) = lo {
                nxt = nxt.max(mv);
            }
            if let Some(mv) = hi {
                nxt = nxt.min(mv);
            }
            if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                td.insert(kh, nxt);
            } else {
                ctx.local_dynamics.insert(kh, nxt);
            }
        } else {
            let targets = self.dyn_scope_entities(map, ctx);
            for tid in targets {
                let mod_cur = if let Some(uid) = ctx.modifier_uid {
                    if scope == "Modifier" || scope == "ContextModifier" {
                        self.modifier_engine
                            .get_modifier(uid)
                            .and_then(|m| m.dynamic_values.get(&kh).copied())
                    } else if !matches!(
                        scope,
                        "ContextCaster" | "SummonerEntity" | "TargetEntity"
                    ) {
                        self.modifier_engine.get_modifier(uid).and_then(|m| {
                            let owner_ok = !map.contains_key("TargetType") || tid == m.owner_id;
                            let belongs = owner_ok
                                && (m.dynamic_values.contains_key(&kh)
                                    || self
                                        .bundle
                                        .lookup_modifier(&m.name, &m.ability_name)
                                        .is_some_and(|def| def.dynamic_float_keys.contains(&kh)));
                            if belongs {
                                m.dynamic_values.get(&kh).copied()
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                let cur = mod_cur
                    .or_else(|| self.entity_dynamics.get_str(&tid, kh))
                    .unwrap_or_else(|| self.resolve_hash_value(kh, ctx));
                let mut nxt = cur + delta;
                if let Some(mv) = lo {
                    nxt = nxt.max(mv);
                }
                if let Some(mv) = hi {
                    nxt = nxt.min(mv);
                }
                self.write_dynamic_to_target(map, ctx, &tid, kh, nxt)?;
            }
        }
        Ok(())
    }

    pub fn execute_task(&mut self, task: &Value, ctx: &mut ExecutionContext) -> Result<(), String> {
        let Some(map) = task.as_object() else {
            return Ok(());
        };
        let t = if let Some((k, v)) = map.iter().next() {
            let kb = k.as_bytes();
            if kb.len() == 5 && kb == b"$type" {
                v.as_str().unwrap_or("")
            } else {
                map.get("$type").and_then(Value::as_str).unwrap_or("")
            }
        } else {
            ""
        };
        if t.is_empty() {
            return Ok(());
        }
        self.task_count += 1;
        let short_t = t.strip_prefix("RPG.GameCore.").unwrap_or(t);
        if let Some(tag) = crate::vm::ir::TaskOpTag::from_type_str(short_t) {
            use crate::vm::ir::TaskOpTag as T;
            match tag {
                T::SequenceConfig | T::ApplyOperation => {
                    if let Some(Value::Array(list)) = map.get("TaskList") {
                        self.execute_tasks(list, ctx)?;
                    }
                    return Ok(());
                }
                T::IncludeTaskListTemplate | T::IncludeGlobalTaskListTemplate => {
                    self.exec_include_template(map, ctx)?;
                    return Ok(());
                }
                T::DamageByAttackProperty => {
                    self.exec_damage_by_attack_property(map, ctx)?;
                    return Ok(());
                }
                T::PredicateTaskList => {
                    self.sync_views_fast();
                    let mut pred_val: Option<&Value> = None;
                    let mut succ_val: Option<&Value> = None;
                    let mut fail_val: Option<&Value> = None;
                    for (k, v) in map {
                        let kb = k.as_bytes();
                        match (kb.len(), kb.first().copied()) {
                            (9, Some(b'P')) if kb == b"Predicate" => pred_val = Some(v),
                            (15, Some(b'S')) if kb == b"SuccessTaskList" => succ_val = Some(v),
                            (14, Some(b'F')) if kb == b"FailedTaskList" => fail_val = Some(v),
                            _ => {}
                        }
                    }
                    let oracle_check_chance = !self.oracle.enemy_action_delay_deltas.is_empty()
                        || self.oracle.v2_modifier_oracle_enabled
                        || !self.oracle.random_chance_mod_oracle.borrow().is_empty();
                    let is_random_chance = oracle_check_chance
                        && pred_val
                            .and_then(|p| p.get("$type"))
                            .and_then(Value::as_str)
                            == Some("RPG.GameCore.ByRandomChance");
                    let passed = if !oracle_check_chance {
                        eval_predicate(self, pred_val, ctx)?
                    } else if is_random_chance {
                        self.eval_predicate_task_list_chance(pred_val, succ_val, fail_val, ctx)?
                    } else {
                        eval_predicate(self, pred_val, ctx)?
                    };
                    let (taken_val, skipped_val) = if passed {
                        (succ_val, fail_val)
                    } else {
                        (fail_val, succ_val)
                    };
                    if !self.oracle.random_config_oracle.borrow().is_empty() {
                        if let (Some(Value::Array(taken)), Some(Value::Array(skipped))) =
                            (taken_val, skipped_val)
                        {
                            if !taken.is_empty() && !skipped.is_empty() {
                                self.check_skipped_random_config_oracle(taken, skipped, &ctx.caster_id);
                            }
                        }
                    }
                    if let Some(Value::Array(list)) = taken_val {
                        self.execute_tasks(list, ctx)?;
                    }
                    return Ok(());
                }
                T::SetDynamicValue => {
                    self.sync_views_fast();
                    let mut dk_val: Option<&Value> = None;
                    let mut k_val: Option<&Value> = None;
                    let mut val_v: Option<&Value> = None;
                    let mut rv_val: Option<&Value> = None;
                    for (k, v) in map {
                        let kb = k.as_bytes();
                        match (kb.len(), kb.first().copied()) {
                            (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                            (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                            (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                            (10, Some(b'R')) if kb == b"ResetValue" => rv_val = Some(v),
                            _ => {}
                        }
                    }
                    let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
                    let mut val = self.eval_dynamic_value(val_v.or(rv_val), ctx, 0.0);
                    if val < 0.0 && !self.non_negative_dynamics.is_empty() {
                        if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                            if self.non_negative_dynamics.contains(&(tid, kh)) {
                                val = 0.0;
                            }
                        }
                    }
                    self.write_dynamic_scoped(map, ctx, kh, val)?;
                    return Ok(());
                }
                T::SetDynamicValueByAddValue => {
                    self.sync_views_fast();
                    return self.exec_set_dynamic_value_by_add_value(map, ctx);
                }
            }
        }
        let stb = short_t.as_bytes();
        // Ultra-hot task fast-path dispatch via (len, first_byte) to avoid linear string compares.
        match (stb.len(), stb.first().copied()) {
            (17, Some(b'P')) if stb == b"PredicateTaskList" => {
                self.sync_views_fast();
                let mut pred_val: Option<&Value> = None;
                let mut succ_val: Option<&Value> = None;
                let mut fail_val: Option<&Value> = None;
                for (k, v) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (9, Some(b'P')) if kb == b"Predicate" => pred_val = Some(v),
                        (15, Some(b'S')) if kb == b"SuccessTaskList" => succ_val = Some(v),
                        (14, Some(b'F')) if kb == b"FailedTaskList" => fail_val = Some(v),
                        _ => {}
                    }
                }
                let oracle_check_chance = !self.oracle.enemy_action_delay_deltas.is_empty()
                    || self.oracle.v2_modifier_oracle_enabled
                    || !self.oracle.random_chance_mod_oracle.borrow().is_empty();
                let is_random_chance = oracle_check_chance
                    && pred_val
                        .and_then(|p| p.get("$type"))
                        .and_then(Value::as_str)
                        == Some("RPG.GameCore.ByRandomChance");
                let mut action_delay_override: Option<bool> = None;
                if is_random_chance && !self.oracle.enemy_action_delay_deltas.is_empty() {
                    if let (Some(Value::Array(succ_l)), Some(Value::Array(fail_l))) =
                        (succ_val, fail_val)
                    {
                        if succ_l.len() == 1 && fail_l.len() == 1 {
                            if let (Some(s0), Some(f0)) = (succ_l[0].as_object(), fail_l[0].as_object()) {
                                if s0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && f0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && s0.get("AddNormalizedValue").is_some()
                                    && f0.get("AddNormalizedValue").is_some()
                                {
                                    let v_s = self.eval_dynamic_value(s0.get("AddNormalizedValue"), ctx, 0.0);
                                    let v_f = self.eval_dynamic_value(f0.get("AddNormalizedValue"), ctx, 0.0);
                                    if (v_s - v_f).abs() > 1e-6 {
                                        let resolved = s0
                                            .get("TargetType")
                                            .map(|ts| resolve_target_type(self, Some(ts), ctx))
                                            .unwrap_or_default();
                                        let tgt_id = resolved
                                            .into_iter()
                                            .next()
                                            .or_else(|| ctx.param_entity_id.clone())
                                            .or_else(|| ctx.modifier_owner_id.clone())
                                            .unwrap_or_default();
                                        let t_uid = self
                                            .get_entity(&tgt_id)
                                            .map(|e| e.avatar_id as i32)
                                            .unwrap_or(0);
                                        let spd = if t_uid != 0 {
                                            self.calculate_entity_stat(&tgt_id, StatType::Speed, false, None)
                                        } else {
                                            0.0
                                        };
                                        if t_uid != 0 && spd > 0.0 {
                                            let cur_av = self.current_av;
                                            for (d_av, d_uid, d_val, used) in self.oracle.enemy_action_delay_deltas.iter_mut() {
                                                if *used || *d_uid != t_uid || (cur_av - *d_av).abs() > 0.30 {
                                                    continue;
                                                }
                                                let obs_norm = *d_val * spd / 10000.0;
                                                let err_s = (obs_norm - v_s).abs();
                                                let err_f = (obs_norm - v_f).abs();
                                                if err_s.min(err_f) <= 2e-3 {
                                                    *used = true;
                                                    action_delay_override = Some(err_s <= err_f);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let passed = if let Some(ov) = action_delay_override {
                    ov
                } else if (self.oracle.v2_modifier_oracle_enabled
                    || !self.oracle.random_chance_mod_oracle.borrow().is_empty())
                    && is_random_chance
                {
                    let mut hint_mods = Vec::new();
                    if let Some(sl) = succ_val {
                        Self::collect_task_modifier_names(sl, &mut hint_mods);
                    }
                    let prev = std::mem::replace(&mut self.pending_chance_hint_mods, hint_mods);
                    let r = eval_predicate(self, pred_val, ctx);
                    self.pending_chance_hint_mods = prev;
                    r?
                } else {
                    eval_predicate(self, pred_val, ctx)?
                };
                let (taken_val, skipped_val) = if passed {
                    (succ_val, fail_val)
                } else {
                    (fail_val, succ_val)
                };
                if !self.oracle.random_config_oracle.borrow().is_empty() {
                    if let (Some(Value::Array(taken)), Some(Value::Array(skipped))) =
                        (taken_val, skipped_val)
                    {
                        if !taken.is_empty() && !skipped.is_empty() {
                            for sk in skipped {
                                let Some(sk_obj) = sk.as_object() else {
                                    continue;
                                };
                                if sk_obj.get("$type").and_then(Value::as_str)
                                    != Some("RPG.GameCore.RandomConfig")
                                {
                                    continue;
                                };
                                let Some(Value::Array(rc_tlist)) = sk_obj.get("TaskList") else {
                                    continue;
                                };
                                let mut matched_idx: Option<usize> = None;
                                for (idx, rc_item) in rc_tlist.iter().enumerate() {
                                    let matches = (taken.len() == 1 && rc_item == &taken[0])
                                        || rc_item
                                            .as_array()
                                            .is_some_and(|arr| arr.as_slice() == taken.as_slice());
                                    if matches {
                                        matched_idx = Some(idx);
                                        break;
                                    }
                                }
                                if let Some(midx) = matched_idx {
                                    self.skip_random_config_oracle(&ctx.caster_id, midx);
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some(Value::Array(list)) = taken_val {
                    self.execute_tasks(list, ctx)?;
                }
                return Ok(());
            }
            (15, Some(b'S')) if stb == b"SetDynamicValue" => {
                self.sync_views_fast();
                let mut dk_val: Option<&Value> = None;
                let mut k_val: Option<&Value> = None;
                let mut val_v: Option<&Value> = None;
                let mut rv_val: Option<&Value> = None;
                for (k, v) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                        (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                        (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                        (10, Some(b'R')) if kb == b"ResetValue" => rv_val = Some(v),
                        _ => {}
                    }
                }
                let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
                let mut val = self.eval_dynamic_value(val_v.or(rv_val), ctx, 0.0);
                if val < 0.0 && !self.non_negative_dynamics.is_empty() {
                    if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                        if self.non_negative_dynamics.contains(&(tid, kh)) {
                            val = 0.0;
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, val)?;
                return Ok(());
            }
            (25, Some(b'S')) if stb == b"SetDynamicValueByAddValue" => {
                self.sync_views_fast();
                let mut dk_val: Option<&Value> = None;
                let mut k_val: Option<&Value> = None;
                let mut add_val: Option<&Value> = None;
                let mut val_v: Option<&Value> = None;
                let mut min_v: Option<&Value> = None;
                let mut max_v: Option<&Value> = None;
                let mut scope = "";
                for (k, v) in map {
                    let kb = k.as_bytes();
                    match (kb.len(), kb.first().copied()) {
                        (10, Some(b'D')) if kb == b"DynamicKey" => dk_val = Some(v),
                        (3, Some(b'K')) if kb == b"Key" => k_val = Some(v),
                        (8, Some(b'A')) if kb == b"AddValue" => add_val = Some(v),
                        (5, Some(b'V')) if kb == b"Value" => val_v = Some(v),
                        (3, Some(b'M')) if kb == b"Min" => min_v = Some(v),
                        (3, Some(b'M')) if kb == b"Max" => max_v = Some(v),
                        (12, Some(b'C')) if kb == b"ContextScope" => {
                            scope = v.as_str().unwrap_or("")
                        }
                        _ => {}
                    }
                }
                let kh = dk_val.or(k_val).and_then(parse_hash_from_value).unwrap_or(0);
                let delta = self.eval_dynamic_value(add_val.or(val_v), ctx, 0.0);
                let lo = min_v.map(|v| self.eval_dynamic_value(Some(v), ctx, -1e18));
                let hi = max_v.map(|v| self.eval_dynamic_value(Some(v), ctx, 1e18));
                if scope == "ContextTaskTemplate"
                    || (scope.is_empty()
                        && ctx
                            .template_dynamics
                            .as_ref()
                            .is_some_and(|td| td.contains_key(&kh)))
                {
                    let cur = self.resolve_hash_value(kh, ctx);
                    let mut nxt = cur + delta;
                    if let Some(mv) = lo {
                        nxt = nxt.max(mv);
                    }
                    if let Some(mv) = hi {
                        nxt = nxt.min(mv);
                    }
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(kh, nxt);
                    } else {
                        ctx.local_dynamics.insert(kh, nxt);
                    }
                } else {
                    let targets = self.dyn_scope_entities(map, ctx);
                    for tid in targets {
                        let mod_cur = if let Some(uid) = ctx.modifier_uid {
                            if scope == "Modifier" || scope == "ContextModifier" {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .and_then(|m| m.dynamic_values.get(&kh).copied())
                            } else if !matches!(
                                scope,
                                "ContextCaster" | "SummonerEntity" | "TargetEntity"
                            ) {
                                self.modifier_engine.get_modifier(uid).and_then(|m| {
                                    let owner_ok =
                                        !map.contains_key("TargetType") || tid == m.owner_id;
                                    let belongs = owner_ok
                                        && (m.dynamic_values.contains_key(&kh)
                                            || self
                                                .bundle
                                                .lookup_modifier(&m.name, &m.ability_name)
                                                .is_some_and(|def| {
                                                    def.dynamic_float_keys.contains(&kh)
                                                }));
                                    if belongs {
                                        m.dynamic_values.get(&kh).copied()
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let cur = mod_cur
                            .or_else(|| self.entity_dynamics.get_str(&tid, kh))
                            .unwrap_or_else(|| self.resolve_hash_value(kh, ctx));
                        let mut nxt = cur + delta;
                        if let Some(mv) = lo {
                            nxt = nxt.max(mv);
                        }
                        if let Some(mv) = hi {
                            nxt = nxt.min(mv);
                        }
                        self.write_dynamic_to_target(map, ctx, &tid, kh, nxt)?;
                    }
                }
                return Ok(());
            }
            (14, Some(b'S')) if stb == b"SequenceConfig" => {
                if let Some(Value::Array(list)) = map.get("TaskList") {
                    self.execute_tasks(list, ctx)?;
                }
                return Ok(());
            }
            (14, Some(b'A')) if stb == b"ApplyOperation" => {
                if let Some(Value::Array(list)) = map.get("TaskList") {
                    self.execute_tasks(list, ctx)?;
                }
                return Ok(());
            }
            (23, Some(b'I')) if stb == b"IncludeTaskListTemplate" => {
                self.exec_include_template(map, ctx)?;
                return Ok(());
            }
            (29, Some(b'I')) if stb == b"IncludeGlobalTaskListTemplate" => {
                self.exec_include_template(map, ctx)?;
                return Ok(());
            }
            (22, Some(b'D')) if stb == b"DamageByAttackProperty" => {
                self.exec_damage_by_attack_property(map, ctx)?;
                return Ok(());
            }
            _ => {}
        }

        match short_t {
            // ==================== Control Flow ====================
            "SequenceConfig" | "ApplyOperation" => {
                if let Some(Value::Array(list)) = map.get("TaskList") {
                    self.execute_tasks(list, ctx)?;
                }
            }
            "PerformDelayExecute" => {
                let tlist = map
                    .get("PerformTaskList")
                    .or_else(|| map.get("TaskList"))
                    .and_then(Value::as_array)
                    .cloned();
                if let Some(list) = tlist {
                    if let Some(tt_spec) = map.get("TargetType") {
                        self.sync_views_fast();
                        let targets = resolve_target_type(self, Some(tt_spec), ctx);
                        for tid in targets {
                            let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                            ctx.param_entity_stack.push(prev_p1.clone());
                            let prev_at = std::mem::replace(&mut ctx.ability_target_ids, vec![tid]);
                            let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                            let saved_td = ctx.template_dynamics.clone();
                            let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                            let r = self.execute_tasks(&list, ctx);
                            ctx.param_entity_stack.pop();
                            ctx.param_entity_id = prev_p1;
                            ctx.ability_target_ids = prev_at;
                            if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                            ctx.template_dynamics = saved_td;
                            if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                            r?;
                        }
                    } else {
                        self.execute_tasks(&list, ctx)?;
                    }
                }
            }
            "RandomConfig" => {
                if let Some(Value::Array(tlist)) = map.get("TaskList") {
                    if !tlist.is_empty() {
                        let mut best_idx = 0usize;
                        let mut picked_branch: Option<usize> = None;
                        if self.oracle.aha_active
                            && ctx.caster_id == self.oracle.aha_be_name
                            && ctx.ability_name.starts_with("BattleEventAbility_Elation_00_Skill41")
                            && self.oracle.aha_bounce_cursor < self.oracle.aha_bounces.len()
                        {
                            let item = self.oracle.aha_bounces[self.oracle.aha_bounce_cursor].clone();
                            let br = if item.0 == "light" { 0usize } else { 1usize };
                            if br < tlist.len() {
                                self.oracle.aha_bounce_cursor += 1;
                                *self.oracle.aha_current_bounce.borrow_mut() = Some(item);
                                picked_branch = Some(br);
                            }
                        }
                        if picked_branch.is_none() {
                            picked_branch = self.pick_random_config_oracle(&ctx.caster_id, tlist.len());
                        }
                        if picked_branch.is_none() {
                            picked_branch = self.pick_v2_random_config_branch(ctx, tlist);
                        }
                        if let Some(oracle_idx) = picked_branch {
                            best_idx = oracle_idx;
                        } else if let Some(Value::Array(odds)) = map.get("OddsList") {
                            let n = odds.len().min(tlist.len());
                            if self.free_run_rng_seed.is_some() {
                                let mut weights: Vec<f64> = Vec::with_capacity(n);
                                let mut sum_w = 0.0_f64;
                                for i in 0..n {
                                    let w = self.eval_dynamic_value(Some(&odds[i]), ctx, 0.0).max(0.0);
                                    weights.push(w);
                                    sum_w += w;
                                }
                                if sum_w > 0.0 {
                                    let mut r = self.next_rng_f64() * sum_w;
                                    let mut picked = n.saturating_sub(1);
                                    for (i, w) in weights.iter().enumerate() {
                                        if *w <= 0.0 {
                                            continue;
                                        }
                                        if r < *w {
                                            picked = i;
                                            break;
                                        }
                                        r -= *w;
                                    }
                                    best_idx = picked;
                                }
                            } else {
                                let mut best_w = 0.0_f64;
                                let mut any_pos = false;
                                for i in 0..n {
                                    let w = self.eval_dynamic_value(Some(&odds[i]), ctx, 0.0);
                                    if w > 0.0 && (!any_pos || w > best_w) {
                                        any_pos = true;
                                        best_w = w;
                                        best_idx = i;
                                    }
                                }
                            }
                        }
                        match &tlist[best_idx] {
                            Value::Object(_) => self.execute_task(&tlist[best_idx], ctx)?,
                            Value::Array(arr) => self.execute_tasks(arr, ctx)?,
                            _ => {}
                        }
                    }
                }
            }
            "PredicateTaskList" => {
                self.sync_views_fast();
                let pred_val = map.get("Predicate");
                let succ_val = map.get("SuccessTaskList");
                let fail_val = map.get("FailedTaskList");
                let is_random_chance = pred_val
                    .and_then(|p| p.get("$type"))
                    .and_then(Value::as_str)
                    == Some("RPG.GameCore.ByRandomChance");
                let mut action_delay_override: Option<bool> = None;
                if is_random_chance && !self.oracle.enemy_action_delay_deltas.is_empty() {
                    if let (Some(Value::Array(succ_l)), Some(Value::Array(fail_l))) =
                        (succ_val, fail_val)
                    {
                        if succ_l.len() == 1 && fail_l.len() == 1 {
                            if let (Some(s0), Some(f0)) = (succ_l[0].as_object(), fail_l[0].as_object()) {
                                if s0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && f0.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.ModifyActionDelay")
                                    && s0.get("AddNormalizedValue").is_some()
                                    && f0.get("AddNormalizedValue").is_some()
                                {
                                    let v_s = self.eval_dynamic_value(s0.get("AddNormalizedValue"), ctx, 0.0);
                                    let v_f = self.eval_dynamic_value(f0.get("AddNormalizedValue"), ctx, 0.0);
                                    if (v_s - v_f).abs() > 1e-6 {
                                        let resolved = s0
                                            .get("TargetType")
                                            .map(|ts| resolve_target_type(self, Some(ts), ctx))
                                            .unwrap_or_default();
                                        let tgt_id = resolved
                                            .into_iter()
                                            .next()
                                            .or_else(|| ctx.param_entity_id.clone())
                                            .or_else(|| ctx.modifier_owner_id.clone())
                                            .unwrap_or_default();
                                        let t_uid = self
                                            .get_entity(&tgt_id)
                                            .map(|e| e.avatar_id as i32)
                                            .unwrap_or(0);
                                        let spd = if t_uid != 0 {
                                            self.calculate_entity_stat(&tgt_id, StatType::Speed, false, None)
                                        } else {
                                            0.0
                                        };
                                        if t_uid != 0 && spd > 0.0 {
                                            let cur_av = self.current_av;
                                            for (d_av, d_uid, d_val, used) in self.oracle.enemy_action_delay_deltas.iter_mut() {
                                                if *used || *d_uid != t_uid || (cur_av - *d_av).abs() > 0.30 {
                                                    continue;
                                                }
                                                let obs_norm = *d_val * spd / 10000.0;
                                                let err_s = (obs_norm - v_s).abs();
                                                let err_f = (obs_norm - v_f).abs();
                                                if err_s.min(err_f) <= 2e-3 {
                                                    *used = true;
                                                    action_delay_override = Some(err_s <= err_f);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let passed = if let Some(ov) = action_delay_override {
                    ov
                } else if (self.oracle.v2_modifier_oracle_enabled
                    || !self.oracle.random_chance_mod_oracle.borrow().is_empty())
                    && is_random_chance
                {
                    let mut hint_mods = Vec::new();
                    if let Some(sl) = succ_val {
                        Self::collect_task_modifier_names(sl, &mut hint_mods);
                    }
                    let prev = std::mem::replace(&mut self.pending_chance_hint_mods, hint_mods);
                    let r = eval_predicate(self, pred_val, ctx);
                    self.pending_chance_hint_mods = prev;
                    r?
                } else {
                    eval_predicate(self, pred_val, ctx)?
                };
                let (taken_val, skipped_val) = if passed {
                    (succ_val, fail_val)
                } else {
                    (fail_val, succ_val)
                };
                if let (Some(Value::Array(taken)), Some(Value::Array(skipped))) =
                    (taken_val, skipped_val)
                {
                    if !taken.is_empty() && !skipped.is_empty() {
                        for sk in skipped {
                            let Some(sk_obj) = sk.as_object() else {
                                continue;
                            };
                            if sk_obj.get("$type").and_then(Value::as_str)
                                != Some("RPG.GameCore.RandomConfig")
                            {
                                continue;
                            }
                            let Some(Value::Array(rc_tlist)) = sk_obj.get("TaskList") else {
                                continue;
                            };
                            let mut matched_idx: Option<usize> = None;
                            for (idx, rc_item) in rc_tlist.iter().enumerate() {
                                let matches = (taken.len() == 1 && rc_item == &taken[0])
                                    || rc_item
                                        .as_array()
                                        .is_some_and(|arr| arr.as_slice() == taken.as_slice());
                                if matches {
                                    matched_idx = Some(idx);
                                    break;
                                }
                            }
                            if let Some(midx) = matched_idx {
                                self.skip_random_config_oracle(&ctx.caster_id, midx);
                                break;
                            }
                        }
                    }
                }
                if let Some(Value::Array(list)) = taken_val {
                    self.execute_tasks(list, ctx)?;
                }
            }
            "SwitchCase" => {
                self.sync_views_fast();
                if let Some(Value::Array(cases)) = map.get("TaskList") {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            if eval_predicate(self, cm.get("Predicate"), ctx)? {
                                if let Some(Value::Array(tl)) = cm.get("SuccessTaskList").or_else(|| cm.get("TaskList")) {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                break;
                            }
                        }
                    }
                }
            }
            "SwitchCaseByDynamicValue" => {
                let val = if let Some(sw) = map.get("Switch").or_else(|| map.get("DynamicValue")) {
                    self.eval_dynamic_value(Some(sw), ctx, 0.0)
                } else if let Some(dk) = map.get("DynamicKey").and_then(parse_hash_from_value) {
                    self.resolve_hash_value(dk, ctx)
                } else {
                    0.0
                };
                let cmp_type = map
                    .get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal");
                let mut matched = false;
                let cases = map
                    .get("CaseTaskList")
                    .or_else(|| map.get("CaseList"))
                    .or_else(|| map.get("Cases"));
                if let Some(Value::Array(cases)) = cases {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            let cv = self.eval_dynamic_value(
                                cm.get("Case").or_else(|| cm.get("Value")),
                                ctx,
                                f64::NAN,
                            );
                            let case_cmp = cm
                                .get("CompareType")
                                .and_then(Value::as_str)
                                .unwrap_or(cmp_type);
                            if !cv.is_nan() && compare_values(val, cv, case_cmp)? {
                                if let Some(Value::Array(tl)) = cm.get("TaskList") {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                if !matched {
                    if let Some(Value::Array(def_tl)) = map.get("DefaultTaskList") {
                        self.execute_tasks(def_tl, ctx)?;
                    }
                }
            }
            "SwitchCaseByTeammateCount" => {
                self.sync_views_fast();
                let caster_is_enemy = self
                    .get_entity(&ctx.caster_id)
                    .is_some_and(|e| e.is_enemy);
                let count = self
                    .entities
                    .iter()
                    .filter(|e| {
                        e.is_enemy == caster_is_enemy
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                            && !e.is_stage_controller
                            && !e.is_battle_event
                            && !e.is_countdown
                    })
                    .count() as f64;
                let cmp_type = map
                    .get("CompareType")
                    .and_then(Value::as_str)
                    .unwrap_or("Equal");
                let mut matched = false;
                let cases = map
                    .get("CaseTaskList")
                    .or_else(|| map.get("CaseList"))
                    .or_else(|| map.get("Cases"));
                if let Some(Value::Array(cases)) = cases {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            let cv = self.eval_dynamic_value(
                                cm.get("Case")
                                    .or_else(|| cm.get("Count"))
                                    .or_else(|| cm.get("Value")),
                                ctx,
                                f64::NAN,
                            );
                            let case_cmp = cm
                                .get("CompareType")
                                .and_then(Value::as_str)
                                .unwrap_or(cmp_type);
                            if !cv.is_nan() && compare_values(count, cv, case_cmp)? {
                                if let Some(Value::Array(tl)) = cm.get("TaskList") {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                if !matched {
                    if let Some(Value::Array(def_tl)) = map.get("DefaultTaskList") {
                        self.execute_tasks(def_tl, ctx)?;
                    }
                }
            }
            "SwitchCaseByAttackDamageType" => {
                let raw_elem = ctx
                    .damage_meta
                    .as_ref()
                    .and_then(|m| m.get("Element"))
                    .cloned()
                    .unwrap_or_else(|| {
                        self.get_entity(&ctx.caster_id)
                            .map(|e| e.element.clone())
                            .unwrap_or_default()
                    });
                let norm_cur = normalize_element(&raw_elem);
                let mut matched = false;
                let cases = map
                    .get("CaseTaskList")
                    .or_else(|| map.get("CaseList"))
                    .or_else(|| map.get("Cases"));
                if let Some(Value::Array(cases)) = cases {
                    for c in cases {
                        if let Some(cm) = c.as_object() {
                            let case_dt = cm
                                .get("DamageType")
                                .or_else(|| cm.get("Case"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !case_dt.is_empty() && normalize_element(case_dt) == norm_cur {
                                if let Some(Value::Array(tl)) = cm.get("TaskList") {
                                    self.execute_tasks(tl, ctx)?;
                                }
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                if !matched {
                    if let Some(Value::Array(def_tl)) = map.get("DefaultTaskList") {
                        self.execute_tasks(def_tl, ctx)?;
                    }
                }
            }
            "LoopExecuteTaskList"
            | "LoopExecuteTaskListWithInterval" => {
                let count = self
                    .eval_dynamic_value(
                        map.get("MaxLoopCount")
                            .or_else(|| map.get("LoopCount"))
                            .or_else(|| map.get("Count")),
                        ctx,
                        1.0,
                    )
                    .round_ties_even()
                    .max(0.0) as usize;
                let count = count.min(256);
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for _ in 0..count {
                        self.execute_tasks(tl, ctx)?;
                    }
                }
            }
            "ConditionLoopExecuteTaskList"
            | "ConditionLoopExecuteTaskListWithInterval" => {
                let max_iter = self
                    .eval_dynamic_value(map.get("MaxLoopCount"), ctx, 64.0)
                    .round_ties_even()
                    .clamp(1.0, 256.0) as usize;
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for _ in 0..max_iter {
                        self.sync_views_fast();
                        if !eval_predicate(self, map.get("Predicate"), ctx)? {
                            break;
                        }
                        self.execute_tasks(tl, ctx)?;
                    }
                }
            }
            "Retarget" | "GLOABNLLLEL" => {
                let mut use_ctx_opt: Option<ExecutionContext> = None;
                let req_limbo = map
                    .get("IncludeLimbo")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let is_random_retarget = map
                    .get("ByRandom")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut matched = if req_limbo && !is_random_retarget && !self.include_limbo {
                    let prev_limbo = self.include_limbo;
                    let prev_phase_limbo = self.include_phase_limbo;
                    self.include_limbo = true;
                    self.include_phase_limbo = true;
                    let res = self.resolve_retarget_matches(map, ctx);
                    self.include_limbo = prev_limbo;
                    self.include_phase_limbo = prev_phase_limbo;
                    res?
                } else {
                    self.resolve_retarget_matches(map, ctx)?
                };
                if matched.is_empty() && req_limbo && !self.include_limbo {
                    let prev_limbo = self.include_limbo;
                    let prev_phase_limbo = self.include_phase_limbo;
                    self.include_limbo = true;
                    self.include_phase_limbo = true;
                    let mut retry_ctx = ctx.clone();
                    if let Some(spec) = retry_ctx.template_param_target_spec.clone() {
                        if retry_ctx.template_param_targets.is_empty() {
                            self.sync_views_fast();
                            let refetched = resolve_target_type(self, Some(spec.as_ref()), &retry_ctx);
                            if !refetched.is_empty() {
                                retry_ctx.template_param_targets = refetched;
                            }
                        }
                    }
                    let retry_res = self.resolve_retarget_matches(map, &mut retry_ctx);
                    self.include_limbo = prev_limbo;
                    self.include_phase_limbo = prev_phase_limbo;
                    matched = retry_res?;
                    use_ctx_opt = Some(retry_ctx);
                }
                if matched.is_empty() {
                    if let Some(Value::Array(fail_tl)) = map.get("FailedTaskList") {
                        if let Some(ref mut uctx) = use_ctx_opt {
                            self.execute_tasks(fail_tl, uctx)?;
                            if uctx.damage_data.is_some() {
                                ctx.damage_data = uctx.damage_data.take();
                            }
                            if uctx.heal_data.is_some() {
                                ctx.heal_data = uctx.heal_data.take();
                            }
                        } else {
                            self.execute_tasks(fail_tl, ctx)?;
                        }
                    }
                } else if let Some(Value::Array(tl)) = map.get("TaskList") {
                    let use_ready_batch = matched.len() > 1 && !self.in_retarget_ready_batch;
                    if use_ready_batch {
                        self.in_retarget_ready_batch = true;
                        self.retarget_deferred_ready.clear();
                    }
                    let mut shared_set_delay_batch =
                        std::mem::take(&mut ctx.set_delay_zero_batch);
                    let mut shared_set_delay_prev_av =
                        std::mem::take(&mut ctx.set_delay_zero_prev_av);
                    let mut loop_res: Result<(), String> = Ok(());
                    for tid in matched {
                        if let Some(ref mut uctx) = use_ctx_opt {
                            let prev_p1 = std::mem::replace(&mut uctx.param_entity_id, Some(tid.clone()));
                            uctx.param_entity_stack.push(prev_p1.clone());
                            let prev_at = std::mem::replace(&mut uctx.ability_target_ids, vec![tid]);
                            uctx.set_delay_zero_batch = std::mem::take(&mut shared_set_delay_batch);
                            uctx.set_delay_zero_prev_av = std::mem::take(&mut shared_set_delay_prev_av);
                            let saved_td = uctx.template_dynamics.clone();
                            let saved_cs = if uctx.custom_strings.is_empty() { None } else { Some(uctx.custom_strings.clone()) };
                            let res = self.execute_tasks(tl, uctx);
                            shared_set_delay_batch = std::mem::take(&mut uctx.set_delay_zero_batch);
                            shared_set_delay_prev_av = std::mem::take(&mut uctx.set_delay_zero_prev_av);
                            uctx.param_entity_stack.pop();
                            uctx.param_entity_id = prev_p1;
                            uctx.ability_target_ids = prev_at;
                            uctx.template_dynamics = saved_td;
                            if let Some(p) = saved_cs { uctx.custom_strings = p; } else if !uctx.custom_strings.is_empty() { uctx.custom_strings.clear(); }
                            if let Err(e) = res {
                                loop_res = Err(e);
                                break;
                            }
                            if uctx.damage_data.is_some() {
                                ctx.damage_data = uctx.damage_data.take();
                            }
                            if uctx.heal_data.is_some() {
                                ctx.heal_data = uctx.heal_data.take();
                            }
                        } else {
                            let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                            ctx.param_entity_stack.push(prev_p1.clone());
                            let prev_at = std::mem::replace(&mut ctx.ability_target_ids, vec![tid]);
                            ctx.set_delay_zero_batch = std::mem::take(&mut shared_set_delay_batch);
                            ctx.set_delay_zero_prev_av = std::mem::take(&mut shared_set_delay_prev_av);
                            let saved_td = ctx.template_dynamics.clone();
                            let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                            let res = self.execute_tasks(tl, ctx);
                            shared_set_delay_batch = std::mem::take(&mut ctx.set_delay_zero_batch);
                            shared_set_delay_prev_av = std::mem::take(&mut ctx.set_delay_zero_prev_av);
                            ctx.param_entity_stack.pop();
                            ctx.param_entity_id = prev_p1;
                            ctx.ability_target_ids = prev_at;
                            ctx.template_dynamics = saved_td;
                            if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                            if let Err(e) = res {
                                loop_res = Err(e);
                                break;
                            }
                        }
                    }
                    ctx.set_delay_zero_batch = shared_set_delay_batch;
                    ctx.set_delay_zero_prev_av = shared_set_delay_prev_av;
                    if use_ready_batch {
                        self.in_retarget_ready_batch = false;
                        let deferred = std::mem::take(&mut self.retarget_deferred_ready);
                        for ename in deferred.into_iter().rev() {
                            if !self.natural_due_names.contains(&ename) {
                                self.ready_queue.retain(|x| x != &ename);
                            }
                            self.notify_entity_ready(&ename, false);
                        }
                    }
                    loop_res?;
                }
            }
            "RetargetList" => {
                self.sync_views_fast();
                let prev_limbo = self.include_limbo;
                if map.get("IncludeLimbo").and_then(Value::as_bool).unwrap_or(false) {
                    self.include_limbo = true;
                }
                let candidates = resolve_target_type(self, map.get("TargetType"), ctx);
                self.include_limbo = prev_limbo;
                let pred = map.get("Predicate");
                let mut matched = Vec::with_capacity(candidates.len());
                for cid in candidates {
                    let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(cid.clone()));
                    ctx.param_entity_stack.push(prev_p1.clone());
                    let r = eval_predicate(self, pred, ctx);
                    ctx.param_entity_stack.pop();
                    ctx.param_entity_id = prev_p1;
                    if r? {
                        matched.push(cid);
                    }
                }
                if matched.is_empty() {
                    if let Some(Value::Array(fail_tl)) = map.get("FailedTaskList") {
                        self.execute_tasks(fail_tl, ctx)?;
                    }
                } else if let Some(Value::Array(tl)) = map.get("TaskList") {
                    let first = matched[0].clone();
                    let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(first));
                    ctx.param_entity_stack.push(prev_p1.clone());
                    let prev_tpt = std::mem::replace(&mut ctx.template_param_targets, matched);
                    let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                    let saved_td = ctx.template_dynamics.clone();
                    let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                    let r = self.execute_tasks(tl, ctx);
                    ctx.param_entity_stack.pop();
                    ctx.param_entity_id = prev_p1;
                    ctx.template_param_targets = prev_tpt;
                    if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                    ctx.template_dynamics = saved_td;
                    if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                    r?;
                }
            }
            "LoopTargetList" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else if !ctx.template_param_targets.is_empty() {
                    ctx.template_param_targets.clone()
                } else {
                    ctx.ability_target_ids.clone()
                };
                if let Some(Value::Array(tl)) = map.get("TaskList") {
                    for tid in targets {
                        let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                        ctx.param_entity_stack.push(prev_p1.clone());
                        let prev_at = std::mem::replace(&mut ctx.ability_target_ids, vec![tid]);
                        let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                        let saved_td = ctx.template_dynamics.clone();
                        let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                        let r = self.execute_tasks(tl, ctx);
                        ctx.param_entity_stack.pop();
                        ctx.param_entity_id = prev_p1;
                        ctx.ability_target_ids = prev_at;
                        if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                        ctx.template_dynamics = saved_td;
                        if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                        r?;
                    }
                }
            }
            "Remodifier" => self.exec_arm_remodifier(map, ctx)?,
            "FireProjectile"
            | "NewFireProjectile"
            | "FireMultiProjectile"
            | "FireMultiProjectiles"
            | "FireWaveProjectile" => {
                if let Some(Value::Array(hit_tasks)) = map.get("OnProjectileHit") {
                    self.execute_tasks(hit_tasks, ctx)?;
                }
                if let Some(Value::Array(on_hit)) = map.get("OnHit") {
                    self.execute_tasks(on_hit, ctx)?;
                }
                if let Some(Value::Array(hit_list)) = map.get("ProjectileOnHitList") {
                    for item in hit_list {
                        if let Some(im) = item.as_object() {
                            if let Some(Value::Array(ht)) = im.get("OnProjectileHit") {
                                self.execute_tasks(ht, ctx)?;
                            }
                            if let Some(Value::Array(oh)) = im.get("OnHit") {
                                self.execute_tasks(oh, ctx)?;
                            }
                        }
                    }
                }
                if let Some(Value::Array(fin_tasks)) = map.get("OnProjectileLifetimeFinish") {
                    self.execute_tasks(fin_tasks, ctx)?;
                }
            }
            "TriggerParallelAbility" => {
                self.exec_trigger_parallel_ability(map, ctx)?;
            }
            "TriggerAbility" => {
                let mut entries: Vec<&serde_json::Map<String, Value>> = Vec::new();
                if let Some(Value::Array(plist)) = map.get("ParallelAbilityList") {
                    for item in plist {
                        if let Some(im) = item.as_object() {
                            entries.push(im);
                        }
                    }
                } else {
                    entries.push(map);
                }
                for entry in entries {
                    let ab_name = str_val(entry.get("AbilityName"));
                    if ab_name.is_empty()
                        || ab_name.ends_with("_Camera")
                        || ab_name.contains("_Camera_")
                    {
                        continue;
                    }
                    self.sync_views_fast();
                    let targets = if let Some(tt_spec) = entry.get("TargetType") {
                        resolve_target_type(self, Some(tt_spec), ctx)
                    } else {
                        vec![ctx.caster_id.clone()]
                    };
                    let inherent = if let Some(ih_spec) = entry.get("AbilityInherentTargetType") {
                        resolve_target_type(self, Some(ih_spec), ctx)
                    } else {
                        Vec::new()
                    };
                    let is_skill_perform = entry
                        .get("IsSkillPerform")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let caster_is_enemy = self
                        .get_entity(&ctx.caster_id)
                        .is_some_and(|e| e.is_enemy);
                    let all_allies = !targets.is_empty()
                        && targets
                            .iter()
                            .all(|tid| self.get_entity(tid).is_some_and(|e| !e.is_enemy));
                    let all_enemies = !targets.is_empty()
                        && targets
                            .iter()
                            .all(|tid| self.get_entity(tid).is_some_and(|e| e.is_enemy));
                    let skill_tgts = if !ctx.skill_target_ids.is_empty() {
                        ctx.skill_target_ids.clone()
                    } else {
                        ctx.ability_target_ids.clone()
                    };
                    if all_allies {
                        for tid in targets {
                            let mut sub = ExecutionContext::new(tid.clone(), ab_name.clone());
                            sub.ability_target_ids = if !inherent.is_empty() {
                                inherent.clone()
                            } else if is_skill_perform && !skill_tgts.is_empty() {
                                skill_tgts.clone()
                            } else {
                                vec![tid]
                            };
                            sub.skill_target_ids = skill_tgts.clone();
                            sub.attack_target_ids = ctx.attack_target_ids.clone();
                            sub.current_skill_type = ctx.current_skill_type.clone();
                            sub.current_attack_type = ctx.current_attack_type.clone();
                            self.execute_ability(&ab_name, sub, "OnStart")?;
                        }
                    } else if caster_is_enemy && all_enemies {
                        for tid in targets {
                            let mut sub = ExecutionContext::new(tid.clone(), ab_name.clone());
                            sub.ability_target_ids = if !inherent.is_empty() {
                                inherent.clone()
                            } else if tid == ctx.caster_id
                                && is_skill_perform
                                && !ctx.ability_target_ids.is_empty()
                            {
                                ctx.ability_target_ids.clone()
                            } else {
                                vec![tid]
                            };
                            sub.skill_target_ids = skill_tgts.clone();
                            sub.attack_target_ids = ctx.attack_target_ids.clone();
                            sub.current_skill_type = ctx.current_skill_type.clone();
                            sub.current_attack_type = ctx.current_attack_type.clone();
                            self.execute_ability(&ab_name, sub, "OnStart")?;
                        }
                    } else {
                        let mut sub = ExecutionContext::new(ctx.caster_id.clone(), ab_name.clone());
                        sub.ability_target_ids = if !inherent.is_empty() {
                            inherent
                        } else if is_skill_perform && !skill_tgts.is_empty() {
                            skill_tgts.clone()
                        } else {
                            targets
                        };
                        sub.skill_target_ids = skill_tgts;
                        sub.attack_target_ids = ctx.attack_target_ids.clone();
                        sub.current_skill_type = ctx.current_skill_type.clone();
                        sub.current_attack_type = ctx.current_attack_type.clone();
                        self.execute_ability(&ab_name, sub, "OnStart")?;
                    }
                }
            }

            // ==================== Dynamic Value Ops ====================
            "DefineDynamicValue"
            | "SetDynamicValue"
            | "SetDynamicValueInRange" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let mut val = self.eval_dynamic_value(
                    map.get("Value").or_else(|| map.get("ResetValue")),
                    ctx,
                    0.0,
                );
                if t == "RPG.GameCore.SetDynamicValueInRange" {
                    let lo = self.eval_dynamic_value(map.get("Min"), ctx, -1e18);
                    let hi = self.eval_dynamic_value(map.get("Max"), ctx, 1e18);
                    val = val.clamp(lo, hi);
                } else if t == "RPG.GameCore.SetDynamicValue" && val < 0.0 {
                    if let Some(tid) = self.dyn_scope_entities(map, ctx).into_iter().next() {
                        if self.non_negative_dynamics.contains(&(tid, kh)) {
                            val = 0.0;
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByAddValue" => self.exec_arm_set_dynamic_value_by_add_value(map, ctx)?,
            "SetDynamicValueByCountOfBaseType" => self.exec_arm_set_dynamic_value_by_count_of_base_type(map, ctx)?,
            "SetDynamicValueByProperty" | "SetDynamicValueByHPRatio" => self.exec_arm_set_dynamic_value_by_property(t, map, ctx)?,
            "SetDynamicValueByModifierValue" => self.exec_arm_set_dynamic_value_by_modifier_value(map, ctx)?,
            "SetDynamicValueByDelayCumulate" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                self.write_dynamic_scoped(map, ctx, kh, self.current_av)?;
            }
            "SetDynamicValueByBPChange" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = match map.get("ValueType").and_then(Value::as_str) {
                    Some("AbsDelta") => ctx.change_value.abs(),
                    Some("UnclampedDelta") | Some("RawDelta") => ctx.change_raw_delta,
                    _ => ctx.change_value,
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByCurrentBP" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = match map.get("ValueType").and_then(Value::as_str) {
                    Some("Dirty") => self.sp.dirty_sp as f64,
                    _ => self.sp.current_sp as f64,
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByMaxBP" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = self.sp.max_sp as f64;
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByHardLevelProperty" => {
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let prop = map
                    .get("Property")
                    .and_then(Value::as_str)
                    .unwrap_or("HPRatio");
                let val = self.hard_level_ratios.get(prop).copied().unwrap_or(1.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueBySkillProperty" => self.exec_arm_set_dynamic_value_by_skill_property(map, ctx)?,
            "SetDynamicValueBySkillStanceValue" => self.exec_arm_set_dynamic_value_by_skill_stance_value(map, ctx)?,

            // ==================== Modifier Ops ====================
            "AddModifier" => self.exec_arm_add_modifier(map, ctx)?,
            "DefineHPSharedGroup" => {
                self.sync_views_fast();
                let mains = resolve_target_type(self, map.get("MainTarget"), ctx);
                let subs = resolve_target_type(self, map.get("SubTargets"), ctx);
                if let Some(main_id) = mains.first().cloned() {
                    let can_make_sub_die = map
                        .get("CanMakeSubDie")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let valid_subs: Vec<String> = subs
                        .into_iter()
                        .filter(|sid| !sid.is_empty() && sid != &main_id)
                        .collect();
                    for sid in &valid_subs {
                        self.hp_shared_groups.insert(sid.clone(), main_id.clone());
                        if !can_make_sub_die {
                            self.hp_shared_no_sub_die.insert(sid.clone());
                        } else {
                            self.hp_shared_no_sub_die.remove(sid);
                        }
                    }
                    for sid in &valid_subs {
                        let mut s_ctx = ExecutionContext::new(sid.clone(), "");
                        s_ctx.param_entity_id = Some(main_id.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(sid), &mut s_ctx)?;
                    }
                    for sid in &valid_subs {
                        let mut m_ctx = ExecutionContext::new(main_id.clone(), "");
                        m_ctx.param_entity_id = Some(sid.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(&main_id), &mut m_ctx)?;
                    }
                    self.sync_hp_shared_subtargets(&main_id);
                }
            }
            "ClearHPSharedGroup" => {
                self.sync_views_fast();
                let mains = resolve_target_type(self, map.get("MainTarget"), ctx);
                if !mains.is_empty() {
                    self.hp_shared_groups.retain(|sid, mid| {
                        let keep = !mains.contains(mid) && !mains.contains(sid);
                        if !keep {
                            self.hp_shared_no_sub_die.remove(sid);
                        }
                        keep
                    });
                }
            }
            "RemoveModifier" => self.exec_arm_remove_modifier(map, ctx)?,
            "RemoveSelfModifier" => {
                if let Some(uid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        for (&k, &v) in &m.dynamic_values {
                            ctx.local_dynamics.entry(k).or_insert(v);
                        }
                    }
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
            "SetBpFeature" => self.exec_arm_set_bp_feature(map, ctx)?,
            "RemoveBpFeature" => {
                // Special BP modes are represented by a named feature modifier on
                // the ability owner. Tearing the feature down executes the same
                // modifier lifecycle (OnDestroy, halo cascade) as a normal removal.
                self.sync_views_fast();
                let mod_name = str_val(
                    map.get("ModifierNameOfSpeicalBp")
                        .or_else(|| map.get("ModifierNameOfSpecialBp"))
                        .or_else(|| map.get("ModifierName")),
                );
                if !mod_name.is_empty() {
                    let removed_owner = self
                        .active_bp_features
                        .remove(&mod_name)
                        .map(|(o, _)| o);
                    let targets: Vec<String> = if let Some(tt_spec) = map.get("TargetType") {
                        resolve_target_type(self, Some(tt_spec), ctx)
                    } else {
                        let mut ids = Vec::new();
                        for id in [
                            ctx.modifier_owner_id.as_deref().unwrap_or(""),
                            ctx.caster_id.as_str(),
                        ] {
                            if !id.is_empty() && !ids.iter().any(|x| x == id) {
                                ids.push(id.to_string());
                            }
                        }
                        ids
                    };
                    for tid in targets {
                        let uids: Vec<u64> = self
                            .modifier_engine
                            .get_owner_modifier_uids(&tid, Some(&mod_name));
                        for uid in uids {
                            self.destroy_modifier_with_lifecycle(uid)?;
                        }
                    }
                    if let Some(owner_id) = removed_owner {
                        let extra_uids: Vec<u64> = self
                            .modifier_engine
                            .all_active_uids()
                            .into_iter()
                            .filter(|&uid| {
                                self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                                    m.name == mod_name && m.caster_id == owner_id
                                })
                            })
                            .collect();
                        for uid in extra_uids {
                            self.destroy_modifier_with_lifecycle(uid)?;
                        }
                    }
                }
            }
            "InfectModifier" => self.exec_arm_infect_modifier(map, ctx)?,
            "StackProperty" | "ModifyProperty" => self.exec_arm_stack_or_modify_property(t, map, ctx)?,
            "SetModifierDynamicValue" => self.exec_arm_set_modifier_dynamic_value(map, ctx)?,
            "HitDamageSplit" => {
                if ctx.damage_data.is_some() && !self.hit_damage_split_stack.is_empty() {
                    let owner_id = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    let raw_targets = resolve_target_type(self, map.get("SplitTarget"), ctx);
                    let mut split_targets: Vec<String> = Vec::new();
                    for st_id in raw_targets {
                        if st_id.is_empty() || st_id == "__LEVEL__" || st_id == owner_id {
                            continue;
                        }
                        let alive = self.get_entity(&st_id).is_some_and(|e| {
                            e.current_hp > 0.0 || e.is_infinite_hp
                        });
                        if alive && !split_targets.contains(&st_id) {
                            split_targets.push(st_id);
                        }
                    }
                    if !split_targets.is_empty() {
                        let self_ratio = self
                            .eval_dynamic_value(map.get("SelfSplitRatio"), ctx, 1.0)
                            .max(0.0);
                        let target_ratio = self
                            .eval_dynamic_value(map.get("TargetSplitRatio"), ctx, 0.0)
                            .max(0.0);
                        if let Some(top) = self.hit_damage_split_stack.last_mut() {
                            top.0 *= self_ratio;
                            top.1.push((split_targets, target_ratio));
                        }
                    }
                }
            }
            "ModifyDamageData" => self.exec_arm_modify_damage_data(map, ctx)?,
            "ModifyHealData" => {
                if let Some(field) = map.get("Property").and_then(Value::as_str) {
                    let val = self.eval_dynamic_value(map.get("Value"), ctx, 0.0);
                    let target_key = if field == "Healer_HealRatio" {
                        "HealRatioAdded"
                    } else {
                        field
                    };
                    if let Some(hd) = ctx.heal_data.as_mut() {
                        *hd.entry(target_key.to_string()).or_insert(0.0) += val;
                    }
                } else {
                    let mut updates: Vec<(String, f64)> = Vec::new();
                    for (k, v) in map {
                        if k == "$type" || k == "TargetType" {
                            continue;
                        }
                        if v.is_number() || v.is_boolean() || v.is_object() {
                            let val = self.eval_dynamic_value(Some(v), ctx, 0.0);
                            let target_key = if k == "Healer_HealRatio" {
                                "HealRatioAdded".to_string()
                            } else {
                                k.clone()
                            };
                            updates.push((target_key, val));
                        }
                    }
                    if let Some(hd) = ctx.heal_data.as_mut() {
                        for (k, val) in updates {
                            *hd.entry(k).or_insert(0.0) += val;
                        }
                    }
                }
            }

            // ==================== Turn / Resource Ops ====================
            "ModifyActionDelay" => self.exec_arm_modify_action_delay(map, ctx)?,
            "ModifyCurrentSkillDelayCost" => self.exec_arm_modify_current_skill_delay_cost(map, ctx)?,
            "ResetActionDelay" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let ratio = self.eval_dynamic_value(
                    map.get("NormalizedValue").or_else(|| map.get("Value")),
                    ctx,
                    1.0,
                );
                let skip_turn = map
                    .get("SkipTargetTurn")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.distance_remaining = (ratio * 10000.0).max(0.0);
                    }
                    // Python `_op_reset_action_delay`：命中当前回合持有者时，
                    // 结束本回合不重置跑道，并在其下一次自然回合跳过主动作。
                    if skip_turn && self.current_turn_entity.as_deref() == Some(tid.as_str()) {
                        self.pending_turn_reset_distance = None;
                        self.pending_turn_set_delay_dist = None;
                        let outside_active_frame = self.scheduler.action_frame_depth == 0;
                        if let Some(e) = self.get_entity_mut(&tid) {
                            if outside_active_frame {
                                e.skip_current_turn = true;
                            }
                            e.skip_reset_dist_on_turn_end = true;
                        }
                    }
                }
            }
            "SetActionDelayNearTarget" => self.exec_arm_set_action_delay_near_target(map, ctx)?,
            "SetupActionDelayLink" | "ForceSyncActionDelayLink" => self.exec_arm_action_delay_link(map, ctx)?,
            "SetControlSkillMapping" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let ctrl_key = str_val(
                    map.get("ControlSkillType")
                        .or_else(|| map.get("ControlSkillName"))
                        .or_else(|| map.get("ControlSkill"))
                        .or_else(|| map.get("SkillIndex")),
                );
                let target_skill = str_val(
                    map.get("SkillTriggerKey")
                        .or_else(|| map.get("TargetSkillName"))
                        .or_else(|| map.get("SkillName"))
                        .or_else(|| map.get("MappedSkillName")),
                );
                let is_reset = map.get("Reset").and_then(Value::as_bool).unwrap_or(false)
                    || target_skill.is_empty();
                let eff_ctrl = if ctrl_key.is_empty() {
                    "ControlSkill01".to_string()
                } else {
                    ctrl_key
                };
                for tid in targets {
                    if is_reset {
                        self.control_skill_mapping.remove(&(tid, eff_ctrl.clone()));
                    } else {
                        self.control_skill_mapping
                            .insert((tid, eff_ctrl.clone()), target_skill.clone());
                    }
                }
            }
            "ModifySP" => self.exec_arm_modify_sp(map, ctx)?,
            "ModifySPNew" | "ModifySpecialSP" => self.exec_arm_modify_sp_new(t, map, ctx)?,
            "ModifyTeamBoostPoint" | "ModifyBP" => {
                let raw = self
                    .eval_dynamic_value(
                        map.get("ModifyValue")
                            .or_else(|| map.get("AddValue"))
                            .or_else(|| map.get("Value")),
                        ctx,
                        0.0,
                    )
                    .round_ties_even() as i32;
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let delta = match mfunc {
                    "Sub" | "Minus" => -raw,
                    _ => raw,
                };
                let actual_delta = if delta > 0 {
                    self.sp.generate(delta, &ctx.caster_id, &ctx.ability_name, self.current_av)
                } else if delta < 0 {
                    if self.consume_sp_with_boost(&ctx.caster_id, -delta, &ctx.ability_name) {
                        delta
                    } else {
                        0
                    }
                } else {
                    0
                };
                if delta != 0 {
                    let mut sp_ctx = ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                    sp_ctx.change_value = actual_delta as f64;
                    sp_ctx.change_raw_delta = delta as f64;
                    self.dispatch_event("OnSPChange", Some(&ctx.caster_id), &mut sp_ctx)?;
                    self.dispatch_listen_bp_change(&ctx.caster_id, actual_delta, delta)?;
                }
            }
            "ModifyTeamBoostPointMax" => {
                let mfunc = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let mval = self
                    .eval_dynamic_value(map.get("ModifyValue"), ctx, 0.0)
                    .round_ties_even() as i32;
                let cur_max = self.sp.max_sp;
                let new_max = match mfunc {
                    "Set" => mval,
                    "Sub" | "Minus" => cur_max - mval,
                    _ => cur_max + mval,
                };
                self.sp.set_max_sp(new_max.max(1));
            }
            "ModifyElationPoint" => {
                let delta = self.eval_dynamic_value(
                    map.get("AddValue").or_else(|| map.get("Value")),
                    ctx,
                    0.0,
                );
                self.modify_elation_points(delta, false)?;
            }

            // ==================== Combat Ops ====================
            "DamageByAttackProperty" => {
                self.exec_damage_by_attack_property(map, ctx)?;
            }
            "DamagePerformFinish" => {
                self.settle_attack_boundary()?;
            }
            "SummonMonster" => {
                self.exec_summon_monster(map, ctx)?;
            }
            "InfiniteWaveAddCurWaveMaxCount" => {
                let delta = self.eval_dynamic_value(map.get("AddDelta"), ctx, 0.0).round() as i64;
                self.infinite_wave_max_count = (self.infinite_wave_max_count as i64 + delta).max(0) as usize;
            }
            "LevelChallengeTurnAcc" => {
                self.challenge_turns_elapsed += 1;
            }
            "RecordEntityFormationIndex" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                for tid in targets {
                    let mut fidx: i32 = 0;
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
                        if e.name == tid {
                            let slot = e
                                .infinite_formation_slot
                                .map(|s| s as i32)
                                .unwrap_or(fidx);
                            if !self.recorded_formation_slots.contains(&slot) {
                                self.recorded_formation_slots.push(slot);
                            }
                            break;
                        }
                        fidx += 1;
                    }
                }
            }
            "ClearRecordEntityFormation" => {
                self.recorded_formation_slots.clear();
                for e in &self.entities {
                    if e.is_enemy && !e.is_stage_controller && !e.is_battle_event && !e.is_countdown && e.current_hp <= 0.0 && !e.in_deathrattle_limbo && !e.vm_limbo_pending {
                        self.removed_from_formation.insert(e.name.clone());
                    }
                }
            }
            "InfiniteWaveNextMonsterId" => {
                let cur = self.infinite_wave_cursor;
                let limit = self.infinite_wave_pool.len().min(self.infinite_wave_max_count);
                let (next_mid, next_eg) = if cur < limit {
                    let (ref bp, eg) = self.infinite_wave_pool[cur];
                    (bp.monster_id as f64, eg as f64)
                } else {
                    (0.0, 0.0)
                };
                let slot = self.recorded_formation_slots.pop().map(|s| s as f64).unwrap_or(-1.0);
                for (key_field, val) in [
                    ("MonsterIDKey", next_mid),
                    ("EliteGroupKey", next_eg),
                    ("MonsterSlotKey", slot),
                ] {
                    let kname = str_val(map.get(key_field));
                    if !kname.is_empty() {
                        let kh = dotnet_hash(&kname);
                        ctx.local_dynamics.insert(kh, val);
                        self.entity_dynamics.insert((ctx.caster_id.clone(), kh), val);
                    }
                }
            }
            "CreateBattleEvent" => {
                self.exec_create_battle_event(map, ctx)?;
                self.mark_views_dirty();
            }
            "ChangeBattleEventOwner" => {
                self.exec_change_battle_event_owner(map, ctx)?;
                self.mark_views_dirty();
            }
            "CreateServant" => {
                self.exec_create_servant(map, ctx)?;
                self.mark_views_dirty();
            }
            "SetCurrentTurnActionEntity" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if let Some(first) = targets.into_iter().next() {
                    self.override_turn_action_entity_id = Some(first);
                }
            }
            "AttachAvatarChange" => {
                self.exec_attach_avatar_change(map, ctx)?;
                self.mark_views_dirty();
            }
            "DetachAvatarChange" => {
                self.exec_detach_avatar_change(map, ctx)?;
                self.mark_views_dirty();
            }
            "HealHP" => {
                self.exec_heal_hp(map, ctx)?;
            }
            "SetHP" => self.exec_arm_set_hp(map, ctx)?,
            "LoseHP" | "LoseHPByRatio" => self.exec_arm_lose_hp(t, map, ctx)?,

            // ==================== TaskListTemplate Ops ====================
            "IncludeTaskListTemplate"
            | "IncludeGlobalTaskListTemplate" => {
                self.exec_include_template(map, ctx)?;
            }
            "TriggerParallelTaskListTemplate" => {
                if let Some(Value::Array(tpls)) = map.get("Templates") {
                    let first_tpl = tpls
                        .first()
                        .and_then(|v| v.as_object().and_then(|m| m.get("Name")).or(Some(v)))
                        .map(|v| str_val(Some(v)))
                        .unwrap_or_default();
                    let mut sub_ctx = self.build_template_sub_ctx(map, ctx, &first_tpl);
                    for tpl_item in tpls {
                        if let Some(tm) = tpl_item.as_object() {
                            let pcount = if tm.get("ParallelCount").is_some() {
                                self.eval_dynamic_value(tm.get("ParallelCount"), &sub_ctx, 1.0)
                                    .round_ties_even()
                                    .clamp(0.0, 64.0) as usize
                            } else {
                                1
                            };
                            for _ in 0..pcount {
                                self.exec_include_template(tm, &mut sub_ctx)?;
                            }
                        }
                    }
                }
            }
            "TaskTemplateFetchParamSequence" => {
                let pname = map.get("ParamName").and_then(Value::as_str).unwrap_or("");
                if !pname.is_empty() {
                    if let Some(seq) = ctx
                        .template_param_sequences
                        .as_ref()
                        .and_then(|m| m.get(pname))
                        .cloned()
                    {
                        self.execute_tasks(&seq, ctx)?;
                    }
                }
            }
            "ShowBattleCardBuffSelection" => {
                self.exec_show_battle_card_buff_selection(map, ctx)?;
            }
            "EOCFKGFAPHJ" => {
                self.exec_add_common_skill_pool(map, ctx);
            }
            "MOPOKJECALI" => {
                self.exec_remap_control_skill_mapping(map, ctx);
            }
            "DGAOCHGKJKJ" => {
                self.exec_reset_control_skill_mapping(map, ctx);
            }
            "AutoUseUltraSkill" => {
                self.exec_auto_use_ultra_skill(map, ctx);
            }

            // ==================== Extended Dynamic Value Ops ====================
            "SetDynamicValueByVariateType" => self.exec_arm_set_dynamic_value_by_variate_type(map, ctx)?,
            "SetDynamicValueByDamageDataProperty" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let prop = map
                    .get("Property")
                    .and_then(Value::as_str)
                    .unwrap_or("FinalDamage");
                let val = ctx
                    .damage_data
                    .as_ref()
                    .and_then(|d| d.get(prop))
                    .copied()
                    .unwrap_or(0.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByHealDataProperty" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let prop = map
                    .get("Property")
                    .and_then(Value::as_str)
                    .unwrap_or("HealValue");
                let val = ctx
                    .heal_data
                    .as_ref()
                    .and_then(|d| d.get(prop))
                    .copied()
                    .unwrap_or(0.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicValueByCharacterCount" => self.exec_arm_set_dynamic_value_by_character_count(map, ctx)?,
            "SetDynamicValueByCopying" => self.exec_arm_set_dynamic_value_by_copying(map, ctx)?,
            "SetDynamicValueByAttackTargetCount" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let cnt = if !ctx.attack_target_ids.is_empty() {
                    ctx.attack_target_ids.len()
                } else {
                    ctx.ability_target_ids.len()
                };
                self.write_dynamic_scoped(map, ctx, kh, cnt as f64)?;
            }
            "SetDynamicValueByChangeValue" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let vtype = map.get("ValueType").and_then(Value::as_str).unwrap_or("");
                let val = match vtype {
                    "ClampedAdd" => ctx.change_clamped_add,
                    "RawDelta" => ctx.change_raw_delta,
                    _ => ctx.change_value,
                };
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }

            // ==================== Status / HP Lock / Lifecycle Ops ====================
            "DispelStatus" => self.exec_arm_dispel_status(map, ctx)?,
            "LockTargetHP" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let lkey = map
                    .get("LockKey")
                    .and_then(Value::as_str)
                    .unwrap_or("default")
                    .to_string();
                let thresh = self
                    .eval_dynamic_value(map.get("Threshold"), ctx, 1.0)
                    .max(1.0);
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.locked_hp_thresholds.insert(lkey.clone(), thresh);
                    }
                }
            }
            "LockHP" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let ratio = self
                    .eval_dynamic_value(map.get("Threshold"), ctx, 0.0)
                    .clamp(0.0, 1.0);
                let lkey = if let Some(uid) = ctx.modifier_uid {
                    format!("__lock_hp_mod_{}", uid)
                } else {
                    "__lock_hp_stage__".to_string()
                };
                for tid in targets {
                    if ratio > 0.0 {
                        let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
                        let floor = if max_hp > 0.0 {
                            (max_hp * ratio).max(1.0)
                        } else {
                            1.0
                        };
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.locked_hp_thresholds.insert(lkey.clone(), floor);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.locked_hp_thresholds.remove(&lkey);
                    }
                }
            }
            "UnlockTargetHP" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let lkey = map
                    .get("LockKey")
                    .and_then(Value::as_str)
                    .unwrap_or("default");
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.locked_hp_thresholds.remove(lkey);
                    }
                }
            }
            "EnableNegativeHP" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.negative_hp_enabled = true;
                    }
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.enabled_negative_hp = true;
                            m.enabled_negative_hp_targets.insert(tid);
                        }
                    }
                }
            }
            "FBCGHKLKHJN" => {
                if map.get("MEPFOEEGBEA").and_then(Value::as_str) == Some("Disable") {
                    self.sync_views_fast();
                    let target_spec = map.get("HILNFHCPEAD").or_else(|| map.get("TargetType"));
                    let mut targets = resolve_target_type(self, target_spec, ctx);
                    if targets.is_empty() {
                        targets.push(
                            ctx.modifier_owner_id
                                .clone()
                                .unwrap_or_else(|| ctx.caster_id.clone()),
                        );
                    }
                    for tid in targets {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.locked_hp_thresholds.clear();
                        }
                    }
                }
            }
            "ReinitProperty" => self.exec_arm_reinit_property(map, ctx)?,
            "SetDieImmediately" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .as_deref()
                        .unwrap_or(&ctx.caster_id)
                        .to_string()]
                };
                let enable = map.get("Enable").and_then(Value::as_bool).unwrap_or(true);
                let force_dead = map
                    .get("MakeDyingEntityDeadImmediately")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if enable {
                    for tid in targets {
                        let (in_limbo, pending_dr) = self
                            .get_entity(&tid)
                            .map(|e| (e.in_deathrattle_limbo, e.pending_deathrattle_actions))
                            .unwrap_or((false, 0));
                        if in_limbo {
                            let is_active_dr = self.active_deathrattle_entities.contains(&tid);
                            // While `OnDeathrattle` is still executing, defer finalization so
                            // subsequent tasks (e.g. `TurnInsertAbility` reading `KeepOnDeathrattle`
                            // modifier DynamicValues) still see the intact limbo entity; the end of
                            // `drain_dying_entities` or `complete_deathrattle_action` finalizes it.
                            if is_active_dr || (!force_dead && pending_dr > 0) {
                                if let Some(e) = self.get_entity_mut(&tid) {
                                    e.die_immediately_after_deathrattle = true;
                                }
                            } else {
                                let mut obd_ctx = ExecutionContext::new(&tid, "");
                                obd_ctx.param_entity_id = Some(ctx.caster_id.clone());
                                self.dispatch_event("OnBeforeDying", Some(&tid), &mut obd_ctx)?;
                                self.finalize_limbo_entity(&tid)?;
                            }
                        }
                    }
                }
            }
            "ForceKill" => self.exec_arm_force_kill(map, ctx)?,
            "UseSkillOneMore" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else if !ctx.caster_id.is_empty() {
                    vec![ctx.caster_id.clone()]
                } else {
                    Vec::new()
                };
                let default_ctrl = match ctx.current_skill_type.as_str() {
                    "Ultra" => "ControlSkill03",
                    "BPSkill" | "Skill" => "ControlSkill02",
                    _ => "ControlSkill01",
                };
                let ctrl_type = map
                    .get("SkillType")
                    .and_then(Value::as_str)
                    .unwrap_or(default_ctrl)
                    .to_string();
                let child_idx = map
                    .get("ChildSkillIndex")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    if self.attack_scope_depth > 0
                        && self
                            .pending_after_attack
                            .as_ref()
                            .is_some_and(|p| p.attacker_id == tid)
                    {
                        self.merged_attack_scope_active = true;
                    }
                    self.pending_use_skill_one_more
                        .entry(tid)
                        .or_default()
                        .push((ctrl_type.clone(), child_idx));
                    if !self.scheduler.continuous_action_hold() {
                        self.scheduler.acquire_continuous_action_hold();
                    }
                }
            }
            "KJNHIELIFEK" => {
                let is_close = map
                    .get("FLONKDDGCFC")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !is_close {
                    self.merged_attack_scope_active = true;
                } else {
                    let actor_id = if !ctx.caster_id.is_empty() {
                        ctx.caster_id.as_str()
                    } else {
                        ctx.modifier_owner_id.as_deref().unwrap_or("")
                    };
                    let has_pending = !actor_id.is_empty()
                        && self
                            .pending_use_skill_one_more
                            .get(actor_id)
                            .is_some_and(|q| !q.is_empty());
                    if !has_pending {
                        self.merged_attack_scope_active = false;
                    }
                }
            }
            "LockActionDelayChange" => self.exec_arm_lock_action_delay_change(map, ctx)?,
            "SetDynamicValueByWeaknessCount" => self.exec_arm_set_dynamic_value_by_weakness_count(map, ctx)?,
            "SetDynamicValueByBattleTargetID" => self.exec_arm_set_dynamic_value_by_battle_target_id(map, ctx)?,
            "SetDynamicValueByBattleTargetParam" => self.exec_arm_set_dynamic_value_by_battle_target_param(map, ctx)?,
            "SetVersusBar" => self.exec_arm_set_versus_bar(map, ctx)?,
            "LockVersusBar" => self.exec_arm_lock_versus_bar(map, ctx)?,
            "ModifyVersusBarProperty" => self.exec_arm_modify_versus_bar_property(map, ctx)?,
            "SetDynamicValueByVersusBar" => self.exec_arm_set_dynamic_value_by_versus_bar(map, ctx)?,
            "ChangeMechanismBarValue" => self.exec_arm_change_mechanism_bar_value(map, ctx)?,
            "CharacterLeaveStage" => self.exec_arm_character_leave_stage(map, ctx)?,
            "SetDynamicValueByTotalHPFromMonsterID" => self.exec_arm_set_dynamic_value_by_total_hp_from_monster_id(map, ctx)?,
            "IDNEFFCGFFL" => self.exec_arm_idneffcgffl(map, ctx)?,
            "BDDPLIAEAIN" => self.exec_arm_bddpliaeain(map, ctx)?,
            "ModifyAddModifierBindValue" => self.exec_arm_modify_add_modifier_bind_value(map, ctx)?,
            "BIKKDNAMGMG" => self.exec_arm_bikkdnamgmg(map, ctx)?,
            "GoNextTargetInList" => {}
            "LockTargetActionDelay" => self.exec_arm_lock_target_action_delay(map, ctx)?,
            "TriggerBreak" => self.exec_arm_trigger_break(map, ctx)?,
            "SetDynamicValueByStatusCount" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let read_targets = resolve_target_type(
                    self,
                    map.get("ReadTargetType").or_else(|| map.get("TargetType")),
                    ctx,
                );
                let want_st = map
                    .get("StatusType")
                    .and_then(Value::as_str)
                    .unwrap_or("Debuff");
                let caster_filter: Option<FxHashSet<String>> = map
                    .get("CasterFilter")
                    .map(|cf| resolve_target_type(self, Some(cf), ctx).into_iter().collect());
                let mut cnt = 0.0;
                if let Some(tid) = read_targets.first() {
                    for uid in self.modifier_engine.get_owner_modifier_uids(tid, None) {
                        if let Some(m) = self.modifier_engine.get_modifier(uid) {
                            if !m.destroyed
                                && m.status_type == want_st
                                && caster_filter
                                    .as_ref()
                                    .is_none_or(|cf| cf.contains(&m.caster_id))
                            {
                                cnt += 1.0;
                            }
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "SetDynamicValueByBehaviorFlagCount" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let read_targets = resolve_target_type(
                    self,
                    map.get("ReadTargetType").or_else(|| map.get("TargetType")),
                    ctx,
                );
                let flag = map
                    .get("BehaviorFlag")
                    .or_else(|| map.get("Flag"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut cnt = 0.0;
                if !flag.is_empty() {
                    if let Some(tid) = read_targets.first() {
                        for uid in self.modifier_engine.get_owner_modifier_uids(tid, None) {
                            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                                if !m.destroyed && m.behavior_flags.contains(flag) {
                                    cnt += 1.0;
                                }
                            }
                        }
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "AddRegardAsAttackType" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fallback.is_empty() {
                        targets.push(fallback);
                    }
                }
                let orig_t = map
                    .get("OriginalAttackType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let regard_t = map
                    .get("RegardAttackType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uname = map.get("UniqueName").and_then(Value::as_str).unwrap_or("");
                if !orig_t.is_empty() && !regard_t.is_empty() {
                    for tid in targets {
                        if !tid.is_empty() {
                            self.regard_as_attack_types.insert(
                                (tid, orig_t.to_string(), uname.to_string()),
                                regard_t.to_string(),
                            );
                        }
                    }
                }
            }
            "ClearRegardAsAttackType" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fallback.is_empty() {
                        targets.push(fallback);
                    }
                }
                let orig_t = map
                    .get("OriginalAttackType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uname = map.get("UniqueName").and_then(Value::as_str).unwrap_or("");
                for tid in targets {
                    self.regard_as_attack_types.retain(|k, _| {
                        !(k.0 == tid
                            && (orig_t.is_empty() || k.1 == orig_t)
                            && (uname.is_empty() || k.2 == uname))
                    });
                }
            }
            "AddRegardAsSkillType" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fallback.is_empty() {
                        targets.push(fallback);
                    }
                }
                let orig_t = map
                    .get("OriginalSkillType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let regard_t = map
                    .get("RegardSkillType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uname = map.get("UniqueName").and_then(Value::as_str).unwrap_or("");
                if !orig_t.is_empty() && !regard_t.is_empty() {
                    for tid in targets {
                        if !tid.is_empty() {
                            self.regard_as_skill_types.insert(
                                (tid, orig_t.to_string(), uname.to_string()),
                                regard_t.to_string(),
                            );
                        }
                    }
                }
            }
            "ClearRegardAsSkillType" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fallback.is_empty() {
                        targets.push(fallback);
                    }
                }
                let orig_t = map
                    .get("OriginalSkillType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let uname = map.get("UniqueName").and_then(Value::as_str).unwrap_or("");
                for tid in targets {
                    self.regard_as_skill_types.retain(|k, _| {
                        !(k.0 == tid
                            && (orig_t.is_empty() || k.1 == orig_t)
                            && (uname.is_empty() || k.2 == uname))
                    });
                }
            }
            "AddBehaviorFlagForModifier"
            | "RemoveBehaviorFlagForModifier" => self.exec_arm_add_behavior_flag_for_modifier(t, map, ctx)?,

            "SetResilience"
            | "BCOAEFIKBAO"
            | "PEMEHFIAHKI"
            | "WaitParallelTimeStamp"
            | "SetTargetUniqueName"
            | "ReleaseTargetUniqueName"
            | "OwnerEntityAddAbility"
            | "AddStageAbilityByName"
            | "StackWeakness"
            | "ClearWeakness"
            | "StackWeakResistance"
            | "AddWeakByTeamAttackType"
            | "StackStatusResistance"
            | "RemoveShield"
            | "StackShield"
            | "InitShield"
            | "ModifyShield"
            | "ModifyShieldMax"
            | "DamageStance"
            | "ReduceStanceRatio" => {
                self.execute_batch3_task(t, map, ctx)?;
            }

            "SetDynamicValueByRandom"
            | "SetEntityRelationGroup"
            | "RemoveEntityFromRelationGroup"
            | "TriggerModifierCustomEvent"
            | "StackRedStance"
            | "LMJFLOFPDLL"
            | "TriggerCustomString"
            | "GlobalModifyInsertAbilityPriority"
            | "ModifyEntityBoostPoint"
            | "RemoveModifierByBehaviorFlag"
            | "AttachSkillTypeDisable"
            | "HCKGHEOLECJ"
            | "StackCrazyAIBehavior"
            | "DFDELJOIGBJ"
            | "NKLOMENKLHK"
            | "RandomSelectInTargetList"
            | "ModifySkillPropertyByName"
            | "AddBattleExtraPropertyAddition" => {
                self.execute_batch4_task(t, map, ctx)?;
            }

            "TurnInsertAbility" | "TurnInsertAction" => self.exec_arm_turn_insert(map, ctx)?,
            "AbortInsertAbility" => {
                self.sync_views_fast();
                let ab_name = str_val(map.get("AbilityName"));
                let tgt_spec = map.get("TargetFilter").or_else(|| map.get("TargetType"));
                let targets = tgt_spec.map(|spec| resolve_target_type(self, Some(spec), ctx));
                if !ab_name.is_empty() {
                    self.abort_pending_actions(targets.as_deref(), &ab_name)?;
                }
            }
            "ExitBreakState" | "ResetStance" => {
                self.sync_views_fast();
                let is_exit_break = short_t == "ExitBreakState";
                let forbid_when_empty = map
                    .get("ForbidWhenEmpty")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let in_attack_window = self.in_after_attack || self.attack_scope_depth > 0;
                for tid in targets {
                    let tid_in_cur_attack = self
                        .pending_after_attack
                        .as_ref()
                        .is_some_and(|p| p.target_ids.iter().any(|t| t == &tid))
                        || self.settling_attack_targets.iter().any(|t| t == &tid)
                        || ctx.attack_target_ids.iter().any(|t| t == &tid);
                    let (was_broken, deferred_tdr) = self
                        .get_entity_mut(&tid)
                        .map(|e| {
                            if forbid_when_empty && e.current_toughness <= 0.0 {
                                return (false, None);
                            }
                            let wb = e.is_broken || e.current_toughness <= 0.0;
                            if is_exit_break && !wb {
                                return (false, None);
                            }
                            e.is_broken = false;
                            e.current_toughness = e.max_toughness;
                            e.current_stance_count = e.max_stance_count.max(1);
                            let mut deferred = None;
                            if wb {
                                let eff_tdr = e
                                    .phase_saved_toughness_dmg_reduction
                                    .take()
                                    .unwrap_or(e.toughness_dmg_reduction);
                                if is_exit_break
                                    && in_attack_window
                                    && tid_in_cur_attack
                                    && eff_tdr > 0.0
                                {
                                    e.toughness_dmg_reduction = 0.0;
                                    deferred = Some(eff_tdr);
                                } else {
                                    e.toughness_dmg_reduction = eff_tdr;
                                }
                            }
                            (wb, deferred)
                        })
                        .unwrap_or((false, None));
                    if let Some(eff_tdr) = deferred_tdr {
                        if !self
                            .pending_exit_break_tdr_restore
                            .iter()
                            .any(|(name, _)| name == &tid)
                        {
                            self.pending_exit_break_tdr_restore
                                .push((tid.clone(), eff_tdr));
                        }
                    }
                    if was_broken {
                        let mut br_ctx = ExecutionContext::new(tid.clone(), "");
                        br_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnEndBreak", Some(&tid), &mut br_ctx)?;
                        self.dispatch_event("OnListenEndBreak", None, &mut br_ctx)?;
                    }
                }
            }
            "PGFAJJBCMDK" => {}
            "SetStanceCount" => self.exec_arm_set_stance_count(map, ctx)?,
            "SortTargets" => {
                self.sync_views_fast();
                let include_limbo = map
                    .get("IncludeLimbo")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let prev_limbo = self.include_limbo;
                if include_limbo {
                    self.include_limbo = true;
                }
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                self.include_limbo = prev_limbo;
                if let Some(Value::Object(sc)) = map.get("SortConfig") {
                    let stype = sc.get("$type").and_then(Value::as_str).unwrap_or("");
                    if stype == "RPG.GameCore.SortByModifierDynamicFloat" {
                        let mod_name = sc
                            .get("ModifierName")
                            .and_then(|v| {
                                v.as_str().or_else(|| v.get("Value").and_then(Value::as_str))
                            })
                            .unwrap_or("");
                        let df_hash = sc
                            .get("DynamicFloatKey")
                            .and_then(parse_hash_from_value)
                            .unwrap_or(0);
                        let min_first = sc
                            .get("SortRule")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s == "MinFirst");
                        let get_min = sc
                            .get("ResolveType")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s == "GetMin");
                        targets.retain(|tid| {
                            !self
                                .modifier_engine
                                .owner_modifier_uids_slice(tid, Some(mod_name))
                                .is_empty()
                        });
                        let val_of = |w: &BattleWorld, tid: &str| -> f64 {
                            let uids = w
                                .modifier_engine
                                .owner_modifier_uids_slice(tid, Some(mod_name));
                            let mut acc: Option<f64> = None;
                            for &uid in uids {
                                if let Some(m) = w.modifier_engine.get_modifier(uid) {
                                    let v = m.dynamic_values.get(&df_hash).copied().unwrap_or(0.0);
                                    acc = Some(match acc {
                                        None => v,
                                        Some(prev) => if get_min { prev.min(v) } else { prev.max(v) },
                                    });
                                }
                            }
                            acc.unwrap_or(0.0)
                        };
                        targets.sort_by(|a, b| {
                            let va = val_of(self, a);
                            let vb = val_of(self, b);
                            if min_first {
                                va.total_cmp(&vb)
                            } else {
                                vb.total_cmp(&va)
                            }
                        });
                    }
                }
                if let Some(max_v) = map.get("MaxNumber") {
                    let max_n = self.eval_dynamic_value(Some(max_v), ctx, targets.len() as f64);
                    let cap = max_n.round_ties_even().max(0.0) as usize;
                    targets.truncate(cap);
                }
                if let Some(Value::Array(tasks)) = map.get("TaskList") {
                    for tid in targets {
                        let mut sub_ctx = ctx.clone();
                        sub_ctx.param_entity_id = Some(tid);
                        self.execute_tasks(tasks, &mut sub_ctx)?;
                    }
                }
            }
            "TriggerStanceCountDown" => self.exec_arm_trigger_stance_count_down(map, ctx)?,
            "OOCOGGMJLBN" => {
                // InitSingleBlock (1-to-1 with Python stage_ops.py::_op_init_single_block)
                let val = self
                    .eval_dynamic_value(map.get("MCNPMDPMCKM"), ctx, 0.0)
                    .max(0.0);
                if val > 0.0 {
                    if let Some(muid) = ctx.modifier_uid {
                        let owner_id_opt = self
                            .modifier_engine
                            .get_modifier_mut_preserving_flags(muid)
                            .map(|m| {
                            m.single_block_max = val;
                            m.single_block_cur = val;
                            m.dynamic_values.insert(2124040366, val);
                            m.dynamic_values.insert(-276442507, val);
                            m.owner_id.clone()
                        });
                        if let Some(owner_id) = owner_id_opt {
                            let saved_tdr = if let Some(e) = self.get_entity_mut(&owner_id) {
                                e.barrier_guarded = true;
                                e.toughness_locked = true;
                                if e.monster_phase >= 2 {
                                    let s = e
                                        .phase_saved_toughness_dmg_reduction
                                        .unwrap_or(e.toughness_dmg_reduction);
                                    e.toughness_dmg_reduction = 0.0;
                                    Some(s)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            if let Some(s) = saved_tdr {
                                if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                    m.saved_toughness_dmg_reduction = Some(s);
                                }
                            }
                            if self.diag.trace_enabled {
                                self.diag.delay_diag.push((
                                    self.current_av,
                                    owner_id,
                                    0.0,
                                    val,
                                    format!("sb_init({val:.1})"),
                                    self.current_turn_entity.clone().unwrap_or_default(),
                                    Vec::new(),
                                ));
                            }
                        }
                    }
                }
            }
            "SetMonsterPhase" => self.exec_arm_set_monster_phase(map, ctx)?,
            "SetEntityActionState" => self.exec_arm_set_entity_action_state(map, ctx)?,
            "AttachEntityDeparted" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.is_departed && e.distance_remaining < 1e11 {
                            e.saved_distance_before_departed = Some(e.distance_remaining);
                        }
                        e.is_departed = true;
                    }
                    self.ready_queue.retain(|n| n != &tid);
                    self.natural_due_names.remove(&tid);
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.attached_departed = true;
                            m.attached_departed_targets.insert(tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.static_departed = true;
                    }
                }
            }
            "AttachEntityUnselectable" => {
                self.sync_views_fast();
                let targets = if let Some(tt_spec) = map.get("TargetType") {
                    resolve_target_type(self, Some(tt_spec), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.is_unselectable = true;
                    }
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.attached_unselectable = true;
                            m.attached_unselectable_targets.insert(tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.static_unselectable = true;
                    }
                }
            }
            "RemoveEntityFromTeamFormation"
            | "AddEntityToTeamFormation" => {
                self.sync_views_fast();
                let remove = map.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.RemoveEntityFromTeamFormation");
                let fallback_spec = serde_json::json!({
                    "Alias": if ctx.modifier_owner_id.is_some() { "ModifierOwnerEntity" } else { "Caster" }
                });
                let targets = resolve_target_type(
                    self,
                    Some(map.get("TargetType").unwrap_or(&fallback_spec)),
                    ctx,
                );
                for tid in targets {
                    if remove {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.not_in_formation = true;
                            e.is_unselectable = true;
                            e.formation_index = None;
                        }
                    } else {
                        let has_other_unsel = self
                            .modifier_engine
                            .get_owner_modifier_uids(&tid, None)
                            .into_iter()
                            .any(|uid| {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .is_some_and(|m| !m.destroyed && m.attached_unselectable)
                            });
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.not_in_formation = false;
                            if !has_other_unsel && !e.static_unselectable && !e.is_stage_controller {
                                e.is_unselectable = false;
                            }
                        }
                    }
                }
            }
            "SetCharacterFormation" => {
                let ftype = map.get("Type").and_then(Value::as_str).unwrap_or("");
                let is_active = map.get("IsActive").and_then(Value::as_bool);
                if !matches!(ftype, "Anchor" | "Follow" | "Fixed")
                    && is_active != Some(false)
                    && map.get("TeamFormationIndex").is_some_and(|v| !v.is_null())
                {
                    self.sync_views_fast();
                    let fidx = self
                        .eval_dynamic_value(map.get("TeamFormationIndex"), ctx, 0.0)
                        .round_ties_even() as i32;
                    let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                    for tid in targets {
                        let has_other_unsel = self
                            .modifier_engine
                            .get_owner_modifier_uids(&tid, None)
                            .into_iter()
                            .any(|uid| {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .is_some_and(|m| !m.destroyed && m.attached_unselectable)
                            });
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.not_in_formation = false;
                            e.formation_index = Some(fidx);
                            if !has_other_unsel && !e.static_unselectable && !e.is_stage_controller {
                                e.is_unselectable = false;
                            }
                        }
                    }
                }
            }
            "SetTargetTeamLocation" => {
                let loc = map.get("Location").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    loc,
                    "KeepOnFirst" | "First" | "KeepOnLast" | "Last" | "BeforeCaster" | "AfterCaster"
                ) {
                    self.sync_views_fast();
                    let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                    let custom_caster = map
                        .get("CustomCaster")
                        .and_then(|spec| resolve_target_type(self, Some(spec), ctx).into_iter().next())
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    let mut changed = false;
                    for tid in targets {
                        let Some(cur_idx) = self.entities.iter().position(|e| e.name == tid) else {
                            continue;
                        };
                        let is_enemy = self.entities[cur_idx].is_enemy;
                        if self.entities[cur_idx].is_battle_event
                            || self.entities[cur_idx].is_countdown
                        {
                            continue;
                        }
                        let ent = self.entities.remove(cur_idx);
                        let insert_idx = match loc {
                            "KeepOnFirst" | "First" => self
                                .entities
                                .iter()
                                .position(|e| {
                                    e.is_enemy == is_enemy && !e.is_battle_event && !e.is_countdown
                                })
                                .unwrap_or(self.entities.len()),
                            "KeepOnLast" | "Last" => self
                                .entities
                                .iter()
                                .rposition(|e| {
                                    e.is_enemy == is_enemy && !e.is_battle_event && !e.is_countdown
                                })
                                .map(|i| i + 1)
                                .unwrap_or(self.entities.len()),
                            "BeforeCaster" => self
                                .entities
                                .iter()
                                .position(|e| e.name == custom_caster && e.is_enemy == is_enemy)
                                .unwrap_or(cur_idx.min(self.entities.len())),
                            "AfterCaster" => self
                                .entities
                                .iter()
                                .position(|e| e.name == custom_caster && e.is_enemy == is_enemy)
                                .map(|i| i + 1)
                                .unwrap_or(cur_idx.min(self.entities.len())),
                            _ => cur_idx.min(self.entities.len()),
                        };
                        self.entities.insert(insert_idx, ent);
                        changed = true;
                    }
                    if changed {
                        self.views_dirty_mask = u64::MAX;
                        self.views_entity_epoch = self.views_entity_epoch.wrapping_add(1);
                        self.sync_views_fast();
                    }
                }
            }
            "StackCustomUnselectable" => self.exec_arm_stack_custom_unselectable(map, ctx)?,
            "SetActionDelay" => self.exec_arm_set_action_delay(map, ctx)?,

            // ==================== Obfuscated V2 Ops (Elation / Invasion) ====================
            "DIHCJLDIMNA" => {
                self.sync_views_fast();
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let owner = ctx
                    .modifier_owner_id
                    .as_deref()
                    .unwrap_or(&ctx.caster_id);
                let qtype = map.get("PICEOEEKCIN").and_then(Value::as_str);
                let val = self.elation_points_for_query(owner, qtype);
                let mut write_spec = serde_json::Map::new();
                if let Some(sc) = map.get("AMEKHLANFKP") {
                    write_spec.insert("ContextScope".to_string(), sc.clone());
                }
                if let Some(tt) = map.get("HILNFHCPEAD") {
                    write_spec.insert("TargetType".to_string(), tt.clone());
                }
                self.write_dynamic_scoped(&write_spec, ctx, kh, val)?;
            }
            "JDOLDFECMPL" => {
                let val = self.eval_dynamic_value(map.get("AJHHCOHFIFA"), ctx, 0.0);
                let mode = map.get("FKCKKFALPBK").and_then(Value::as_str).unwrap_or("");
                match mode {
                    "DADCFBHGLOH" => self.modify_elation_points(val, true)?,
                    "NOKLNMBGACJ" => self.modify_elation_points(-val, false)?,
                    _ => self.modify_elation_points(val, false)?,
                }
            }
            "IJJGPIPMNAE" => {
                let idx = self
                    .eval_dynamic_value(map.get("DKJFDABPLCO"), ctx, 0.0)
                    .round_ties_even()
                    .max(0.0) as usize;
                let val = self.invasion_monster_params.get(idx).copied().unwrap_or(0.0);
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                if let Some(uid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.dynamic_values.insert(kh, val);
                    }
                }
                if let Some(olp) = map.get("OLPAJJAEEHH") {
                    self.sync_views_fast();
                    for tid in resolve_target_type(self, Some(olp), ctx) {
                        self.entity_dynamics.insert((tid, kh), val);
                    }
                }
            }
            "HGHNFLIFOGP" | "LMKKFPJBAFD" => {}
            "ELLFLJKDCAE" => {
                self.sync_views_fast();
                let mut pre_ev_ctx = ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                pre_ev_ctx.param_entity_id = Some(ctx.caster_id.clone());
                self.dispatch_event("OnListenBeforeElationTimeStart", None, &mut pre_ev_ctx)?;
                self.sync_views_fast();
                let raw_targets = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx);
                let excl_flags: Vec<String> = map
                    .get("HMOBDKGBECE")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();

                let mut candidates: Vec<PendingElationUnit> = Vec::new();
                for (idx, tid) in raw_targets.into_iter().enumerate() {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    let Some(ent) = self.get_entity(&tid) else {
                        continue;
                    };
                    if ent.current_hp <= 0.0 && !ent.is_infinite_hp {
                        continue;
                    }
                    if ent.avatar_change_target_id.is_some() && !ent.is_enemy {
                        continue;
                    }
                    if !excl_flags.is_empty()
                        && excl_flags
                            .iter()
                            .any(|f| self.modifier_engine.has_behavior_flag(&tid, f, None))
                    {
                        continue;
                    }
                    let Some(sk_list) = self.entity_elation_skills.get(&tid) else {
                        continue;
                    };
                    let mut chosen_sk: Option<&ElationSkillSpec> = None;
                    let mut first_elation_sk: Option<&ElationSkillSpec> = None;
                    for sk in sk_list {
                        let is_removed = ent
                            .removed_skill_tags
                            .get(&sk.sk_name)
                            .is_some_and(|tags| tags.contains(&(8, 1)));
                        if is_removed {
                            continue;
                        }
                        if first_elation_sk.is_none() {
                            first_elation_sk = Some(sk);
                        }
                        let has_dyn = ent
                            .skill_tags
                            .get(&sk.sk_name)
                            .is_some_and(|tags| tags.contains(&(8, 1)));
                        if has_dyn || sk.has_static_8_1 {
                            chosen_sk = Some(sk);
                            break;
                        }
                    }
                    let Some(sk) = chosen_sk.or(first_elation_sk) else {
                        continue;
                    };
                    if sk.entry_ability.is_empty() {
                        continue;
                    }
                    candidates.push(PendingElationUnit {
                        tid,
                        sk_name: sk.sk_name.clone(),
                        entry_ab: sk.entry_ability.clone(),
                        skill_id: sk.skill_id,
                        sp_base: sk.sp_base,
                        attack_type: sk.attack_type.clone(),
                        prio: sk.priority,
                        orig_idx: idx,
                        target_type: sk.target_type.clone(),
                    });
                }
                candidates.sort_by_key(|u| (u.prio, u.orig_idx));
                let ov_pt = self.eval_dynamic_value(map.get("CKLLHFKPACB"), ctx, -1.0);
                let custom_tag = if let Some(Value::Object(tm)) = map.get("GEIGNKLEOBD") {
                    if tm.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                        let k = tm.get("Key").and_then(Value::as_str).unwrap_or("");
                        ctx.custom_strings.get(k).cloned().unwrap_or_default()
                    } else {
                        str_val(map.get("GEIGNKLEOBD"))
                    }
                } else {
                    str_val(map.get("GEIGNKLEOBD"))
                };

                self.in_elation_time = true;
                self.elation_time_override_points = if ov_pt > 0.0 { ov_pt } else { 0.0 };
                self.elation_time_custom_tag = custom_tag.clone();
                self.elation_time_units = candidates.iter().map(|u| u.tid.clone()).collect();
                let p_strs = if !custom_tag.is_empty() && custom_tag != "-1" {
                    vec![custom_tag]
                } else {
                    Vec::new()
                };
                let mut ev_ctx = ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                ev_ctx.param_entity_id = Some(ctx.caster_id.clone());
                ev_ctx.param_strings = p_strs.clone();
                self.dispatch_event("OnListenElationTimeStart", None, &mut ev_ctx)?;
                self.enqueue_elation_start(ctx.caster_id.clone(), p_strs, candidates)?;
            }
            "NMBCOGABNMC" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx);
                let tid = targets
                    .into_iter()
                    .next()
                    .or_else(|| ctx.param_entity_id.clone())
                    .or_else(|| ctx.modifier_owner_id.clone())
                    .unwrap_or_else(|| ctx.caster_id.clone());
                let base_val = self.eval_dynamic_value(map.get("IHOPFAFJPHF"), ctx, 0.0).max(0.0);
                let prev_pending = self.pending_elation_echo_add;
                self.pending_elation_echo_add = Some(PendingElationEchoAdd {
                    base: base_val,
                    mult: 1.0,
                    bonus: 0.0,
                    flag: false,
                });
                if !tid.is_empty() {
                    let mut ev_ctx = ExecutionContext::new(tid.clone(), ctx.ability_name.clone());
                    ev_ctx.param_entity_id = Some(tid.clone());
                    ev_ctx.change_value = base_val;
                    let res = self
                        .dispatch_event("OnBeforeElationEchoPointBuffAdd", Some(&tid), &mut ev_ctx)
                        .and_then(|_| {
                            self.dispatch_event(
                                "OnListenBeforeElationEchoPointBuffAdd",
                                None,
                                &mut ev_ctx,
                            )
                        });
                    if let Err(e) = res {
                        self.pending_elation_echo_add = prev_pending;
                        return Err(e);
                    }
                }
                let pending = self.pending_elation_echo_add.unwrap_or(PendingElationEchoAdd {
                    base: base_val,
                    mult: 1.0,
                    bonus: 0.0,
                    flag: false,
                });
                self.pending_elation_echo_add = prev_pending;
                let mut final_val = (pending.base * pending.mult + pending.bonus).max(0.0);
                if !tid.is_empty() {
                    if let Some(max_cap) = self.get_entity(&tid).and_then(|e| e.elation_echo_point_max) {
                        let cur_echo = self.entity_property(&tid, "ElationEchoPoint");
                        final_val = final_val.min(max_cap - cur_echo).max(0.0);
                    }
                }
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or_else(|| dotnet_hash("_FinalAddValue"));
                if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                    td.insert(kh, final_val);
                } else {
                    ctx.local_dynamics.insert(kh, final_val);
                }
            }
            "DKHNKLPFEJN" => {
                if let Some(mut pending) = self.pending_elation_echo_add {
                    if let Some(fl) = map.get("MFIBFJPLCOG").and_then(Value::as_bool) {
                        pending.flag = fl;
                    }
                    if let Some(m_v) = map.get("EIMIIHEDKFM") {
                        pending.bonus += self.eval_dynamic_value(Some(m_v), ctx, 0.0);
                    }
                    if let Some(b_v) = map.get("PPBNKKKIIIN") {
                        pending.bonus += self.eval_dynamic_value(Some(b_v), ctx, 0.0);
                    }
                    self.pending_elation_echo_add = Some(pending);
                }
            }
            "GDBOEBBNHLP" => {
                let raw_amt = self.eval_dynamic_value(map.get("AHCBJENOJHJ"), ctx, 0.0);
                let amt = raw_amt.max(0.0);
                if amt > 0.0 {
                    self.sync_views_fast();
                    let mut targets = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx);
                    if targets.is_empty() {
                        targets.push(
                            ctx.modifier_owner_id
                                .clone()
                                .unwrap_or_else(|| ctx.caster_id.clone()),
                        );
                    }
                    let target_mname = map.get("EMFAHIBNJMP").and_then(Value::as_str).unwrap_or("");
                    let echo_hash = dotnet_hash("ElationEchoPoint");
                    for tid in targets {
                        let mut remaining = amt;
                        let mut taken_total = 0.0;
                        let uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
                        for uid in uids {
                            let (matches_mod, cur_m, has_prop) = {
                                let Some(m) = self.modifier_engine.get_modifier(uid) else {
                                    continue;
                                };
                                if m.destroyed {
                                    continue;
                                }
                                let ok = if !target_mname.is_empty() {
                                    m.name == target_mname
                                } else {
                                    m.behavior_flags.iter().any(|f| f == "ElationEchoPoint")
                                };
                                let cur = m
                                    .dynamic_values
                                    .get(&echo_hash)
                                    .copied()
                                    .or_else(|| m.properties.get("ElationEchoPoint").copied())
                                    .unwrap_or(0.0);
                                let hp = m.properties.contains_key("ElationEchoPoint");
                                (ok, cur, hp)
                            };
                            if !matches_mod || cur_m <= 0.0 {
                                continue;
                            }
                            let take = cur_m.min(remaining);
                            let new_m = (cur_m - take).max(0.0);
                            remaining -= take;
                            taken_total += take;
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                                m.dynamic_values.insert(echo_hash, new_m);
                            }
                            self.check_dynamic_value_changes(None, Some(uid), echo_hash, cur_m, new_m)?;
                            let need_prop_sync = has_prop
                                && self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .map(|m| {
                                        !m.destroyed
                                            && (m
                                                .properties
                                                .get("ElationEchoPoint")
                                                .copied()
                                                .unwrap_or(0.0)
                                                - new_m)
                                                .abs()
                                                > 1e-9
                                    })
                                    .unwrap_or(false);
                            if need_prop_sync {
                                self.modifier_engine
                                    .stack_property(uid, "ElationEchoPoint", new_m, false, true);
                                self.modifier_engine.invalidate_stat_cache(&tid);
                                self.check_property_changes(Some(&tid))?;
                            }
                            if new_m <= 1e-9
                                && self
                                    .modifier_engine
                                    .get_modifier(uid)
                                    .map(|m| !m.destroyed)
                                    .unwrap_or(false)
                            {
                                self.destroy_modifier_with_lifecycle(uid)?;
                            }
                            if remaining <= 1e-9 {
                                break;
                            }
                        }
                        if taken_total > 0.0 {
                            let mut ev_ctx =
                                ExecutionContext::new(tid.clone(), ctx.ability_name.clone());
                            ev_ctx.param_entity_id = Some(tid.clone());
                            ev_ctx.change_value = taken_total;
                            self.dispatch_event(
                                "OnListenElationEchoPointBuffRemove",
                                None,
                                &mut ev_ctx,
                            )?;
                        }
                    }
                }
            }
            "GBNPHKMEIHA" => {
                self.sync_views_fast();
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let scope = map.get("AMEKHLANFKP").and_then(Value::as_str).unwrap_or("");
                let src_type = map.get("FODBMMCKAEN").and_then(Value::as_str).unwrap_or("");
                let val = if src_type == "OriginalCurrentValue" {
                    self.pending_elation_echo_add
                        .map(|p| p.base)
                        .unwrap_or(self.elation_points)
                } else {
                    self.elation_points
                };
                if scope == "ContextAbility" || scope == "ContextTaskTemplate" {
                    if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                        td.insert(kh, val);
                    } else {
                        ctx.local_dynamics.insert(kh, val);
                    }
                } else {
                    let targets = if map.contains_key("HILNFHCPEAD") {
                        resolve_target_type(self, map.get("HILNFHCPEAD"), ctx)
                    } else {
                        vec![ctx.caster_id.clone()]
                    };
                    for tid in targets {
                        self.set_entity_dynamic_and_notify(&tid, kh, val)?;
                    }
                }
            }
            "SetDynamicValueByElationTimeSkillCount" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let cnt = self.elation_time_units.len() as f64;
                self.write_dynamic_scoped(map, ctx, kh, cnt)?;
            }
            "EGAIKBNEPOG" => {
                self.sync_views_fast();
                let targets = if map.contains_key("TargetType") || map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(
                        self,
                        map.get("TargetType").or_else(|| map.get("HILNFHCPEAD")),
                        ctx,
                    )
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let sk_key = map.get("CIDCEJCGOGB").and_then(Value::as_str).unwrap_or("").to_string();
                let pairs: Vec<(i32, i32)> = map
                    .get("DCLGGMAEMAO")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|tg| tg.as_object())
                            .map(|tm| {
                                (
                                    tm.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32,
                                    tm.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    if let Some(ent) = self.get_entity_mut(&tid) {
                        let tag_vec = ent.skill_tags.entry(sk_key.clone()).or_default();
                        for &pair in &pairs {
                            if !tag_vec.contains(&pair) {
                                tag_vec.push(pair);
                            }
                        }
                        if let Some(rem_vec) = ent.removed_skill_tags.get_mut(&sk_key) {
                            rem_vec.retain(|p| !pairs.contains(p));
                        }
                        self.mark_views_dirty();
                    }
                }
            }
            "DANFCLODJNK" => {
                self.sync_views_fast();
                let targets = if map.contains_key("TargetType") || map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(
                        self,
                        map.get("TargetType").or_else(|| map.get("HILNFHCPEAD")),
                        ctx,
                    )
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let sk_key = map.get("CIDCEJCGOGB").and_then(Value::as_str).unwrap_or("").to_string();
                let pairs: Vec<(i32, i32)> = map
                    .get("DCLGGMAEMAO")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|tg| tg.as_object())
                            .map(|tm| {
                                (
                                    tm.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32,
                                    tm.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32,
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" {
                        continue;
                    }
                    if let Some(ent) = self.get_entity_mut(&tid) {
                        if let Some(tag_vec) = ent.skill_tags.get_mut(&sk_key) {
                            tag_vec.retain(|p| !pairs.contains(p));
                        }
                        let rem_vec = ent.removed_skill_tags.entry(sk_key.clone()).or_default();
                        for &pair in &pairs {
                            if !rem_vec.contains(&pair) {
                                rem_vec.push(pair);
                            }
                        }
                        self.mark_views_dirty();
                    }
                }
            }

            "SetModifierValue" => self.exec_arm_set_modifier_value(map, ctx)?,
            "LAJIKDENEOO" => {
                self.sync_views_fast();
                let targets = if map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(self, map.get("HILNFHCPEAD"), ctx)
                } else {
                    vec![ctx.caster_id.clone()]
                };
                let kname = str_val(map.get("FHLJGDGMMHK"));
                if !kname.is_empty() {
                    let kh = dotnet_hash(&kname);
                    let delta = self.eval_dynamic_value(map.get("AJHHCOHFIFA"), ctx, 0.0);
                    let op = map
                        .get("FKCKKFALPBK")
                        .and_then(Value::as_str)
                        .unwrap_or("Add");
                    for tid in targets {
                        if tid.is_empty() {
                            continue;
                        }
                        let cur = self
                            .entity_dynamics
                            .get(&(tid.clone(), kh))
                            .copied()
                            .unwrap_or(0.0);
                        let new_val = match op {
                            "Set" => delta.max(0.0),
                            "Sub" | "Minus" => (cur - delta).max(0.0),
                            _ => (cur + delta).max(0.0),
                        };
                        if (new_val - cur).abs() > 1e-12 {
                            self.entity_dynamics.insert((tid.clone(), kh), new_val);
                            let mut ev_ctx = ExecutionContext::new(&tid, &ctx.ability_name);
                            ev_ctx.param_strings.push(kname.clone());
                            ev_ctx.change_value = new_val;
                            ev_ctx.change_value2 = new_val - cur;
                            self.dispatch_event("OnEnergyPointChange", Some(&tid), &mut ev_ctx)?;
                            self.check_dynamic_value_changes(Some(&tid), None, kh, cur, new_val)?;
                        }
                    }
                }
            }
            "DefineDynamicString" | "SetDynamicString" => {
                let key = str_val(map.get("DynamicKey").or_else(|| map.get("Key")));
                if !key.is_empty() {
                    let val_spec = map.get("Value").or_else(|| map.get("ResetValue"));
                    let val = if let Some(Value::Object(vo)) = val_spec {
                        if vo.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                            let ck = str_val(vo.get("Key"));
                            ctx.custom_strings.get(&ck).cloned().unwrap_or_default()
                        } else {
                            str_val(val_spec)
                        }
                    } else {
                        str_val(val_spec)
                    };
                    ctx.custom_strings.insert(key.clone(), val.clone());
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.by_uid.get_mut(&uid) {
                            m.custom_strings.insert(key, val);
                        }
                    }
                }
            }
            "CMFFNNENPNL" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx);
                let bind_key = str_val(map.get("HDHCKOKMAGF"));
                let is_remove = map
                    .get("ICADPILMFPK")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_remove {
                    let fake_skill_key = str_val(map.get("OFLNJBCADMN"));
                    for tid in targets {
                        let mut removed_keys = Vec::new();
                        if let Some(list) = self.bound_assist_skills.get_mut(&tid) {
                            for s in list.iter() {
                                if bind_key.is_empty() || s.bind_key == bind_key {
                                    removed_keys.push(s.fake_skill_key.clone());
                                }
                            }
                            if bind_key.is_empty() {
                                list.clear();
                            } else {
                                list.retain(|s| s.bind_key != bind_key);
                            }
                            if list.is_empty() {
                                self.bound_assist_skills.remove(&tid);
                            }
                        }
                        if !fake_skill_key.is_empty() && !removed_keys.contains(&fake_skill_key) {
                            removed_keys.push(fake_skill_key.clone());
                        }
                        for fk in removed_keys {
                            if !fk.is_empty() {
                                self.common_skills.remove(&(tid.clone(), fk));
                            }
                        }
                    }
                } else {
                    let provider_id = resolve_target_type(self, map.get("KBFPDJJLDFA"), ctx)
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    let fake_skill_key = str_val(map.get("OFLNJBCADMN"));
                    let real_skill_key = fake_skill_key
                        .strip_suffix("Fake")
                        .unwrap_or(&fake_skill_key)
                        .to_string();
                    let pool_defs = if !bind_key.is_empty() {
                        self.common_skill_pools.get(&bind_key).cloned()
                    } else {
                        None
                    };
                    for tid in targets {
                        let list = self.bound_assist_skills.entry(tid.clone()).or_default();
                        if !bind_key.is_empty() {
                            list.retain(|s| s.bind_key != bind_key);
                        }
                        list.push(crate::vm::world::BoundAssistSkill {
                            provider_id: provider_id.clone(),
                            fake_skill_key: fake_skill_key.clone(),
                            real_skill_key: real_skill_key.clone(),
                            bind_key: bind_key.clone(),
                        });
                        if let Some(ref defs) = pool_defs {
                            for sk in defs {
                                if !sk.skill_name.is_empty()
                                    && (fake_skill_key.is_empty()
                                        || sk.skill_name == fake_skill_key)
                                {
                                    self.common_skills
                                        .insert((tid.clone(), sk.skill_name.clone()), sk.clone());
                                }
                            }
                        }
                    }
                }
            }
            "ANNAJHLHKLD" => {
                self.sync_views_fast();
                let targets = if map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(self, map.get("HILNFHCPEAD"), ctx)
                } else {
                    vec![ctx.caster_id.clone()]
                };
                let add_cur = self.eval_dynamic_value(map.get("AJHHCOHFIFA"), ctx, 0.0);
                let add_max = self.eval_dynamic_value(map.get("IKGOAIEHFJD"), ctx, 0.0);
                for tid in targets {
                    let entry = self.entity_assist_energy.entry(tid).or_insert((0.0, 0.0));
                    entry.1 = (entry.1 + add_max).max(0.0);
                    if entry.1 > 0.0 {
                        entry.0 = (entry.0 + add_cur).clamp(0.0, entry.1);
                    } else {
                        entry.0 = (entry.0 + add_cur).max(0.0);
                    }
                }
            }
            "IEICGPPGDAO" => {
                // Marks assist-ignore tag on target; no direct stat mutation.
            }
            "DNMCNKCMJBD" => {
                self.sync_views_fast();
                let tid = resolve_target_type(self, map.get("HILNFHCPEAD"), ctx)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| ctx.caster_id.clone());
                let energy = self.entity_assist_energy.get(&tid).copied();
                let cur_max = self.entity_assist_counter_keys.get(&tid).copied();
                if let Some(max_k) = map.get("DPJIJDKJFJL").and_then(parse_hash_from_value) {
                    let max_val = energy
                        .map(|(_, mx)| mx)
                        .or_else(|| {
                            cur_max.and_then(|(_, mh)| self.entity_dynamics.get_str(&tid, mh))
                        })
                        .unwrap_or(0.0);
                    self.write_dynamic_scoped(map, ctx, max_k, max_val)?;
                }
                if let Some(cur_k) = map.get("NHMCBAJHOLP").and_then(parse_hash_from_value) {
                    let cur_val = energy
                        .map(|(cur, _)| cur)
                        .or_else(|| {
                            cur_max.and_then(|(ch, _)| self.entity_dynamics.get_str(&tid, ch))
                        })
                        .unwrap_or(0.0);
                    self.write_dynamic_scoped(map, ctx, cur_k, cur_val)?;
                }
            }
            "CharmUseSkill" => {
                self.sync_views_fast();
                let mut targets = resolve_target_type(self, map.get("SkillTargetType"), ctx);
                if let Some(ref ov) = self.charm_target_override {
                    if !ov.is_empty() {
                        targets = vec![ov.clone()];
                    }
                }
                let owner_id = ctx
                    .modifier_owner_id
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ctx.caster_id.clone());
                self.pending_charm_skill = Some((owner_id, targets));
            }
            "SetDynamicValueBySkillMaxHitSplitCount" => {
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let val = self.charm_skill_max_hit_count.max(1.0);
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "TriggerSkipDeadHandler" => {
                if !self.pending_skip_dead_enemies.is_empty() {
                    let skip_batch = std::mem::take(&mut self.pending_skip_dead_enemies);
                    for item in skip_batch {
                        if !self.pending_dying_entities.iter().any(|x| x.0 == item.0) {
                            self.pending_dying_entities.push(item);
                        }
                    }
                }
                let mut finalized_dead: Vec<String> = Vec::new();
                self.drain_dying_entities(&mut finalized_dead)?;
                for dead_tid in finalized_dead {
                    let still_dead = self
                        .get_entity(&dead_tid)
                        .is_some_and(|e| e.current_hp <= 0.0 && !e.is_infinite_hp && !e.in_deathrattle_limbo);
                    if still_dead {
                        let is_memosprite = self.get_entity(&dead_tid).is_some_and(|e| e.is_memosprite);
                        self.destroy_all_modifiers_with_lifecycle(&dead_tid)?;
                        if is_memosprite && self.current_turn_entity.as_deref() == Some(dead_tid.as_str()) {
                            self.current_turn_entity = None;
                        }
                    }
                }
            }
            "NIEELAKBEKI" => {
                self.sync_views_fast();
                let aid_i = map
                    .get("ACCJKGEKHKP")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .round_ties_even() as i64;
                let prop = str_val(map.get("FODBMMCKAEN"));
                let kh = map
                    .get("FHLJGDGMMHK")
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                let mut val = 0.0;
                if aid_i > 0 {
                    let aid = aid_i as u32;
                    let found_name = self
                        .entities
                        .iter()
                        .find(|e| {
                            !e.is_enemy
                                && !e.is_memosprite
                                && !e.is_countdown
                                && e.avatar_id == aid
                        })
                        .map(|e| e.name.clone());
                    if let Some(ent_name) = found_name {
                        val = self.read_property_mut(&ent_name, &prop);
                    } else if self.appended_global_avatar_ids.contains(&aid) {
                        val = self
                            .appended_global_avatar_props
                            .get(&aid)
                            .and_then(|m| m.get(&prop))
                            .copied()
                            .unwrap_or(0.0);
                    }
                }
                self.write_dynamic_scoped(map, ctx, kh, val)?;
            }
            "SetDynamicEntityParam" => {
                self.sync_views_fast();
                let key = str_val(map.get("DynamicKey"));
                let mut owners = resolve_target_type(self, map.get("ReadTargetType"), ctx);
                if owners.is_empty() {
                    let fallback = ctx
                        .modifier_owner_id
                        .as_deref()
                        .unwrap_or(ctx.caster_id.as_str());
                    if !fallback.is_empty() {
                        owners.push(fallback.to_string());
                    }
                }
                let param_spec = map.get("ParamTargetType");
                let alias = param_spec
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("Alias"))
                    .and_then(Value::as_str);
                let vals = if param_spec.is_none() || alias == Some("None") {
                    Vec::new()
                } else {
                    resolve_target_type(self, param_spec, ctx)
                };
                if !key.is_empty() {
                    for oid in owners {
                        if oid.is_empty() {
                            continue;
                        }
                        if vals.is_empty() {
                            self.dynamic_entity_params.remove(&(oid, key.clone()));
                        } else {
                            self.dynamic_entity_params
                                .insert((oid, key.clone()), vals.clone());
                        }
                    }
                }
            }
            "DestroyBattleCharacter" => self.exec_arm_destroy_battle_character(map, ctx)?,
            "SetDynamicValueByMazeBuffConfig" => {
                if let Some(Value::Object(qlist)) = map.get("QueryList") {
                    for (dk, qspec) in qlist {
                        let Some(Value::Object(qm)) = Some(qspec) else {
                            continue;
                        };
                        let mb_id = qm
                            .get("MazeBuffID")
                            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                            .unwrap_or(0);
                        let idx = qm
                            .get("Index")
                            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                            .unwrap_or(1);
                        let val = self
                            .maze_buff_params
                            .get(&mb_id)
                            .and_then(|pl| {
                                if idx >= 1 && (idx as usize) <= pl.len() {
                                    Some(pl[(idx - 1) as usize])
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0.0);
                        let kh = dotnet_hash(dk);
                        if let Some(muid) = ctx.modifier_uid {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.dynamic_values.insert(kh, val);
                            }
                        }
                        self.write_dynamic_scoped(map, ctx, kh, val)?;
                    }
                }
            }
            "SwitchByCommandType" => {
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
                let cmd_type = map
                    .get("CommandType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("ModifySP")
                    .to_string();
                let is_block = !map.get("Enable").and_then(Value::as_bool).unwrap_or(false);
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" || self.get_entity(&tid).is_none() {
                        continue;
                    }
                    if let Some(muid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                            let cmd_set = m
                                .attached_blocked_commands
                                .entry(tid.clone())
                                .or_default();
                            if is_block {
                                cmd_set.insert(cmd_type.clone());
                            } else {
                                cmd_set.remove(&cmd_type);
                            }
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        if is_block {
                            e.static_blocked_command_types.insert(cmd_type.clone());
                        } else {
                            e.static_blocked_command_types.remove(&cmd_type);
                        }
                    }
                    self.recompute_entity_blocked_commands(&tid);
                }
            }
            "SetDynamicValueByWorldLevel" => {
                let key = crate::vm::predicates::str_val(
                    map.get("DynamicKey").or_else(|| map.get("Key")),
                );
                let kh = dotnet_hash(&key);
                self.write_dynamic_scoped(map, ctx, kh, 6.0)?;
            }
            "SetDynamicValueByWaveStageCount" => {
                let kh = map
                    .get("WriteToKey")
                    .or_else(|| map.get("DynamicKey"))
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                if kh != 0 {
                    self.write_dynamic_scoped(map, ctx, kh, self.current_wave as f64)?;
                }
            }
            "SetDynamicValueByBreakBaseDamage" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .or_else(|| map.get("WriteToKey"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                if kh != 0 {
                    let read_targets = map
                        .get("ReadTargetType")
                        .or_else(|| map.get("TargetType"))
                        .map(|tt| resolve_target_type(self, Some(tt), ctx))
                        .unwrap_or_else(|| {
                            if ctx.caster_id.is_empty() {
                                Vec::new()
                            } else {
                                vec![ctx.caster_id.clone()]
                            }
                        });
                    let lvl = read_targets
                        .first()
                        .and_then(|tid| self.get_entity(tid))
                        .map(|e| e.level)
                        .unwrap_or(80);
                    let val = crate::damage::avatar_break_base_damage(lvl);
                    self.write_dynamic_scoped(map, ctx, kh, val)?;
                }
            }
            "SetDynamicValueByFormationIndex" => {
                self.sync_views_fast();
                let kh = map
                    .get("DynamicKey")
                    .or_else(|| map.get("Key"))
                    .and_then(parse_hash_from_value)
                    .unwrap_or(0);
                if kh != 0 {
                    let read_targets = resolve_target_type(
                        self,
                        map.get("ReadTargetType").or_else(|| map.get("TargetType")),
                        ctx,
                    );
                    let idx_val = read_targets
                        .first()
                        .and_then(|tid| self.get_entity(tid))
                        .map(|e| {
                            if let Some(fi) = e.formation_index {
                                fi as f64
                            } else {
                                self.entities
                                    .iter()
                                    .filter(|x| x.is_enemy == e.is_enemy && !x.is_countdown && !x.is_battle_event)
                                    .position(|x| x.name == e.name)
                                    .unwrap_or(0) as f64
                            }
                        })
                        .unwrap_or(0.0);
                    self.write_dynamic_scoped(map, ctx, kh, idx_val)?;
                }
            }
            "RedirectActionDelayChange" => {
                self.sync_views_fast();
                let from_targets = resolve_target_type(self, map.get("FromTargetType"), ctx);
                let is_cancel = map.get("IsCancel").and_then(Value::as_bool).unwrap_or(false);
                if is_cancel {
                    for ft in from_targets {
                        self.action_delay_redirects.remove(&ft);
                    }
                } else if let Some(to_tid) =
                    resolve_target_type(self, map.get("ToTargetType"), ctx)
                        .into_iter()
                        .next()
                {
                    for ft in from_targets {
                        if !ft.is_empty() && ft != "__LEVEL__" && !to_tid.is_empty() && ft != to_tid {
                            self.action_delay_redirects.insert(ft, to_tid.clone());
                        }
                    }
                }
            }
            "ChangeCharacterRowData" => self.exec_arm_change_character_row_data(map, ctx)?,
            "GBCBJOBGHNO" | "GIFBHKAGPEG" | "MHJOIIOMENF" => {}

            // Known presentation / audited obfuscated no-op tasks vs. truly unhandled tasks.
            _ => {
                if !t.is_empty() && !crate::vm::prunable::is_known_noop_task(t) {
                    *self
                        .unhandled_task_counts
                        .entry(t.to_string())
                        .or_insert(0) += 1;
                    if self.strict_unknown_tasks {
                        return Err(format!("Unimplemented Task type: {t}"));
                    }
                }
            }
        }

        Ok(())
    }


    pub(crate) fn resolve_retarget_matches(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<Vec<String>, String> {
        self.sync_views_fast();
        let targets_dying_state = |tspec: Option<&Value>| -> bool {
            let Some(Value::Object(tm)) = tspec else {
                return false;
            };
            if tm.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.TargetQuery") {
                if let Some(mask) = tm.get("AliveStateMask").and_then(Value::as_str) {
                    if mask.contains("Bit_Dying")
                        || mask.contains("Bit_Deathrattle")
                        || mask.contains("Dead")
                    {
                        return true;
                    }
                }
            }
            tm.get("Alias")
                .and_then(Value::as_str)
                .is_some_and(|a| a.contains("DyingCharacter"))
        };
        let may_deal_damage = map
            .get("TaskList")
            .is_some_and(|tl| self.json_task_may_deal_damage(tl, ctx, 0));
        let prev_suppress = ctx.suppress_damage_retarget_oracle;
        ctx.suppress_damage_retarget_oracle = prev_suppress || !may_deal_damage;
        let mut candidates = resolve_target_type(self, map.get("TargetType"), ctx);
        ctx.suppress_damage_retarget_oracle = prev_suppress;
        if !self.include_limbo && !targets_dying_state(map.get("TargetType")) {
            candidates.retain(|cid| {
                !self.get_entity(cid).is_some_and(|e| {
                    e.current_hp <= 0.0 && !e.is_infinite_hp && e.in_deathrattle_limbo
                })
            });
        }
        let pred = map.get("Predicate");
        let mut matched = Vec::with_capacity(candidates.len());
        for cid in candidates {
            let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(cid.clone()));
            ctx.param_entity_stack.push(prev_p1.clone());
            let r = eval_predicate(self, pred, ctx);
            ctx.param_entity_stack.pop();
            ctx.param_entity_id = prev_p1;
            if r? {
                matched.push(cid);
            }
        }
        if let Some(max_num) = map.get("MaxNumber") {
            let cap = self
                .eval_dynamic_value(Some(max_num), ctx, matched.len() as f64)
                .round_ties_even()
                .max(0.0) as usize;
            if map.get("ByRandom").and_then(Value::as_bool).unwrap_or(false)
                && cap > 0
                && !matched.is_empty()
                && map.get("TaskList").is_some_and(Self::json_uses_param_entity)
            {
                if cap == 1 {
                    if let Some(ref ov) = self.charm_target_override {
                        if let Some(pos) = matched.iter().position(|x| x == ov) {
                            let v = matched.remove(pos);
                            matched.insert(0, v);
                        }
                    }
                }
                let caster_is_enemy = self
                    .get_entity(&ctx.caster_id)
                    .is_some_and(|e| e.is_enemy);
                let enemy_cands: Vec<String> = matched
                    .iter()
                    .filter(|cid| self.get_entity(cid).is_some_and(|e| e.is_enemy))
                    .cloned()
                    .collect();
                let light_cands: Vec<String> = matched
                    .iter()
                    .filter(|cid| self.get_entity(cid).is_some_and(|e| !e.is_enemy))
                    .cloned()
                    .collect();
                let pick_caster = ctx
                    .modifier_owner_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&ctx.caster_id);
                if caster_is_enemy
                    && !light_cands.is_empty()
                    && self.current_turn_entity.as_deref() == Some(ctx.caster_id.as_str())
                    && !self.oracle.enemy_target_plan.is_empty()
                {
                    if !self.oracle.current_enemy_skill_has_damage {
                        matched.clear();
                    } else {
                        let bounce_picked = if cap == 1
                            && light_cands.len() > 1
                            && self.has_enemy_retarget_oracle()
                        {
                            self.pick_enemy_retarget_oracle(pick_caster, &light_cands)
                        } else {
                            None
                        };
                        if let Some(picked) = bounce_picked {
                            if let Some(pos) = matched.iter().position(|x| x == &picked) {
                                if pos > 0 {
                                    let v = matched.remove(pos);
                                    matched.insert(0, v);
                                }
                            }
                        } else {
                        let now_av = self.current_av;
                        let mut picked_order: Vec<String> = Vec::new();
                        for (p_av, p_enemy, subs) in &self.oracle.enemy_target_plan {
                            if (p_av - now_av).abs() < 1.0
                                && (p_enemy.is_empty() || p_enemy == &ctx.caster_id)
                            {
                                if let Some(tlist) = subs
                                    .get(self.oracle.current_enemy_sub_idx)
                                    .or_else(|| subs.first())
                                {
                                    for t in tlist {
                                        if matched.iter().any(|m| m == t)
                                            && !picked_order.iter().any(|p| p == t)
                                        {
                                            picked_order.push(t.clone());
                                        }
                                    }
                                }
                                if !picked_order.is_empty() {
                                    break;
                                }
                            }
                        }
                        if !picked_order.is_empty() {
                            let rest: Vec<String> = matched
                                .into_iter()
                                .filter(|x| !picked_order.contains(x))
                                .collect();
                            matched = picked_order;
                            matched.extend(rest);
                        } else if light_cands.len() > cap {
                            if let Some(picked) = self.pick_ally_retarget_oracle(pick_caster, &light_cands) {
                                if let Some(pos) = matched.iter().position(|x| x == &picked) {
                                    if pos > 0 {
                                        let v = matched.remove(pos);
                                        matched.insert(0, v);
                                    }
                                }
                            }
                        }
                        }
                    }
                } else if matched.len() > cap
                    && enemy_cands.len() > cap
                    && self.has_enemy_retarget_oracle()
                {
                    // An ally passive installed on a teammate acts with the passive
                    // caster's identity (e.g. a marked follow-up attacker), while the
                    // modifier owner is only the teammate whose attack triggered it.
                    // Observed retarget outcomes are keyed by the acting caster.
                    let acting_caster = ctx.caster_id.as_str();
                    let mut want_mods = Vec::new();
                    if let Some(tl) = map.get("TaskList") {
                        Self::collect_task_modifier_names(tl, &mut want_mods);
                    }
                    let picked = if !may_deal_damage {
                        let mut p =
                            self.pick_bound_followup_retarget_oracle(acting_caster, &enemy_cands);
                        if p.is_none() && !want_mods.is_empty() {
                            p = self.pick_mod_add_retarget_oracle(pick_caster, &enemy_cands, &want_mods);
                        }
                        p
                    } else {
                        let mut p =
                            self.pick_bound_followup_retarget_oracle(acting_caster, &enemy_cands);
                        if p.is_none() {
                            p = self.pick_enemy_retarget_oracle(pick_caster, &enemy_cands);
                        }
                        if p.is_none() && acting_caster != pick_caster {
                            p = self.pick_enemy_retarget_oracle(acting_caster, &enemy_cands);
                        }
                        if p.is_none() && !want_mods.is_empty() {
                            p = self.pick_mod_add_retarget_oracle(
                                pick_caster,
                                &enemy_cands,
                                &want_mods,
                            );
                        }
                        p
                    };
                    if let Some(picked) = picked {
                        if let Some(pos) = matched.iter().position(|x| x == &picked) {
                            if pos > 0 {
                                let v = matched.remove(pos);
                                matched.insert(0, v);
                            }
                        }
                    }
                } else if cap == 1
                    && enemy_cands.len() == 1
                    && pred.and_then(|p| p.get("$type")).and_then(Value::as_str)
                        != Some("RPG.GameCore.ByIsContainModifier")
                    && self.has_enemy_retarget_oracle()
                {
                    let acting_caster = ctx.caster_id.as_str();
                    let _ = self.pick_bound_followup_retarget_oracle(acting_caster, &enemy_cands);
                } else if enemy_cands.is_empty() && light_cands.len() > cap {
                    let mut picked = self.pick_ally_retarget_oracle(pick_caster, &light_cands);
                    if picked.is_none() && self.has_enemy_retarget_oracle() {
                        let mut want_mods = Vec::new();
                        if let Some(tl) = map.get("TaskList") {
                            Self::collect_task_modifier_names(tl, &mut want_mods);
                        }
                        if !want_mods.is_empty() {
                            picked = self.pick_mod_add_retarget_oracle(
                                pick_caster,
                                &light_cands,
                                &want_mods,
                            );
                        }
                    }
                    if let Some(picked) = picked {
                        if let Some(pos) = matched.iter().position(|x| x == &picked) {
                            if pos > 0 {
                                let v = matched.remove(pos);
                                matched.insert(0, v);
                            }
                        }
                    }
                }
            }
            matched.truncate(cap);
        } else if map.get("ByRandom").and_then(Value::as_bool).unwrap_or(false)
            && matched.len() >= 2
            && !self.oracle.enemy_death_order_oracle.is_empty()
            && map.get("TaskList").is_some_and(Self::json_uses_param_entity)
        {
            let cur_av = self.current_av;
            let mut rank: FxHashMap<&str, usize> = FxHashMap::default();
            for (idx, (d_av, ename)) in self.oracle.enemy_death_order_oracle.iter().enumerate() {
                if (d_av - cur_av).abs() <= 0.10
                    && matched.iter().any(|c| c == ename)
                    && !rank.contains_key(ename.as_str())
                {
                    rank.insert(ename.as_str(), idx);
                }
            }
            if rank.len() >= 2 {
                let fallback = self.oracle.enemy_death_order_oracle.len() + 1;
                let mut indexed: Vec<(usize, usize, String)> = matched
                    .into_iter()
                    .enumerate()
                    .map(|(orig_i, nm)| {
                        let r = rank.get(nm.as_str()).copied().unwrap_or(fallback);
                        (r, orig_i, nm)
                    })
                    .collect();
                indexed.sort_by_key(|(r, orig_i, _)| (*r, *orig_i));
                matched = indexed.into_iter().map(|(_, _, nm)| nm).collect();
            }
        }
        Ok(matched)
    }


}

#[cfg(test)]
#[path = "executor_tests.rs"]
mod tests;
