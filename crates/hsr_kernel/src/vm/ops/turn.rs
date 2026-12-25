#![allow(unused_imports)]
use crate::damage::{calculate_damage, CritMode, DamageBreakdown, DamageInput};
use crate::entity::{Entity, EntityId};
use crate::expr::{dotnet_hash, eval_compiled_expr};
use crate::priority_table::{ActionKind, ActionScheduleCategory, DamageType, FollowUpPhase};
use crate::scheduler::{
    ActionScheduler, ScheduledActionIntent, SchedulerEntityInfo, SchedulerWorld,
};
use crate::sp::SkillPointManager;
use crate::status::{StatType, StatusCategory, StatusManager, StatusTagMask};
use crate::vm::executor::{
    resolve_custom_str, AvatarChangeBlueprint, BattleEventBlueprint, BattleEventSkillMeta,
    BattleWorld, CommonSkillDef, DamageEventRecord, ElationSkillSpec, PendingAfterAttack,
    PendingElationEchoAdd, PendingElationStart, PendingElationUnit, PendingInsertAbility,
    PendingInsertAction, PendingInsertElationUnit, ScheduledPayload, ServantBlueprint,
    SkillPropertyOverride, SummonMonsterBlueprint,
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

pub(crate) struct EnqueueSchedulerWorld {
    entities: Vec<SchedulerEntityInfo>,
    pending_deathrattle_together: i32,
}

impl SchedulerWorld for EnqueueSchedulerWorld {
    fn entities(&self) -> &[SchedulerEntityInfo] {
        &self.entities
    }

    fn is_next_wave_ready_for_transition(&self) -> bool {
        false
    }

    fn pending_deathrattle_together(&self) -> i32 {
        self.pending_deathrattle_together
    }
}

impl BattleWorld {
    pub(crate) fn value_has_wait_timestamp(v: &Value) -> bool {
        match v {
            Value::Array(arr) => arr.iter().any(Self::value_has_wait_timestamp),
            Value::Object(m) => {
                if m.get("$type").and_then(Value::as_str) == Some("RPG.GameCore.WaitParallelTimeStamp") {
                    return true;
                }
                for k in ["TaskList", "SuccessTaskList", "FailedTaskList", "FailTaskList"] {
                    if let Some(Value::Array(sub)) = m.get(k) {
                        if sub.iter().any(Self::value_has_wait_timestamp) {
                            return true;
                        }
                    }
                }
                false
            }
            _ => false,
        }
    }

    pub(crate) fn tasks_have_wait_timestamp(tasks: &[Value]) -> bool {
        tasks.iter().any(Self::value_has_wait_timestamp)
    }

    pub(crate) fn exec_trigger_parallel_ability(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &ExecutionContext,
    ) -> Result<(), String> {
        let mut entries: Vec<&serde_json::Map<String, Value>> = Vec::new();
        if let Some(Value::Array(plist)) = map.get("ParallelAbilityList") {
            for item in plist {
                if let Some(im) = item.as_object() {
                    entries.push(im);
                }
            }
        }
        if entries.is_empty() && map.get("AbilityName").is_some() {
            entries.push(map);
        }
        let mut resolved_calls: Vec<(String, String, Vec<String>, f64)> = Vec::new();
        for entry in entries {
            let ab_name = str_val(entry.get("AbilityName"));
            if ab_name.is_empty() || ab_name.ends_with("_Camera") || ab_name.contains("_Camera_") {
                continue;
            }
            self.sync_views_fast();
            let targets = resolve_target_type(self, entry.get("TargetType"), ctx);
            if targets.is_empty() {
                continue;
            }
            let inherent = if entry.get("AbilityInherentTargetType").is_some() {
                resolve_target_type(self, entry.get("AbilityInherentTargetType"), ctx)
            } else {
                Vec::new()
            };
            let delay = if entry.contains_key("Delay") {
                self.eval_dynamic_value(entry.get("Delay"), ctx, 0.0)
            } else {
                0.0
            };
            for tid in targets {
                let child_targets = if !inherent.is_empty() {
                    inherent.clone()
                } else {
                    vec![tid.clone()]
                };
                resolved_calls.push((ab_name.clone(), tid, child_targets, delay));
            }
        }
        if resolved_calls.is_empty() {
            return Ok(());
        }
        let mut need_timeline = resolved_calls.iter().any(|(_, _, _, d)| *d > 0.0);
        if !need_timeline {
            for (ab_name, _, _, _) in &resolved_calls {
                if let Some(ab) = self.bundle.abilities.get(ab_name) {
                    if Self::tasks_have_wait_timestamp(&ab.on_start) {
                        need_timeline = true;
                        break;
                    }
                }
            }
        }
        if !need_timeline {
            for (ab_name, tid, child_targets, _) in resolved_calls {
                let mut sub = ExecutionContext::new(tid, ab_name.clone());
                sub.ability_target_ids = child_targets;
                sub.skill_target_ids = ctx.skill_target_ids.clone();
                sub.attack_target_ids = ctx.attack_target_ids.clone();
                sub.current_skill_type = ctx.current_skill_type.clone();
                sub.current_attack_type = ctx.current_attack_type.clone();
                self.execute_ability(&ab_name, sub, "OnStart")?;
            }
            return Ok(());
        }

        struct ParallelBranch {
            order: usize,
            base_time: f64,
            cur_time: f64,
            wake_time: f64,
            ab_name: String,
            tid: String,
            on_add: std::sync::Arc<[Value]>,
            on_start: std::sync::Arc<[Value]>,
            branch_ctx: ExecutionContext,
            frames: Vec<(std::sync::Arc<[Value]>, usize, ExecutionContext)>,
            started: bool,
        }

        let mut queue: Vec<ParallelBranch> = Vec::new();
        for (idx_call, (ab_name, tid, child_targets, delay)) in resolved_calls.into_iter().enumerate() {
            let Some(ab) = self.bundle.abilities.get(&ab_name) else {
                continue;
            };
            let eff_targets = if ab.target_info_type == "SkillTargetEntityList" && !ctx.skill_target_ids.is_empty() {
                ctx.skill_target_ids.clone()
            } else {
                child_targets
            };
            let mut b_ctx = ExecutionContext::new(tid.clone(), ab_name.clone());
            for &(dh, dv) in &ab.default_dynamic_floats {
                b_ctx.local_dynamics.entry(dh).or_insert(dv);
            }
            b_ctx.ability_target_ids = eff_targets.clone();
            b_ctx.skill_target_ids = if !ctx.skill_target_ids.is_empty() {
                ctx.skill_target_ids.clone()
            } else {
                eff_targets
            };
            b_ctx.current_skill_type = ctx.current_skill_type.clone();
            b_ctx.current_attack_type = ctx.current_attack_type.clone();
            queue.push(ParallelBranch {
                order: idx_call,
                base_time: delay,
                cur_time: delay,
                wake_time: delay,
                ab_name,
                tid,
                on_add: ab.on_add.clone(),
                on_start: ab.on_start.clone(),
                branch_ctx: b_ctx,
                frames: Vec::new(),
                started: false,
            });
        }

        while !queue.is_empty() {
            let mut best_idx = 0usize;
            for i in 1..queue.len() {
                let ord = queue[i]
                    .wake_time
                    .total_cmp(&queue[best_idx].wake_time)
                    .then_with(|| queue[i].order.cmp(&queue[best_idx].order));
                if ord.is_lt() {
                    best_idx = i;
                }
            }
            let mut br = queue.swap_remove(best_idx);
            br.cur_time = br.wake_time;
            if !br.started {
                br.started = true;
                if !br.on_add.is_empty() && self.added_abilities.insert((br.tid.clone(), br.ab_name.clone())) {
                    self.execute_tasks(&br.on_add, &mut br.branch_ctx)?;
                }
                if !br.on_start.is_empty() {
                    br.frames.push((br.on_start.clone(), 0, br.branch_ctx.clone()));
                }
            }
            let mut requeued = false;
            while let Some(frame) = br.frames.last_mut() {
                if frame.1 >= frame.0.len() {
                    br.frames.pop();
                    continue;
                }
                let t_item = frame.0[frame.1].clone();
                frame.1 += 1;
                let Some(tm) = t_item.as_object() else {
                    continue;
                };
                let tt = tm.get("$type").and_then(Value::as_str).unwrap_or("");
                if tt == "RPG.GameCore.WaitParallelTimeStamp" {
                    let target_t = br.base_time + self.eval_dynamic_value(tm.get("WaitTime"), &frame.2, 0.0);
                    if target_t > br.cur_time + 1e-9 {
                        br.cur_time = target_t;
                        br.wake_time = target_t;
                        requeued = true;
                        break;
                    }
                    continue;
                }
                if tt == "RPG.GameCore.PredicateTaskList" && Self::value_has_wait_timestamp(&t_item) {
                    self.sync_views_fast();
                    let cond = eval_predicate(self, tm.get("Predicate"), &frame.2)?; 
                    let sub_list = if cond {
                        tm.get("SuccessTaskList")
                    } else {
                        tm.get("FailedTaskList").or_else(|| tm.get("FailTaskList"))
                    };
                    if let Some(Value::Array(arr)) = sub_list {
                        if !arr.is_empty() {
                            let f_ctx_clone = frame.2.clone();
                            br.frames.push((std::sync::Arc::from(arr.as_slice()), 0, f_ctx_clone));
                        }
                    }
                    continue;
                }
                if tt == "RPG.GameCore.IncludeTaskListTemplate" {
                    let owned_tpl;
                    let tpl_name = match tm.get("Name").or_else(|| tm.get("TemplateName")) {
                        Some(Value::String(s)) => s.as_str(),
                        other => {
                            owned_tpl = str_val(other);
                            owned_tpl.as_str()
                        }
                    };
                    if !tpl_name.is_empty() {
                        let mod_name_opt = frame
                            .2
                            .modifier_uid
                            .and_then(|u| self.modifier_engine.get_modifier(u))
                            .map(|m| m.name.as_str());
                        if let Some(tpl_tasks) = self
                            .bundle
                            .find_template(tpl_name, &frame.2.ability_name, mod_name_opt)
                        {
                            if Self::tasks_have_wait_timestamp(&tpl_tasks) {
                                let sub_ctx = self.build_template_sub_ctx(tm, &frame.2, tpl_name);
                                br.frames.push((tpl_tasks, 0, sub_ctx));
                                continue;
                            }
                        }
                    }
                }
                self.execute_task(&t_item, &mut frame.2)?;
            }
            if requeued {
                queue.push(br);
            }
        }
        Ok(())
    }

    pub(crate) fn build_template_sub_ctx(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &ExecutionContext,
        tpl_name: &str,
    ) -> ExecutionContext {
        let mut sub = ctx.clone();
        let is_super_break = tpl_name.contains("SuperBreak");
        let dyn_map = map.get("DynamicValues").and_then(Value::as_object);
        if is_super_break || dyn_map.is_some() {
            let td = std::sync::Arc::make_mut(
                sub.template_dynamics
                    .get_or_insert_with(|| std::sync::Arc::new(FxHashMap::default())),
            );
            if is_super_break {
                td.entry(-949434255).or_insert(-1.0);
            }
            if let Some(dmap) = dyn_map {
                for (dk, dv) in dmap {
                    let v = self.eval_dynamic_value(Some(dv), ctx, 0.0);
                    let h = dotnet_hash(dk);
                    sub.local_dynamics.insert(h, v);
                    td.insert(h, v);
                }
            }
        }
        if let Some(Value::Object(smap)) = map.get("DynamicStrings") {
            for (sk, sv) in smap {
                sub.custom_strings
                    .insert(sk.clone(), resolve_custom_str(Some(sv), ctx));
            }
        }
        if let Some(Value::Object(seqs)) = map.get("TemplateParamSequences") {
            if !seqs.is_empty() {
                let target = sub
                    .template_param_sequences
                    .get_or_insert_with(|| std::sync::Arc::new(FxHashMap::default()));
                let target_map = std::sync::Arc::make_mut(target);
                for (pk, pv) in seqs {
                    if let Some(arr) = pv
                        .as_array()
                        .or_else(|| pv.get("TaskList").and_then(Value::as_array))
                    {
                        target_map.insert(pk.clone(), std::sync::Arc::from(arr.as_slice()));
                    }
                }
            }
        }
        if let Some(pt) = map.get("ParamTarget") {
            self.sync_views_fast();
            let resolved = resolve_target_type(self, Some(pt), ctx);
            if let Some(first) = resolved.first() {
                sub.param_entity_id = Some(first.clone());
            }
            sub.template_param_targets = resolved;
            sub.template_param_target_spec = Some(std::sync::Arc::new(pt.clone()));
        }
        sub
    }

    pub(crate) fn exec_include_template(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let owned_tpl;
        let tpl_name = match map.get("Name").or_else(|| map.get("TemplateName")) {
            Some(Value::String(s)) => s.as_str(),
            other => {
                owned_tpl = str_val(other);
                owned_tpl.as_str()
            }
        };
        if tpl_name.is_empty() {
            return Ok(());
        }
        let mod_name_opt = ctx
            .modifier_uid
            .and_then(|u| self.modifier_engine.get_modifier(u))
            .map(|m| m.name.as_str());
        let Some((tasks, ctasks)) = self
            .bundle
            .find_compiled_template(tpl_name, &ctx.ability_name, mod_name_opt)
        else {
            return Ok(());
        };
        if self.track_action_tags && !self.action_template_tags.iter().any(|s| s == tpl_name) {
            self.action_template_tags.push(tpl_name.to_string());
        }
        let saved_td = ctx.template_dynamics.clone();
        let mut shadowed_ld: Vec<(i32, Option<f64>)> = Vec::new();
        let saved_cs = if ctx.custom_strings.is_empty() {
            None
        } else {
            Some(ctx.custom_strings.clone())
        };
        let saved_tps = ctx.template_param_sequences.clone();
        let saved_p1 = ctx.param_entity_id.clone();
        let saved_tpt = if ctx.template_param_targets.is_empty() {
            None
        } else {
            Some(ctx.template_param_targets.clone())
        };
        let saved_tpts = ctx.template_param_target_spec.clone();

        let is_super_break = tpl_name.contains("SuperBreak");
        let dyn_map = map.get("DynamicValues").and_then(Value::as_object);
        let s_map = map.get("DynamicStrings").and_then(Value::as_object);
        let seqs_map = map
            .get("TemplateParamSequences")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty());
        let pt_spec = map.get("ParamTarget");

        // Evaluate all RHS expressions BEFORE mutating `ctx` so semantics match `build_template_sub_ctx`.
        let eval_dyns: Vec<(i32, f64)> = match dyn_map {
            Some(dmap) => dmap
                .iter()
                .map(|(dk, dv)| (dotnet_hash(dk), self.eval_dynamic_value(Some(dv), ctx, 0.0)))
                .collect(),
            None => Vec::new(),
        };
        let eval_strs: Vec<(String, String)> = match s_map {
            Some(sm) => sm
                .iter()
                .map(|(sk, sv)| (sk.clone(), resolve_custom_str(Some(sv), ctx)))
                .collect(),
            None => Vec::new(),
        };
        let eval_pt = if let Some(pt) = pt_spec {
            self.sync_views_fast();
            Some(resolve_target_type(self, Some(pt), ctx))
        } else {
            None
        };

        if is_super_break || !eval_dyns.is_empty() {
            let td = std::sync::Arc::make_mut(
                ctx.template_dynamics
                    .get_or_insert_with(|| std::sync::Arc::new(FxHashMap::default())),
            );
            if is_super_break {
                td.entry(-949434255).or_insert(-1.0);
            }
            for (h, v) in eval_dyns {
                let prev = ctx.local_dynamics.insert(h, v);
                if !shadowed_ld.iter().any(|(k, _)| *k == h) {
                    shadowed_ld.push((h, prev));
                }
                td.insert(h, v);
            }
        }
        for (sk, sv) in eval_strs {
            ctx.custom_strings.insert(sk, sv);
        }
        if let Some(seqs) = seqs_map {
            let target = ctx
                .template_param_sequences
                .get_or_insert_with(|| std::sync::Arc::new(FxHashMap::default()));
            let target_map = std::sync::Arc::make_mut(target);
            for (pk, pv) in seqs {
                if let Some(arr) = pv
                    .as_array()
                    .or_else(|| pv.get("TaskList").and_then(Value::as_array))
                {
                    target_map.insert(pk.clone(), std::sync::Arc::from(arr.as_slice()));
                }
            }
        }
        if let (Some(pt), Some(resolved)) = (pt_spec, eval_pt) {
            if let Some(first) = resolved.first() {
                ctx.param_entity_id = Some(first.clone());
            }
            ctx.template_param_targets = resolved;
            ctx.template_param_target_spec = Some(std::sync::Arc::new(pt.clone()));
        }

        // Note: damage_data & heal_data mutations intentionally stay on `ctx`.
        let r = if self.oracle.v2_modifier_oracle_enabled && tasks.len() >= 2 {
            self.execute_tasks(&tasks, ctx)
        } else {
            self.execute_compiled_tasks(&ctasks, ctx)
        };

        ctx.template_dynamics = saved_td;
        for (h, prev) in shadowed_ld.into_iter().rev() {
            if let Some(pv) = prev {
                ctx.local_dynamics.insert(h, pv);
            } else {
                ctx.local_dynamics.remove(&h);
            }
        }
        if let Some(p) = saved_cs {
            ctx.custom_strings = p;
        } else if !ctx.custom_strings.is_empty() {
            ctx.custom_strings.clear();
        }
        ctx.template_param_sequences = saved_tps;
        ctx.param_entity_id = saved_p1;
        if let Some(p) = saved_tpt {
            ctx.template_param_targets = p;
        } else if !ctx.template_param_targets.is_empty() {
            ctx.template_param_targets.clear();
        }
        ctx.template_param_target_spec = saved_tpts;
        r
    }

    pub(crate) fn exec_compiled_include_template(
        &mut self,
        tpl: &crate::vm::ir::CompiledIncludeTemplate,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let mod_name_opt = ctx
            .modifier_uid
            .and_then(|u| self.modifier_engine.get_modifier(u))
            .map(|m| m.name.as_str());
        let Some((tasks, ctasks)) = self
            .bundle
            .find_compiled_template(&tpl.name, &ctx.ability_name, mod_name_opt)
        else {
            return Ok(());
        };
        let saved_td = ctx.template_dynamics.clone();
        let mut shadowed_ld: Vec<(i32, Option<f64>)> = Vec::new();
        let saved_cs = if ctx.custom_strings.is_empty() {
            None
        } else {
            Some(ctx.custom_strings.clone())
        };
        let saved_tps = ctx.template_param_sequences.clone();
        let saved_p1 = ctx.param_entity_id.clone();
        let saved_tpt = if ctx.template_param_targets.is_empty() {
            None
        } else {
            Some(ctx.template_param_targets.clone())
        };
        let saved_tpts = ctx.template_param_target_spec.clone();

        // Evaluate all RHS expressions BEFORE mutating `ctx` so semantics match `build_template_sub_ctx`.
        let n_dyns = tpl.dyn_values.len();
        if tpl.is_super_break || n_dyns > 0 {
            if n_dyns <= 8 {
                let mut stack_buf = [(0i32, 0.0f64); 8];
                for (i, (dk_h, spec)) in tpl.dyn_values.iter().enumerate() {
                    stack_buf[i] = (*dk_h, spec.eval(|h| self.resolve_hash_value(h, ctx), 0.0));
                }
                let td = std::sync::Arc::make_mut(
                ctx.template_dynamics
                    .get_or_insert_with(|| std::sync::Arc::new(FxHashMap::default())),
            );
                if tpl.is_super_break {
                    td.entry(-949434255).or_insert(-1.0);
                }
                for &(h, v) in &stack_buf[..n_dyns] {
                    let prev = ctx.local_dynamics.insert(h, v);
                    if !shadowed_ld.iter().any(|(k, _)| *k == h) {
                        shadowed_ld.push((h, prev));
                    }
                    td.insert(h, v);
                }
            } else {
                let eval_dyns: Vec<(i32, f64)> = tpl
                    .dyn_values
                    .iter()
                    .map(|(dk_h, spec)| {
                        (*dk_h, spec.eval(|h| self.resolve_hash_value(h, ctx), 0.0))
                    })
                    .collect();
                let td = std::sync::Arc::make_mut(
                ctx.template_dynamics
                    .get_or_insert_with(|| std::sync::Arc::new(FxHashMap::default())),
            );
                if tpl.is_super_break {
                    td.entry(-949434255).or_insert(-1.0);
                }
                for (h, v) in eval_dyns {
                    ctx.local_dynamics.insert(h, v);
                    td.insert(h, v);
                }
            }
        }

        // Note: damage_data & heal_data mutations intentionally stay on `ctx`.
        let r = if self.oracle.v2_modifier_oracle_enabled && tasks.len() >= 2 {
            self.execute_tasks(&tasks, ctx)
        } else {
            self.execute_compiled_tasks(&ctasks, ctx)
        };

        ctx.template_dynamics = saved_td;
        for (h, prev) in shadowed_ld.into_iter().rev() {
            if let Some(pv) = prev {
                ctx.local_dynamics.insert(h, pv);
            } else {
                ctx.local_dynamics.remove(&h);
            }
        }
        if let Some(p) = saved_cs {
            ctx.custom_strings = p;
        } else if !ctx.custom_strings.is_empty() {
            ctx.custom_strings.clear();
        }
        ctx.template_param_sequences = saved_tps;
        ctx.param_entity_id = saved_p1;
        if let Some(p) = saved_tpt {
            ctx.template_param_targets = p;
        } else if !ctx.template_param_targets.is_empty() {
            ctx.template_param_targets.clear();
        }
        ctx.template_param_target_spec = saved_tpts;
        r
    }

    pub(crate) fn resolve_targets_or_owner_fallback(
        &self,
        tgt_spec: Option<&Value>,
        ctx: &ExecutionContext,
    ) -> Vec<String> {
        if tgt_spec.is_some() {
            return resolve_target_type(self, tgt_spec, ctx);
        }
        let fallback = ctx
            .modifier_owner_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&ctx.caster_id);
        if fallback.is_empty() {
            Vec::new()
        } else {
            vec![fallback.to_string()]
        }
    }

    pub(crate) fn exec_add_common_skill_pool(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let pool_name = map.get("MBDAKKKPKCG").and_then(Value::as_str).unwrap_or("");
        if pool_name.is_empty() {
            return;
        }
        let Some(skills) = self.common_skill_pools.get(pool_name).cloned() else {
            return;
        };
        let tgt_spec = map.get("TargetType").or_else(|| map.get("HILNFHCPEAD"));
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" || self.get_entity(&tid).is_none() {
                continue;
            }
            for sk in &skills {
                if sk.skill_name.is_empty() {
                    continue;
                }
                self.common_skills
                    .insert((tid.clone(), sk.skill_name.clone()), sk.clone());
            }
        }
    }

    pub(crate) fn exec_remap_control_skill_mapping(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let ctrl_type = map
            .get("GFNJJEFJKPD")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("ControlSkill03");
        let sk_key = map.get("IPOJMHGKIEH").and_then(Value::as_str).unwrap_or("");
        let tgt_spec = map.get("TargetType").or_else(|| map.get("HILNFHCPEAD"));
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            let key = (tid, ctrl_type.to_string());
            if !sk_key.is_empty() {
                self.control_skill_mapping.insert(key, sk_key.to_string());
            } else {
                self.control_skill_mapping.remove(&key);
            }
        }
    }

    pub(crate) fn exec_reset_control_skill_mapping(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let reset_common = map
            .get("JHLNDMMBMJP")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !reset_common {
            return;
        }
        let tgt_spec = map.get("TargetType").or_else(|| map.get("HILNFHCPEAD"));
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            let to_remove: Vec<(String, String)> = self
                .control_skill_mapping
                .iter()
                .filter(|((owner, _), sk_key)| {
                    owner == &tid && self.common_skills.contains_key(&(tid.clone(), (*sk_key).clone()))
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in to_remove {
                self.control_skill_mapping.remove(&k);
            }
        }
    }

    pub(crate) fn exec_auto_use_ultra_skill(&mut self, map: &serde_json::Map<String, Value>, ctx: &ExecutionContext) {
        let bind_names: Vec<String> = map
            .get("BindUltraSkillNames")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let tgt_spec = map.get("Target").or_else(|| map.get("TargetType"));
        let enable = map.get("Enable").and_then(Value::as_bool).unwrap_or(true);
        if bind_names.is_empty() {
            let owner_id = ctx
                .modifier_owner_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&ctx.caster_id);
            if !owner_id.is_empty() && owner_id != "__LEVEL__" {
                let is_player_avatar = self.get_entity(owner_id).is_some_and(|e| {
                    !e.is_enemy && !e.is_battle_event && !e.is_countdown && !e.is_dummy && !e.is_memosprite
                });
                if is_player_avatar {
                    return;
                }
                if enable {
                    self.auto_use_entity_ultra_skills
                        .insert(owner_id.to_string(), tgt_spec.cloned());
                } else {
                    self.auto_use_entity_ultra_skills.remove(owner_id);
                }
            }
            return;
        }
        let targets = self.resolve_targets_or_owner_fallback(tgt_spec, ctx);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            if !enable {
                if let Some(cur_set) = self.auto_use_bound_ultra_skills.get_mut(&tid) {
                    for n in &bind_names {
                        cur_set.remove(n);
                    }
                    if cur_set.is_empty() {
                        self.auto_use_bound_ultra_skills.remove(&tid);
                    }
                }
            } else {
                let cur_set = self.auto_use_bound_ultra_skills.entry(tid).or_default();
                for n in &bind_names {
                    cur_set.insert(n.clone());
                }
            }
        }
    }

    pub fn find_common_skill(&self, actor_id: &str, skill_id: i32) -> Option<(String, CommonSkillDef)> {
        for ((tid, sk_name), def) in &self.common_skills {
            if tid == actor_id && def.skill_id == skill_id {
                return Some((sk_name.clone(), def.clone()));
            }
        }
        None
    }

    pub fn is_common_skill_usable(&mut self, tid: &str, def: &CommonSkillDef) -> bool {
        if def.usable_conditions.is_empty() {
            return true;
        }
        self.sync_views_fast();
        let mut u_ctx = ExecutionContext::new(tid, &def.entry_ability);
        u_ctx.modifier_owner_id = Some(tid.to_string());
        for c in &def.usable_conditions {
            let pred = c.get("UsableCondition").unwrap_or(c);
            if pred.is_null() {
                continue;
            }
            match eval_predicate(self, Some(pred), &u_ctx) {
                Ok(true) => {}
                _ => return false,
            }
        }
        true
    }

    pub fn can_cast_common_skill(&mut self, actor_id: &str, skill_id: i32) -> bool {
        let alive = self
            .get_entity(actor_id)
            .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
        if !alive {
            return false;
        }
        let Some((_sk_name, def)) = self.find_common_skill(actor_id, skill_id) else {
            return false;
        };
        self.is_common_skill_usable(actor_id, &def)
    }


    pub(crate) fn build_enqueue_scheduler_world(&self) -> EnqueueSchedulerWorld {
        let entities = self
            .entities
            .iter()
            .map(|e| SchedulerEntityInfo {
                name: e.name.clone(),
                avatar_id: e.avatar_id,
                is_enemy: e.is_enemy,
                is_countdown: e.is_countdown,
                is_battle_event: e.is_battle_event,
                is_unselectable: e.is_unselectable,
                is_alive: e.current_hp > 0.0 || e.is_infinite_hp,
                in_deathrattle_limbo: e.in_deathrattle_limbo,
                pending_deathrattle_actions: e.pending_deathrattle_actions,
                follow_up_phase: e.follow_up_phase,
                master_name: e.master_name.clone(),
            })
            .collect();
        EnqueueSchedulerWorld {
            entities,
            pending_deathrattle_together: self.pending_deathrattle_together,
        }
    }

    pub(crate) fn default_targets_for(&self, actor_name: &str, actor_is_enemy: bool) -> Vec<String> {
        let mut candidates: Vec<&Entity> = self
            .entities
            .iter()
            .filter(|e| {
                !e.is_countdown
                    && !e.is_battle_event
                    && !e.is_unselectable
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
                    && e.is_enemy != actor_is_enemy
            })
            .collect();
        if candidates.is_empty() {
            return vec![actor_name.to_string()];
        }
        if !actor_is_enemy {
            let cur_wave = self.current_wave;
            let policy = self
                .get_entity(actor_name)
                .and_then(|e| {
                    e.wave_enemy_target_policies
                        .get(&cur_wave)
                        .map(String::as_str)
                        .or(e.enemy_target_policy.as_deref())
                        .or_else(|| {
                            e.master_name
                                .as_deref()
                                .and_then(|m| self.get_entity(m))
                                .and_then(|me| {
                                    me.wave_enemy_target_policies
                                        .get(&cur_wave)
                                        .map(String::as_str)
                                        .or(me.enemy_target_policy.as_deref())
                                })
                        })
                })
                .unwrap_or("boss");
            match policy {
                "center" => {
                    candidates.sort_by_key(|e| e.spawn_seq);
                    return vec![candidates[candidates.len() / 2].name.clone()];
                }
                "lowest_hp" => {
                    candidates.sort_by(|a, b| {
                        a.current_hp
                            .total_cmp(&b.current_hp)
                            .then_with(|| a.base_max_hp.total_cmp(&b.base_max_hp))
                    });
                    return vec![candidates[0].name.clone()];
                }
                "unbroken" => {
                    candidates.sort_by(|a, b| {
                        let ua = !a.is_broken && a.max_toughness > 0.0;
                        let ub = !b.is_broken && b.max_toughness > 0.0;
                        ub.cmp(&ua)
                            .then_with(|| b.is_boss.cmp(&a.is_boss))
                            .then_with(|| b.current_toughness.total_cmp(&a.current_toughness))
                            .then_with(|| b.current_hp.total_cmp(&a.current_hp))
                    });
                    return vec![candidates[0].name.clone()];
                }
                "broken" => {
                    candidates.sort_by(|a, b| {
                        b.is_broken
                            .cmp(&a.is_broken)
                            .then_with(|| b.is_boss.cmp(&a.is_boss))
                            .then_with(|| b.current_hp.total_cmp(&a.current_hp))
                    });
                    return vec![candidates[0].name.clone()];
                }
                "adds" => {
                    candidates.sort_by(|a, b| {
                        a.is_boss
                            .cmp(&b.is_boss)
                            .then_with(|| a.base_max_hp.total_cmp(&b.base_max_hp))
                            .then_with(|| a.current_hp.total_cmp(&b.current_hp))
                    });
                    return vec![candidates[0].name.clone()];
                }
                _ => {
                    candidates.sort_by(|a, b| {
                        b.is_boss
                            .cmp(&a.is_boss)
                            .then_with(|| b.base_max_hp.total_cmp(&a.base_max_hp))
                            .then_with(|| b.current_hp.total_cmp(&a.current_hp))
                    });
                    return vec![candidates[0].name.clone()];
                }
            }
        }
        candidates.into_iter().map(|e| e.name.clone()).collect()
    }

    pub(crate) fn enqueue_insert_ability(&mut self, ins: PendingInsertAbility) {
        let pid = self.next_payload_id;
        self.next_payload_id += 1;
        let targets = if ins.target_ids.is_empty() {
            let is_en = self
                .get_entity(&ins.actor_id)
                .is_some_and(|e| e.is_enemy);
            self.default_targets_for(&ins.actor_id, is_en)
        } else {
            ins.target_ids
        };
        let is_elation_skill = ins.skill_type == "Elation"
            && ins.priority_key != "StartElationTime"
            && ins.priority_key != "RestartElationTime";
        self.scheduled_payloads.insert(
            pid,
            ScheduledPayload::Ability {
                actor_name: ins.actor_id.clone(),
                ability_name: ins.ability_name.clone(),
                target_ids: targets,
                skill_type: ins.skill_type,
                attack_type: ins.attack_type,
                dynamic_values: ins.dynamic_values,
                custom_strings: ins.custom_strings,
                abort_behavior_flags: ins.abort_behavior_flags,
                active_predicate: ins.active_predicate,
                pred_ctx: ins.pred_ctx,
            },
        );
        let category = if is_elation_skill {
            ActionScheduleCategory::ElationSkill
        } else if crate::priority_table::is_follow_up_key(&ins.priority_key)
            || ins.priority_key == "Character_ChainSkill"
        {
            ActionScheduleCategory::FollowUp
        } else {
            ActionScheduleCategory::ImmediateExtraTurn
        };
        let action_kind = if category == ActionScheduleCategory::FollowUp {
            ActionKind::FollowUp
        } else {
            ActionKind::Talent
        };
        let is_enemy_caster = ins.actor_id != "__LEVEL__"
            && self.get_entity(&ins.actor_id).is_some_and(|e| e.is_enemy);
        let has_dead_abort = is_enemy_caster && !ins.allow_limbo;
        let sw = self.build_enqueue_scheduler_world();
        self.scheduler.enqueue(
            &sw,
            ScheduledActionIntent {
                payload_id: pid,
                actor_id: ins.actor_id,
                name: ins.ability_name,
                category,
                phase: FollowUpPhase::Normal,
                action_kind,
                skill_id: 0,
                enqueue_seq: 0,
                publish_execute_event: false,
                preempt_follow_up: false,
                immediate_priority: 10,
                priority_key: Some(ins.priority_key),
                allow_limbo: ins.allow_limbo,
                abort_on_wave_clear: false,
                has_dead_abort,
            },
        );
    }

    pub fn enqueue_insert_action(&mut self, act: PendingInsertAction) {
        let pid = self.next_payload_id;
        self.next_payload_id += 1;
        let actor_id = act.actor_id.clone();
        let name = act.name.clone();
        let category = act.category;
        let action_kind = act.action_kind;
        let abort_on_wave_clear = act.abort_on_wave_clear;
        self.scheduled_payloads
            .insert(pid, ScheduledPayload::InsertAction { action: act });
        let sw = self.build_enqueue_scheduler_world();
        self.scheduler.enqueue(
            &sw,
            ScheduledActionIntent {
                payload_id: pid,
                actor_id,
                name,
                category,
                phase: FollowUpPhase::Normal,
                action_kind,
                skill_id: 0,
                enqueue_seq: 0,
                publish_execute_event: false,
                preempt_follow_up: false,
                immediate_priority: 10,
                priority_key: None,
                allow_limbo: false,
                abort_on_wave_clear,
                has_dead_abort: false,
            },
        );
    }

    pub(crate) fn trigger_elation_wait_end(&mut self) -> Result<(), String> {
        if self.elation_time_wait_end_fired {
            return Ok(());
        }
        self.elation_time_wait_end_fired = true;
        let be_id = self.elation_time_be_id.clone();
        let p_strs = self.elation_time_p_strs.clone();
        let mut ev_ctx = ExecutionContext::new(be_id.clone(), String::new());
        ev_ctx.param_entity_id = Some(be_id.clone());
        ev_ctx.param_strings = p_strs.clone();
        self.dispatch_event("OnListenElationTimeWaitEnd", None, &mut ev_ctx)?;
        let pid = self.next_payload_id;
        self.next_payload_id += 1;
        self.scheduled_payloads.insert(
            pid,
            ScheduledPayload::EndElationTime {
                be_id: be_id.clone(),
                p_strs,
            },
        );
        let sw = self.build_enqueue_scheduler_world();
        self.scheduler.enqueue(
            &sw,
            ScheduledActionIntent {
                payload_id: pid,
                actor_id: be_id,
                name: "EndElationTime".to_string(),
                category: ActionScheduleCategory::ImmediateExtraTurn,
                phase: FollowUpPhase::Normal,
                action_kind: ActionKind::Talent,
                skill_id: 0,
                enqueue_seq: 0,
                publish_execute_event: false,
                preempt_follow_up: false,
                immediate_priority: 10,
                priority_key: Some("LevelPerformAvatarInsert".to_string()),
                allow_limbo: true,
                abort_on_wave_clear: false,
                has_dead_abort: false,
            },
        );
        Ok(())
    }

    pub(crate) fn enqueue_elation_start(
        &mut self,
        be_id: String,
        param_strings: Vec<String>,
        units: Vec<PendingElationUnit>,
    ) -> Result<(), String> {
        self.elation_time_be_id = be_id;
        self.elation_time_p_strs = param_strings;
        self.elation_time_remaining = units.len();
        self.elation_time_wait_end_fired = false;
        if units.is_empty() {
            self.trigger_elation_wait_end()?;
        } else {
            for u in units {
                let pid = self.next_payload_id;
                self.next_payload_id += 1;
                let tid = u.tid.clone();
                let entry_ab = u.entry_ab.clone();
                let skill_id = u.skill_id;
                self.scheduled_payloads
                    .insert(pid, ScheduledPayload::ElationUnit { unit: u });
                let sw = self.build_enqueue_scheduler_world();
                self.scheduler.enqueue(
                    &sw,
                    ScheduledActionIntent {
                        payload_id: pid,
                        actor_id: tid,
                        name: entry_ab,
                        category: ActionScheduleCategory::ImmediateExtraTurn,
                        phase: FollowUpPhase::Normal,
                        action_kind: ActionKind::Talent,
                        skill_id: skill_id.max(0) as u32,
                        enqueue_seq: 0,
                        publish_execute_event: false,
                        preempt_follow_up: false,
                        immediate_priority: 10,
                        priority_key: Some("UseElationSkill".to_string()),
                        allow_limbo: true,
                        abort_on_wave_clear: false,
                        has_dead_abort: false,
                    },
                );
            }
        }
        Ok(())
    }

    pub fn count_pending_actions(&self, actor_id: &str, ability_name: &str) -> usize {
        self.scheduler.count_pending_actions(actor_id, ability_name)
    }

    pub fn has_pending_elation_insert(&self) -> bool {
        self.scheduler.has_pending_elation_insert()
    }

    pub fn has_pending_non_limbo_insert(&self, actor_id: &str) -> bool {
        self.scheduler.has_pending_non_limbo_insert(actor_id)
    }

    pub fn abort_pending_actions(
        &mut self,
        actor_ids: Option<&[String]>,
        ability_name: &str,
    ) -> Result<usize, String> {
        if ability_name.is_empty() {
            return Ok(0);
        }
        let removed = self.scheduler.abort_pending_actions(actor_ids, ability_name);
        if removed > 0 {
            let deferred_names: Vec<String> = self
                .entities
                .iter()
                .filter(|e| !e.deferred_insert_death_killer.is_empty())
                .map(|e| e.name.clone())
                .collect();
            for name in deferred_names {
                if !self.has_pending_non_limbo_insert(&name) {
                    self.finalize_deferred_insert_death(&name)?;
                }
            }
        }
        Ok(removed)
    }


    pub(crate) fn execute_batch3_task(
        &mut self,
        ttype: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        match ttype {
            "RPG.GameCore.SetResilience" | "RPG.GameCore.WaitParallelTimeStamp" => {}

            "BCOAEFIKBAO" => {
                let rate = self.eval_dynamic_value(map.get("OJGEEODEMMO"), ctx, 1.0).clamp(0.0, 1.0);
                let val = self.eval_dynamic_value(map.get("MCNPMDPMCKM"), ctx, 0.0).max(0.0);
                let pred = map.get("GODIODIIBNC").cloned();
                let tb_hash = dotnet_hash("MDF_TeamBlockValue");
                if let Some(uid) = ctx.modifier_uid {
                    let prev = self
                        .modifier_engine
                        .get_modifier(uid)
                        .map(|m| m.dynamic_values.get(&tb_hash).copied().unwrap_or(m.team_block_cur));
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.team_block_rate = rate;
                        m.team_block_max = val;
                        m.team_block_cur = val;
                        m.team_block_predicate = pred;
                        m.dynamic_values.insert(tb_hash, val);
                    }
                    if let Some(old_v) = prev {
                        self.check_dynamic_value_changes(None, Some(uid), tb_hash, old_v, val)?;
                    }
                }
            }

            "PEMEHFIAHKI" => {
                let mfunc = map.get("HJOALLKGNGP").and_then(Value::as_str).unwrap_or("Set");
                let val = self.eval_dynamic_value(map.get("MIOOGEBNBGL"), ctx, 0.0);
                let tb_hash = dotnet_hash("MDF_TeamBlockValue");
                if let Some(uid) = ctx.modifier_uid {
                    let info = if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        let cur = m.team_block_cur;
                        let old_dv = m.dynamic_values.get(&tb_hash).copied().unwrap_or(cur);
                        let new_val = match mfunc {
                            "Add" => (cur + val).max(0.0),
                            "Sub" | "Minus" => (cur - val).max(0.0),
                            _ => val.max(0.0),
                        };
                        m.team_block_cur = new_val;
                        m.team_block_max = m.team_block_max.max(new_val);
                        m.dynamic_values.insert(tb_hash, new_val);
                        Some((m.owner_id.clone(), old_dv, new_val))
                    } else {
                        None
                    };
                    if let Some((oid, old_dv, new_val)) = info {
                        self.modifier_engine.invalidate_stat_cache(&oid);
                        self.check_dynamic_value_changes(None, Some(uid), tb_hash, old_dv, new_val)?;
                    }
                }
            }

            "RPG.GameCore.SetTargetUniqueName" => {
                self.sync_views_fast();
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let uname = map
                    .get("UniqueName")
                    .and_then(|v| {
                        v.as_object()
                            .and_then(|o| o.get("RawString"))
                            .and_then(Value::as_str)
                            .or_else(|| v.as_str())
                    })
                    .unwrap_or("")
                    .to_string();
                if !uname.is_empty() && !targets.is_empty() {
                    self.named_targets_map.insert(uname, targets);
                }
            }

            "RPG.GameCore.ReleaseTargetUniqueName" => {
                let uname = map
                    .get("UniqueName")
                    .and_then(|v| {
                        v.as_object()
                            .and_then(|o| o.get("RawString"))
                            .and_then(Value::as_str)
                            .or_else(|| v.as_str())
                    })
                    .unwrap_or("");
                if !uname.is_empty() {
                    self.named_targets_map.remove(uname);
                }
            }

            "RPG.GameCore.OwnerEntityAddAbility" => {
                self.sync_views_fast();
                let ab_name = str_val(map.get("AbilityName"));
                if !ab_name.is_empty() {
                    let targets = if map.contains_key("TargetType") {
                        resolve_target_type(self, map.get("TargetType"), ctx)
                    } else {
                        vec![ctx
                            .modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())]
                    };
                    let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
                    if let Some(Value::Object(dvs)) = map.get("DynamicValues") {
                        for (dk, dv) in dvs {
                            let val = self.eval_dynamic_num(dv, ctx, 0.0);
                            init_dyn.insert(dotnet_hash(dk), val);
                        }
                    }
                    let on_add: std::sync::Arc<[Value]> = self
                        .bundle
                        .abilities
                        .get(&ab_name)
                        .map(|a| a.on_add.clone())
                        .unwrap_or_else(|| std::sync::Arc::from([]));
                    for tid in targets {
                        if tid.is_empty() {
                            continue;
                        }
                        for (&kh, &val) in &init_dyn {
                            self.set_equip_dynamic(tid.clone(), ab_name.clone(), kh, val);
                            if tid != "__LEVEL__" {
                                self.entity_dynamics.insert((tid.clone(), kh), val);
                            }
                        }
                        if !on_add.is_empty() {
                            let mut sub_ctx = ctx.clone();
                            sub_ctx.caster_id = tid.clone();
                            sub_ctx.ability_name = ab_name.clone();
                            sub_ctx.ability_target_ids = vec![tid.clone()];
                            sub_ctx.modifier_owner_id = Some(tid);
                            sub_ctx.local_dynamics = init_dyn.clone();
                            self.execute_tasks(&on_add, &mut sub_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.AddStageAbilityByName" => {
                self.sync_views_fast();
                let ab_name = str_val(map.get("StageAbilityName"));
                if !ab_name.is_empty() {
                    let owner = "__LEVEL__";
                    let can_replace = map
                        .get("CanReplace")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let has_existing = self
                        .equip_dynamics
                        .values()
                        .any(|entries| entries.iter().any(|(o, a, _)| o == owner && a == &ab_name));
                    if can_replace || !has_existing {
                        if can_replace {
                            for entries in self.equip_dynamics.values_mut() {
                                entries.retain(|(o, a, _)| !(o == owner && a == &ab_name));
                            }
                        }
                        if let Some(Value::Object(dvs)) = map.get("DynamicValues") {
                            for (dk, dv) in dvs {
                                let val = self.eval_dynamic_num(dv, ctx, 0.0);
                                let kh = dotnet_hash(dk);
                                self.set_equip_dynamic(owner.to_string(), ab_name.clone(), kh, val);
                            }
                        }
                    }
                    let on_add: std::sync::Arc<[Value]> = self
                        .bundle
                        .abilities
                        .get(&ab_name)
                        .map(|a| a.on_add.clone())
                        .unwrap_or_else(|| std::sync::Arc::from([]));
                    if !on_add.is_empty() {
                        let add_key = (owner.to_string(), ab_name.clone());
                        if can_replace || !self.added_abilities.contains(&add_key) {
                            self.added_abilities.insert(add_key);
                            let mut add_ctx = ExecutionContext::new(owner, &ab_name);
                            add_ctx.ability_target_ids = vec![owner.to_string()];
                            self.execute_tasks(&on_add, &mut add_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.StackWeakness" => {
                self.sync_views_fast();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let op_type = map
                    .get("OPType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Override")
                    .to_string();
                let norm_list: Vec<String> = map
                    .get("WeakList")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(normalize_element)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(muid) = ctx.modifier_uid {
                    for tid in targets {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                            m.stacked_weaknesses
                                .entry(tid.clone())
                                .or_default()
                                .push((op_type.clone(), norm_list.clone()));
                        }
                        self.recompute_entity_weaknesses(&tid, false);
                    }
                    self.mark_views_dirty();
                } else {
                    for tid in targets {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            match op_type.as_str() {
                                "Override" => e.weaknesses = norm_list.clone(),
                                "Add" | "Attach" => {
                                    for el in &norm_list {
                                        if !e.weaknesses.contains(el) {
                                            e.weaknesses.push(el.clone());
                                        }
                                    }
                                }
                                "Remove" | "Clear" | "ClearAttach" => {
                                    e.weaknesses.retain(|w| !norm_list.contains(w));
                                }
                                "Protected" => {
                                    e.toughness_locked = true;
                                    for el in &norm_list {
                                        e.protected_weaknesses.insert(el.clone());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    self.mark_views_dirty();
                }
            }

            "RPG.GameCore.ClearWeakness" => {
                self.sync_views_fast();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let raw_op = map.get("OPType").and_then(Value::as_str).unwrap_or("");
                let clear_op = match raw_op {
                    "Protected" => "ClearProtected",
                    "Attach" => "ClearAttach",
                    "Secret" => "ClearSecret",
                    _ => "Clear",
                };
                if clear_op != "ClearSecret" {
                    let norm_list: Vec<String> = map
                        .get("WeakList")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(normalize_element)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(muid) = ctx.modifier_uid {
                        for tid in targets {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.stacked_weaknesses
                                    .entry(tid.clone())
                                    .or_default()
                                    .push((clear_op.to_string(), norm_list.clone()));
                            }
                            self.recompute_entity_weaknesses(&tid, false);
                        }
                        self.mark_views_dirty();
                    } else {
                        for tid in targets {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                if clear_op == "ClearProtected" {
                                    e.toughness_locked = false;
                                } else {
                                    e.weaknesses.retain(|w| !norm_list.contains(w));
                                }
                            }
                        }
                        self.mark_views_dirty();
                    }
                }
            }

            "RPG.GameCore.StackWeakResistance" => {
                self.sync_views_fast();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let stype = map
                    .get("StackType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Delta")
                    .to_string();
                let mut entries: Vec<(String, String, f64)> = Vec::new();
                if let Some(arr) = map.get("StackResistanceList").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(obj) = item.as_object() {
                            let dt = obj.get("DamageType").and_then(Value::as_str).unwrap_or("");
                            let elem = normalize_element(dt);
                            if !elem.is_empty() {
                                let val = obj
                                    .get("Value")
                                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                                    .unwrap_or(0.0);
                                entries.push((stype.clone(), elem.to_string(), val));
                            }
                        }
                    }
                }
                if !entries.is_empty() {
                    if let Some(muid) = ctx.modifier_uid {
                        for tid in targets {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.weak_resistance_deltas
                                    .entry(tid.clone())
                                    .or_default()
                                    .extend(entries.clone());
                            }
                            self.recompute_entity_damage_res(&tid);
                        }
                    } else {
                        for tid in targets {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                for (st, elem, val) in &entries {
                                    if st == "Delta" {
                                        let d = if !e.is_enemy {
                                            0.0
                                        } else if e.weaknesses.iter().any(|w| normalize_element(w) == elem) {
                                            0.0
                                        } else {
                                            0.20
                                        };
                                        *e.damage_res.entry(elem.clone()).or_insert(d) += *val;
                                    } else {
                                        e.damage_res.insert(elem.clone(), *val);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.AddWeakness" => {
                self.sync_views_fast();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let dt = map
                    .get("DamageType")
                    .and_then(|v| {
                        v.as_str()
                            .or_else(|| v.get("DamageType").and_then(Value::as_str))
                            .or_else(|| v.get("Value").and_then(Value::as_str))
                    })
                    .unwrap_or("");
                let elem = normalize_element(dt);
                let has_res_delta = map.contains_key("ResistanceDeltaValue");
                let res_delta = map
                    .get("ResistanceDeltaValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                if !elem.is_empty() {
                    if let Some(muid) = ctx.modifier_uid {
                        for tid in targets {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.stacked_weaknesses
                                    .entry(tid.clone())
                                    .or_default()
                                    .push(("Add".to_string(), vec![elem.to_string()]));
                                if has_res_delta && res_delta.abs() > 1e-12 {
                                    m.weak_resistance_deltas
                                        .entry(tid.clone())
                                        .or_default()
                                        .push(("Delta".to_string(), elem.to_string(), res_delta));
                                }
                            }
                            self.recompute_entity_weaknesses(&tid, false);
                            self.mark_views_dirty();
                            if has_res_delta {
                                self.recompute_entity_damage_res(&tid);
                            }
                        }
                    } else {
                        for tid in targets {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                if !e.weaknesses.iter().any(|w| normalize_element(w) == elem) {
                                    e.weaknesses.push(elem.to_string());
                                }
                                if has_res_delta && res_delta.abs() > 1e-12 {
                                    let d = if !e.is_enemy { 0.0 } else { 0.20 };
                                    *e.damage_res.entry(elem.to_string()).or_insert(d) += res_delta;
                                }
                            }
                        }
                        self.mark_views_dirty();
                    }
                }
            }

            "RPG.GameCore.AddWeakByTeamAttackType" => {
                self.sync_views_fast();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let has_res_delta = map.contains_key("ResistanceDeltaValue");
                let res_delta = map
                    .get("ResistanceDeltaValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                let max_count = map
                    .get("AddWeakCountMax")
                    .map(|v| self.eval_dynamic_num(v, ctx, 1.0))
                    .unwrap_or(1.0)
                    .round()
                    .max(1.0) as usize;
                let ret_keys: Vec<String> = map
                    .get("ReturnWeakType")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let prefer_raw = map
                    .get("PreferWeak")
                    .and_then(|v| {
                        v.as_object()
                            .and_then(|o| o.get("DamageType"))
                            .and_then(Value::as_str)
                            .or_else(|| v.as_str())
                    })
                    .unwrap_or("");
                let prefer_elem = normalize_element(prefer_raw);
                let weak_bitmask = |el: &str| -> Option<i32> {
                    match el {
                        "Physical" => Some(1),
                        "Fire" => Some(2),
                        "Ice" => Some(4),
                        "Lightning" | "Thunder" => Some(8),
                        "Wind" => Some(16),
                        "Quantum" => Some(32),
                        "Imaginary" => Some(64),
                        _ => None,
                    }
                };
                let avatars: Vec<(&str, &str, bool)> = self
                    .entities
                    .iter()
                    .filter(|e| {
                        !e.is_enemy
                            && !e.is_countdown
                            && !e.is_battle_event
                            && !e.is_memosprite
                    })
                    .map(|e| (e.name.as_str(), e.element.as_str(), e.current_hp > 0.0))
                    .collect();
                let any_alive = avatars.iter().any(|(_, _, alive)| *alive);
                let mut team_elems: Vec<String> = Vec::new();
                for (_, raw_el, alive) in &avatars {
                    if any_alive && !*alive {
                        continue;
                    }
                    let el = normalize_element(raw_el);
                    if weak_bitmask(el).is_some() && !team_elems.iter().any(|x| x == el) {
                        team_elems.push(el.to_string());
                    }
                }
                let caster_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.clone()
                } else {
                    ctx.modifier_uid
                        .and_then(|u| self.modifier_engine.get_modifier(u))
                        .map(|m| m.caster_id.clone())
                        .unwrap_or_default()
                };
                let on_no_new_weak = map.get("OnNoNewWeak").and_then(Value::as_array).cloned();
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" || self.get_entity(&tid).is_none() {
                        continue;
                    }
                    if let Some(muid) = ctx.modifier_uid {
                        let had_prev = self.modifier_engine.get_modifier(muid).is_some_and(|m| {
                            m.stacked_weaknesses.contains_key(&tid)
                                || m.weak_resistance_deltas.contains_key(&tid)
                        });
                        if had_prev {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.stacked_weaknesses.remove(&tid);
                                m.weak_resistance_deltas.remove(&tid);
                            }
                            self.recompute_entity_weaknesses(&tid, false);
                            self.mark_views_dirty();
                            self.recompute_entity_damage_res(&tid);
                        }
                    }
                    let cur_weak: FxHashSet<String> = self
                        .get_entity(&tid)
                        .map(|e| {
                            e.weaknesses
                                .iter()
                                .map(|w| normalize_element(w).to_string())
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut missing: Vec<String> = team_elems
                        .iter()
                        .filter(|el| !cur_weak.contains(el.as_str()))
                        .cloned()
                        .collect();
                    if !prefer_elem.is_empty() {
                        if let Some(pos) = missing.iter().position(|el| el == prefer_elem) {
                            let p = missing.remove(pos);
                            missing.insert(0, p);
                        }
                    }
                    let chosen: Vec<String> = missing.into_iter().take(max_count).collect();
                    if !caster_id.is_empty() && !ret_keys.is_empty() {
                        for (idx, rk) in ret_keys.iter().enumerate() {
                            let val = chosen
                                .get(idx)
                                .and_then(|el| weak_bitmask(el))
                                .unwrap_or(0) as f64;
                            self.entity_dynamics.insert((caster_id.clone(), dotnet_hash(rk)), val);
                        }
                    }
                    if chosen.is_empty() {
                        if let Some(ref tasks) = on_no_new_weak {
                            self.execute_tasks(tasks, ctx)?;
                        }
                        continue;
                    }
                    if let Some(muid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                            for el in &chosen {
                                m.stacked_weaknesses
                                    .entry(tid.clone())
                                    .or_default()
                                    .push(("Attach".to_string(), vec![el.clone()]));
                                if has_res_delta && res_delta.abs() > 1e-12 {
                                    m.weak_resistance_deltas
                                        .entry(tid.clone())
                                        .or_default()
                                        .push(("Delta".to_string(), el.clone(), res_delta));
                                }
                            }
                        }
                        self.recompute_entity_weaknesses(&tid, false);
                        self.mark_views_dirty();
                        if has_res_delta {
                            self.recompute_entity_damage_res(&tid);
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        for el in &chosen {
                            if !e.weaknesses.contains(el) {
                                e.weaknesses.push(el.clone());
                            }
                            if let Some(bw) = e.base_weaknesses.as_mut() {
                                if !bw.contains(el) {
                                    bw.push(el.clone());
                                }
                            }
                            if has_res_delta && res_delta.abs() > 1e-12 {
                                let d = if e.is_enemy { 0.20 } else { 0.0 };
                                *e.damage_res.entry(el.clone()).or_insert(d) += res_delta;
                                if let Some(bdr) = e.base_damage_res.as_mut() {
                                    *bdr.entry(el.clone()).or_insert(d) += res_delta;
                                }
                            }
                        }
                        self.mark_views_dirty();
                    }
                }
            }

            "RPG.GameCore.StackStatusResistance" => {
                self.sync_views_fast();
                let mut targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                if targets.is_empty() {
                    targets.push(
                        ctx.modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone()),
                    );
                }
                let flag = map
                    .get("BehaviorFlag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let val = map
                    .get("Resistance")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                if !flag.is_empty() {
                    if let Some(muid) = ctx.modifier_uid {
                        for tid in targets {
                            if tid.is_empty() || tid == "__LEVEL__" {
                                continue;
                            }
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                                m.stacked_status_resistance
                                    .entry(tid.clone())
                                    .or_default()
                                    .push((flag.clone(), val));
                            }
                            self.recompute_entity_debuff_resist(&tid);
                        }
                    } else {
                        for tid in targets {
                            if tid.is_empty() || tid == "__LEVEL__" {
                                continue;
                            }
                            if let Some(e) = self.get_entity_mut(&tid) {
                                *e.debuff_resist.entry(flag.clone()).or_insert(0.0) += val;
                                if let Some(bdr) = e.base_debuff_resist.as_mut() {
                                    *bdr.entry(flag.clone()).or_insert(0.0) += val;
                                }
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.RemoveShield" => {
                self.sync_views_fast();
                let targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    let fallback = ctx
                        .modifier_owner_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&ctx.caster_id)
                        .to_string();
                    if fallback.is_empty() {
                        vec![]
                    } else {
                        vec![fallback]
                    }
                };
                if let Some(muid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                        m.shield_value = 0.0;
                        m.shield_max = 0.0;
                    }
                }
                for tid in targets {
                    self.sync_entity_shield(&tid);
                }
            }

            "RPG.GameCore.StackShield" => {
                self.sync_views_fast();
                let targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let raw_add = map
                    .get("StackValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .max(0.0);
                let raw_cap = map
                    .get("MaxStack")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .max(0.0);
                let caster_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.clone()
                } else {
                    ctx.modifier_uid
                        .and_then(|u| self.modifier_engine.get_modifier(u))
                        .map(|m| m.caster_id.clone())
                        .unwrap_or_default()
                };
                let shield_mult = if !caster_id.is_empty() {
                    (1.0 + self.entity_property(&caster_id, "ShieldAddedRatio")).max(0.0)
                } else {
                    1.0
                };
                let eff_add = raw_add * shield_mult;
                let eff_cap = raw_cap * shield_mult;
                if let Some(muid) = ctx.modifier_uid {
                    let (old_v, new_v) = if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                        let ov = m.shield_value;
                        let nv = if raw_cap > 0.0 {
                            eff_cap.min(ov + eff_add)
                        } else {
                            ov + eff_add
                        };
                        m.shield_value = nv;
                        m.shield_max = m.shield_max.max(nv);
                        (ov, nv)
                    } else {
                        (0.0, 0.0)
                    };
                    let delta = new_v - old_v;
                    for tid in targets {
                        self.sync_entity_shield(&tid);
                        if old_v <= 0.0 && new_v > 0.0 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(if !caster_id.is_empty() { caster_id.clone() } else { tid.clone() });
                            ev_ctx.param_entity2_id = Some(tid);
                            self.dispatch_event("OnListenInitShield", None, &mut ev_ctx)?;
                        } else if delta.abs() > 1e-12 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(tid);
                            ev_ctx.change_value = delta;
                            self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                        }
                    }
                } else {
                    for tid in targets {
                        let Some((old_v, new_v)) = self.get_entity_mut(&tid).map(|e| {
                            let ov = e.shield;
                            let nv = if raw_cap > 0.0 {
                                eff_cap.min(ov + eff_add)
                            } else {
                                ov + eff_add
                            };
                            e.shield = nv;
                            (ov, nv)
                        }) else {
                            continue;
                        };
                        let delta = new_v - old_v;
                        if old_v <= 0.0 && new_v > 0.0 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(if !caster_id.is_empty() { caster_id.clone() } else { tid.clone() });
                            ev_ctx.param_entity2_id = Some(tid);
                            self.dispatch_event("OnListenInitShield", None, &mut ev_ctx)?;
                        } else if delta.abs() > 1e-12 {
                            let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(tid);
                            ev_ctx.change_value = delta;
                            self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.InitShield" => {
                self.sync_views_fast();
                let targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let caster_id = if !ctx.caster_id.is_empty() {
                    ctx.caster_id.clone()
                } else {
                    ctx.modifier_uid
                        .and_then(|u| self.modifier_engine.get_modifier(u))
                        .map(|m| m.caster_id.clone())
                        .unwrap_or_default()
                };
                let shield_mult = if !caster_id.is_empty() {
                    (1.0 + self.entity_property(&caster_id, "ShieldAddedRatio")).max(0.0)
                } else {
                    1.0
                };
                let val = map
                    .get("ShieldValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0)
                    .max(0.0)
                    * shield_mult;
                if let Some(muid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                        m.shield_value = val;
                        m.shield_max = m.shield_max.max(val);
                    }
                }
                for tid in targets {
                    if ctx.modifier_uid.is_some() {
                        self.sync_entity_shield(&tid);
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.shield = e.shield.max(val);
                    }
                    if val > 0.0 {
                        let mut ev_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
                        ev_ctx.param_entity_id = Some(if !ctx.caster_id.is_empty() {
                            ctx.caster_id.clone()
                        } else {
                            tid.clone()
                        });
                        ev_ctx.param_entity2_id = Some(tid);
                        self.dispatch_event("OnListenInitShield", None, &mut ev_ctx)?;
                    }
                }
            }

            "RPG.GameCore.ModifyShield" | "RPG.GameCore.ModifyShieldMax" => {
                self.sync_views_fast();
                let is_max = ttype == "RPG.GameCore.ModifyShieldMax";
                let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
                if targets.is_empty() {
                    let fb = ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone());
                    if !fb.is_empty() {
                        targets.push(fb);
                    }
                }
                let mod_names: Vec<String> = map
                    .get("ShieldModifiers")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let modify_op = map
                    .get("ModifyOp")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let delta = map
                    .get("FormulaValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                for tid in targets {
                    let matched_uids: Vec<u64> = if !mod_names.is_empty() {
                        self.modifier_engine
                            .get_owner_modifier_uids(&tid, None)
                            .into_iter()
                            .filter(|&uid| {
                                self.modifier_engine
                                    .get_modifier(uid)
                                    .is_some_and(|m| !m.destroyed && mod_names.iter().any(|n| n == &m.name))
                            })
                            .collect()
                    } else if let Some(muid) = ctx.modifier_uid {
                        if self
                            .modifier_engine
                            .get_modifier(muid)
                            .is_some_and(|m| m.owner_id == tid)
                        {
                            vec![muid]
                        } else {
                            vec![]
                        }
                    } else {
                        vec![]
                    };
                    let mut changed_delta = 0.0;
                    for uid in matched_uids {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            if is_max {
                                if modify_op == "Set" {
                                    m.shield_max = delta.max(0.0);
                                } else {
                                    m.shield_max = (m.shield_max + delta).max(0.0);
                                }
                            } else {
                                let old_v = m.shield_value;
                                let mut new_v = if modify_op == "Set" {
                                    delta.max(0.0)
                                } else {
                                    (m.shield_value + delta).max(0.0)
                                };
                                if m.shield_max > 0.0 {
                                    new_v = new_v.min(m.shield_max);
                                }
                                m.shield_value = new_v;
                                changed_delta += new_v - old_v;
                            }
                        }
                    }
                    if !is_max {
                        self.sync_entity_shield(&tid);
                        if changed_delta.abs() > 1e-12 {
                            let mut ev_ctx = ExecutionContext::new(&ctx.caster_id, &ctx.ability_name);
                            ev_ctx.param_entity_id = Some(tid);
                            ev_ctx.change_value = changed_delta;
                            self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                        }
                    }
                }
            }

            "RPG.GameCore.DamageStance" => {
                self.sync_views_fast();
                let tgt_spec = map.get("DefenderTargetType").or_else(|| map.get("TargetType"));
                let mut targets = if tgt_spec.is_some() {
                    resolve_target_type(self, tgt_spec, ctx)
                } else if let Some(pid) = ctx.param_entity_id.as_ref().filter(|s| !s.is_empty()) {
                    vec![pid.clone()]
                } else {
                    vec![]
                };
                if targets.is_empty() {
                    let fb = ctx
                        .param_entity_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| ctx.modifier_owner_id.as_deref().filter(|s| !s.is_empty()))
                        .unwrap_or(&ctx.caster_id)
                        .to_string();
                    if !fb.is_empty() {
                        targets.push(fb);
                    }
                }
                let atk_id = if map.get("AttackerTargetType").is_some() {
                    resolve_target_type(self, map.get("AttackerTargetType"), ctx)
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| ctx.caster_id.clone())
                } else {
                    ctx.caster_id.clone()
                };
                let force_stance = map
                    .get("ForceStanceDamage")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || map
                        .get("IgnoreMuteBreak")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                let explicit_elem = match map.get("StanceDamageType") {
                    Some(Value::Object(sdt)) => {
                        if let Some(dt) = sdt.get("DamageType").and_then(Value::as_str) {
                            normalize_element(dt).to_string()
                        } else if sdt.get("SourceType").and_then(Value::as_str) == Some("ReadTargetType")
                            && sdt.get("ReadTargetType").is_some()
                        {
                            resolve_target_type(self, sdt.get("ReadTargetType"), ctx)
                                .into_iter()
                                .next()
                                .and_then(|rid| self.get_entity(&rid).map(|e| e.element.clone()))
                                .map(|el| normalize_element(&el).to_string())
                                .unwrap_or_default()
                        } else {
                            String::new()
                        }
                    }
                    Some(Value::String(s)) => normalize_element(s).to_string(),
                    _ => String::new(),
                };
                let mut sval = map
                    .get("StanceValue")
                    .map(|v| self.eval_dynamic_num(v, ctx, 0.0))
                    .unwrap_or(0.0);
                let ignore_add = map
                    .get("IgnoreAttackerAddRatio")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if sval > 0.0 && !atk_id.is_empty() && self.get_entity(&atk_id).is_some() && !ignore_add {
                    let brk_eff = self.calculate_entity_stat(&atk_id, StatType::BreakEfficiency, false, None);
                    sval *= (1.0 + brk_eff).max(0.0);
                }
                if sval > 0.0 {
                    let has_explicit_elem = !explicit_elem.is_empty();
                    let default_el = if has_explicit_elem {
                        explicit_elem
                    } else {
                        self.get_entity(&atk_id)
                            .map(|e| e.element.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "Fire".to_string())
                    };
                    for tid in targets {
                        let Some((prev_locked, cur_sc)) = self
                            .get_entity(&tid)
                            .map(|e| (e.toughness_locked, e.current_stance_count))
                        else {
                            continue;
                        };
                        let st_el = if !has_explicit_elem && cur_sc > 1 {
                            "Imaginary".to_string()
                        } else {
                            default_el.clone()
                        };
                        if !force_stance && prev_locked {
                            continue;
                        }
                        if force_stance && prev_locked {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.toughness_locked = false;
                            }
                        }
                        let res = self.apply_toughness_reduction(
                            &atk_id,
                            &tid,
                            &st_el,
                            sval,
                            &ctx.ability_name,
                            None,
                        );
                        if force_stance && prev_locked {
                            if let Some(e) = self.get_entity_mut(&tid) {
                                e.toughness_locked = true;
                            }
                        }
                        res?;
                    }
                }
            }

            "RPG.GameCore.ReduceStanceRatio" => {
                self.sync_views_fast();
                let targets = self.resolve_targets_or_owner_fallback(map.get("TargetType"), ctx);
                let ratio = self
                    .eval_dynamic_value(map.get("ReduceValue"), ctx, 0.0)
                    .clamp(0.0, 1.0);
                if ratio > 0.0 {
                    for tid in targets {
                        if let Some(e) = self.get_entity_mut(&tid) {
                            if e.max_toughness > 0.0 && !e.is_broken {
                                let delta = e.max_toughness * ratio;
                                e.current_toughness = (e.current_toughness - delta).max(0.0);
                            }
                        }
                    }
                }
            }

            _ => {}
        }
        Ok(())
    }

    #[inline(never)]
    pub(crate) fn execute_batch4_task(
        &mut self,
        ttype: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        match ttype {
            "RPG.GameCore.SetDynamicValueByRandom" => {
                self.sync_views_fast();
                if let Some(kh) = map.get("DynamicKey").and_then(parse_hash_from_value) {
                    let lo = self.eval_dynamic_value(map.get("Min"), ctx, 0.0);
                    let hi = self.eval_dynamic_value(map.get("Max"), ctx, lo);
                    let is_int = map.get("IsInt").and_then(Value::as_bool).unwrap_or(false);
                    let val = if is_int {
                        (lo as i64) as f64
                    } else {
                        (lo + hi) * 0.5
                    };
                    self.write_dynamic_scoped(map, ctx, kh, val)?;
                }
            }

            "RPG.GameCore.SetEntityRelationGroup" => {
                self.sync_views_fast();
                let rel = map
                    .get("Relation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("HPShare")
                    .to_string();
                let mains = resolve_target_type(
                    self,
                    map.get("MainTargets").or_else(|| map.get("MainTarget")),
                    ctx,
                );
                let subs = resolve_target_type(
                    self,
                    map.get("SubTargets").or_else(|| map.get("SubTarget")),
                    ctx,
                );
                if let Some(main_id) = mains.first().cloned() {
                    let valid_subs: Vec<String> = subs
                        .into_iter()
                        .filter(|sid| !sid.is_empty() && sid != &main_id)
                        .collect();
                    if rel == "HPShare" {
                        let can_make_sub_die = map
                            .get("CanMakeSubDie")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        for sid in &valid_subs {
                            self.hp_shared_groups.insert(sid.clone(), main_id.clone());
                            if !can_make_sub_die {
                                self.hp_shared_no_sub_die.insert(sid.clone());
                            }
                        }
                    } else {
                        let grp = self.relation_groups.entry(rel.clone()).or_default();
                        for sid in &valid_subs {
                            grp.insert(sid.clone(), main_id.clone());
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
                        self.dispatch_event(
                            "OnRelationGroupMemberChange",
                            Some(&main_id),
                            &mut m_ctx,
                        )?;
                    }
                    if rel == "HPShare" {
                        self.sync_hp_shared_subtargets(&main_id);
                    }
                }
            }

            "RPG.GameCore.RemoveEntityFromRelationGroup" => {
                self.sync_views_fast();
                let rel = map
                    .get("Relation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("HPShare")
                    .to_string();
                let targets = resolve_target_type(
                    self,
                    map.get("Target")
                        .or_else(|| map.get("TargetType"))
                        .or_else(|| map.get("SubTargets"))
                        .or_else(|| map.get("MainTargets")),
                    ctx,
                );
                if !targets.is_empty() {
                    let mut removed: Vec<(String, String)> = Vec::new();
                    if rel == "HPShare" {
                        self.hp_shared_groups.retain(|sid, mid| {
                            if targets.contains(sid) || targets.contains(mid) {
                                self.hp_shared_no_sub_die.remove(sid);
                                removed.push((sid.clone(), mid.clone()));
                                false
                            } else {
                                true
                            }
                        });
                    } else if let Some(grp) = self.relation_groups.get_mut(&rel) {
                        grp.retain(|sid, mid| {
                            if targets.contains(sid) || targets.contains(mid) {
                                removed.push((sid.clone(), mid.clone()));
                                false
                            } else {
                                true
                            }
                        });
                    }
                    for (sid, mid) in &removed {
                        let mut s_ctx = ExecutionContext::new(sid.clone(), "");
                        s_ctx.param_entity_id = Some(mid.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(sid), &mut s_ctx)?;
                        let mut m_ctx = ExecutionContext::new(mid.clone(), "");
                        m_ctx.param_entity_id = Some(sid.clone());
                        self.dispatch_event("OnRelationGroupMemberChange", Some(mid), &mut m_ctx)?;
                    }
                }
            }

            "RPG.GameCore.TriggerModifierCustomEvent" => {
                self.sync_views_fast();
                let (enum_idx, ev_val) = match map.get("EventType") {
                    Some(Value::Object(em)) => (
                        em.get("EnumIndex").and_then(Value::as_i64).unwrap_or(4) as i32,
                        em.get("Value").and_then(Value::as_i64).unwrap_or(1) as i32,
                    ),
                    _ => (4, 1),
                };
                let dyn_key = map.get("DynamicKey").and_then(parse_hash_from_value);
                let dyn_val = self.eval_dynamic_value(map.get("Value"), ctx, 0.0);
                let include_limbo = map
                    .get("IncludeLimbo")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                let matches_ev_val = |flags: &FxHashSet<String>| -> bool {
                    if enum_idx != 4 {
                        return true;
                    }
                    match ev_val {
                        1 => flags
                            .iter()
                            .any(|f| f == "STAT_DOT" || f.starts_with("STAT_DOT_")),
                        2 => flags.contains("STAT_DOT_Burn"),
                        3 => flags.contains("STAT_DOT_Electric"),
                        4 => flags.contains("STAT_DOT_Poison"),
                        5 => flags.contains("STAT_DOT_Bleed"),
                        8 => flags.contains("CustomEvent_MonsterChangePhaseTrigger"),
                        13 => flags.contains("1006"),
                        _ => false,
                    }
                };
                for tid in targets {
                    let alive_ok = include_limbo
                        || self
                            .get_entity(&tid)
                            .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                    if !alive_ok {
                        continue;
                    }
                    let mut uids: Vec<u64> = self
                        .modifier_engine
                        .get_owner_modifier_uids(&tid, None)
                        .into_iter()
                        .filter(|&uid| {
                            self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                                !m.destroyed
                                    && matches_ev_val(&m.behavior_flags)
                                    && self
                                        .bundle
                                        .lookup_modifier(&m.name, &m.ability_name)
                                        .is_some_and(|d| {
                                            d.callbacks_by_event.contains_key("OnCustomEvent")
                                        })
                            })
                        })
                        .collect();
                    uids.sort_by_key(|&uid| {
                        let is_bs = self
                            .modifier_engine
                            .get_modifier(uid)
                            .and_then(|m| self.bundle.lookup_modifier(&m.name, &m.ability_name))
                            .is_some_and(|d| d.ui_priority == "DealDamageBlackSwan");
                        if is_bs { 1u8 } else { 0u8 }
                    });
                    let mut seen: FxHashSet<u64> = uids.iter().copied().collect();
                    let mut idx = 0usize;
                    while idx < uids.len() {
                        let uid = uids[idx];
                        idx += 1;
                        let still_alive = include_limbo
                            || self
                                .get_entity(&tid)
                                .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                        if !still_alive {
                            break;
                        }
                        let Some((m_caster, m_name, m_ab)) = self
                            .modifier_engine
                            .get_modifier(uid)
                            .filter(|m| !m.destroyed)
                            .map(|m| (m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
                        else {
                            continue;
                        };
                        let cb_tasks: Vec<std::sync::Arc<[Value]>> = self
                            .bundle
                            .lookup_modifier(&m_name, &m_ab)
                            .and_then(|d| d.callbacks_by_event.get("OnCustomEvent"))
                            .map(|cbs| cbs.iter().map(|c| c.tasks.clone()).collect())
                            .unwrap_or_default();
                        if cb_tasks.is_empty() {
                            continue;
                        }
                        let prev_dyn = if let Some(kh) = dyn_key {
                            self.modifier_engine.get_modifier_mut_preserving_flags(uid).map(|m| {
                                let old = m.dynamic_values.insert(kh, dyn_val);
                                (kh, old)
                            })
                        } else {
                            None
                        };
                        for tasks in cb_tasks {
                            let mut sub_ctx = ExecutionContext::new(&m_caster, &m_ab);
                            sub_ctx.modifier_owner_id = Some(tid.clone());
                            sub_ctx.modifier_uid = Some(uid);
                            sub_ctx.param_entity_id = Some(tid.clone());
                            sub_ctx.custom_event_type = (enum_idx, ev_val);
                            self.execute_tasks(&tasks, &mut sub_ctx)?;
                        }
                        if let Some((kh, old)) = prev_dyn {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                                if let Some(ov) = old {
                                    m.dynamic_values.insert(kh, ov);
                                } else {
                                    m.dynamic_values.remove(&kh);
                                }
                            }
                        }
                        let cur_uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
                        for new_uid in cur_uids {
                            if seen.contains(&new_uid) {
                                continue;
                            }
                            let ok = self.modifier_engine.get_modifier(new_uid).is_some_and(|m| {
                                !m.destroyed
                                    && m.behavior_flags.contains("DynamicInjectLoop")
                                    && matches_ev_val(&m.behavior_flags)
                                    && self
                                        .bundle
                                        .lookup_modifier(&m.name, &m.ability_name)
                                        .is_some_and(|d| {
                                            d.callbacks_by_event.contains_key("OnCustomEvent")
                                        })
                            });
                            if ok {
                                seen.insert(new_uid);
                                uids.push(new_uid);
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.StackRedStance" => {
                self.sync_views_fast();
                let ratio = self.eval_dynamic_value(map.get("RedStanceRatio"), ctx, 0.0);
                let val = self.eval_dynamic_value(map.get("RedStanceValue"), ctx, 0.0);
                let targets = if let Some(tt) = map.get("TargetType") {
                    let resolved = resolve_target_type(self, Some(tt), ctx);
                    if resolved.is_empty() {
                        vec![ctx
                            .modifier_owner_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())]
                    } else {
                        resolved
                    }
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                for tid in targets {
                    let add_rs = if let Some(e) = self.get_entity_mut(&tid) {
                        if e.max_toughness <= 0.0 {
                            0.0
                        } else {
                            let add = (e.max_toughness * ratio + val).max(0.0);
                            if add > 0.0 {
                                e.max_red_stance += add;
                                e.base_red_stance_count += 1;
                                e.red_stance_count += 1;
                                if e.red_stance_active {
                                    e.current_red_stance += add;
                                }
                            }
                            add
                        }
                    } else {
                        0.0
                    };
                    if add_rs > 0.0 {
                        if let Some(uid) = ctx.modifier_uid {
                            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                                m.stacked_red_stance.0 += add_rs;
                                m.stacked_red_stance.1 += 1;
                            }
                        }
                    }
                }
            }

            "LMJFLOFPDLL" => {
                self.sync_views_fast();
                if let Some(kh) = map
                    .get("FHLJGDGMMHK")
                    .or_else(|| map.get("DynamicKey"))
                    .and_then(parse_hash_from_value)
                {
                    let scope = map
                        .get("AMEKHLANFKP")
                        .or_else(|| map.get("ContextScope"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let val = 1.0f64;
                    if scope == "ContextTaskTemplate" {
                        if let Some(td) = ctx.template_dynamics.as_mut().map(std::sync::Arc::make_mut) {
                            td.insert(kh, val);
                        } else {
                            ctx.local_dynamics.insert(kh, val);
                        }
                    } else {
                        let target_spec = map.get("OLPAJJAEEHH").or_else(|| map.get("TargetType"));
                        let mut write_map = serde_json::Map::new();
                        if !scope.is_empty() {
                            write_map.insert(
                                "ContextScope".to_string(),
                                Value::String(scope.to_string()),
                            );
                        }
                        if let Some(ts) = target_spec {
                            write_map.insert("TargetType".to_string(), ts.clone());
                        }
                        let targets = resolve_target_type(self, target_spec, ctx);
                        if targets.is_empty() {
                            self.write_dynamic_scoped(&write_map, ctx, kh, val)?;
                        } else {
                            for tid in targets {
                                self.write_dynamic_to_target(&write_map, ctx, &tid, kh, val)?;
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.TriggerCustomString" => {
                let cs = str_val(map.get("CustomString"));
                if !cs.is_empty() {
                    self.triggered_custom_strings.push(cs);
                }
            }

            "RPG.GameCore.GlobalModifyInsertAbilityPriority" => {
                let reset = map
                    .get("ResetToDefault")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if reset {
                    self.scheduler.reset_priority_overrides();
                } else if let Some(Value::Object(pm)) = map.get("PriorityKeyMapping") {
                    let mut ov = std::collections::HashMap::new();
                    for (k, v) in pm {
                        if let Some(vs) = v.as_str() {
                            ov.insert(k.clone(), vs.to_string());
                        }
                    }
                    self.scheduler.set_priority_overrides(ov);
                }
            }

            "RPG.GameCore.ModifyEntityBoostPoint" => {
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
                let func = map
                    .get("ModifyFunction")
                    .and_then(Value::as_str)
                    .unwrap_or("Add");
                let val = self.eval_dynamic_value(map.get("ModifyValue"), ctx, 0.0);
                for tid in targets {
                    let cur = self.entity_boost_points.get(&tid).copied().unwrap_or(0.0);
                    let next = match func {
                        "Set" => val,
                        "Sub" => cur - val,
                        _ => cur + val,
                    }
                    .max(0.0);
                    self.entity_boost_points.insert(tid.clone(), next);
                    self.check_property_changes(Some(&tid))?;
                }
            }

            "RPG.GameCore.RemoveModifierByBehaviorFlag" => {
                self.sync_views_fast();
                let mut flags: FxHashSet<String> = FxHashSet::default();
                if let Some(Value::Array(arr)) = map.get("ModifierBehaviorFlags") {
                    for f in arr {
                        if let Some(s) = f.as_str() {
                            if !s.is_empty() {
                                flags.insert(s.to_string());
                            }
                        }
                    }
                }
                if let Some(s) = map.get("BehaviorFlag").and_then(Value::as_str) {
                    if !s.is_empty() {
                        flags.insert(s.to_string());
                    }
                }
                if !flags.is_empty() {
                    let pred = map.get("Predicate");
                    let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                    for tid in targets {
                        let uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
                        let mut to_remove: Vec<u64> = Vec::new();
                        for uid in uids {
                            let Some((m_name, m_flags, m_status)) = self
                                .modifier_engine
                                .get_modifier(uid)
                                .filter(|m| {
                                    !m.destroyed
                                        && m.behavior_flags.iter().any(|f| flags.contains(f))
                                })
                                .map(|m| {
                                    (
                                        m.name.clone(),
                                        m.behavior_flags.iter().cloned().collect::<Vec<_>>(),
                                        m.status_type.clone(),
                                    )
                                })
                            else {
                                continue;
                            };
                            if let Some(p) = pred {
                                let mut p_ctx = ctx.clone();
                                p_ctx.param_entity_id = Some(tid.clone());
                                p_ctx.callback_modifier_name = m_name;
                                p_ctx.callback_behavior_flags = m_flags;
                                p_ctx.callback_status_type = m_status;
                                p_ctx.callback_modifier_uid = Some(uid);
                                if !eval_predicate(self, Some(p), &p_ctx).unwrap_or(false) {
                                    continue;
                                }
                            }
                            to_remove.push(uid);
                        }
                        for uid in to_remove {
                            self.destroy_modifier_with_lifecycle(uid)?;
                        }
                    }
                }
            }

            "RPG.GameCore.AttachSkillTypeDisable" => {
                self.sync_views_fast();
                let mut types: Vec<String> = Vec::new();
                for key in ["Types", "ControlSkillTypes"] {
                    if let Some(Value::Array(arr)) = map.get(key) {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                if !s.is_empty() {
                                    types.push(s.to_string());
                                }
                            }
                        }
                    }
                }
                if !types.is_empty() {
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            for t in &types {
                                m.disabled_skill_types.insert(t.clone());
                            }
                        }
                    } else {
                        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
                        for tid in targets {
                            let entry = self.direct_skill_type_disables.entry(tid).or_default();
                            for t in &types {
                                entry.insert(t.clone());
                            }
                        }
                    }
                }
            }

            "HCKGHEOLECJ" => {
                // AttachInsertCustomTagWhitelist: records allowed insert-action CustomTags on active modifier.
                let mut tags: Vec<String> = Vec::new();
                if let Some(Value::Array(arr)) = map.get("GIHPNFAEJFK") {
                    for item in arr {
                        let s_opt = item
                            .as_object()
                            .and_then(|o| o.get("Value"))
                            .and_then(Value::as_str)
                            .or_else(|| item.as_str());
                        if let Some(s) = s_opt {
                            if !s.is_empty() {
                                tags.push(s.to_string());
                            }
                        }
                    }
                }
                if !tags.is_empty() {
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            for t in tags {
                                m.allowed_insert_custom_tags.insert(t);
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.StackCrazyAIBehavior" => {
                self.sync_views_fast();
                let targets = if map.get("TargetType").is_some() {
                    resolve_target_type(self, map.get("TargetType"), ctx)
                } else {
                    vec![ctx
                        .modifier_owner_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())]
                };
                let priority = map
                    .get("CrazyAIBehaviorPriority")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Default")
                    .to_string();
                let valid_types: Vec<String> = map
                    .get("ValidTypes")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let entry = (priority, valid_types);
                for tid in targets {
                    if tid.is_empty() || tid == "__LEVEL__" || self.get_entity(&tid).is_none() {
                        continue;
                    }
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.attached_crazy_ai_behaviors
                                .entry(tid)
                                .or_default()
                                .push(entry.clone());
                        }
                    } else {
                        self.static_crazy_ai_behaviors
                            .entry(tid)
                            .or_default()
                            .push(entry.clone());
                    }
                }
            }

            "NKLOMENKLHK" => {
                self.sync_views_fast();
                let targets = if map.contains_key("HILNFHCPEAD") {
                    resolve_target_type(self, map.get("HILNFHCPEAD"), ctx)
                } else {
                    vec![ctx.caster_id.clone()]
                };
                let kname = str_val(map.get("FHLJGDGMMHK"));
                if !kname.is_empty() {
                    let is_cur = kname.contains("CurrentCount");
                    let cur_h = dotnet_hash(&kname);
                    let max_h = dotnet_hash(&kname.replace("CurrentCount", "MaxCount"));
                    for tid in targets {
                        if tid.is_empty() {
                            continue;
                        }
                        if is_cur || !self.entity_assist_counter_keys.contains_key(&tid) {
                            self.entity_assist_counter_keys.insert(tid, (cur_h, max_h));
                        }
                    }
                }
            }

            "DFDELJOIGBJ" => {
                self.sync_views_fast();
                let key_spec = map
                    .get("FHLJGDGMMHK")
                    .or_else(|| map.get("Key"))
                    .or_else(|| map.get("DynamicKey"));
                let kh_opt = {
                    let formatted =
                        crate::vm::predicates::format_dynamic_raw_string(self, key_spec, ctx);
                    if !formatted.is_empty() {
                        Some(dotnet_hash(&formatted))
                    } else {
                        key_spec.and_then(parse_hash_from_value)
                    }
                };
                if let Some(kh) = kh_opt {
                    let flag = map
                        .get("EKFIEAALOFF")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let val = if flag { 1.0 } else { 0.0 };
                    let targets = resolve_target_type(
                        self,
                        map.get("HILNFHCPEAD").or_else(|| map.get("TargetType")),
                        ctx,
                    );
                    for tid in targets {
                        self.set_entity_dynamic_and_notify(&tid, kh, val)?;
                        if !ctx.ability_name.is_empty() {
                            self.set_equip_dynamic(tid, ctx.ability_name.clone(), kh, val);
                        }
                    }
                }
            }

            "RPG.GameCore.RandomSelectInTargetList" => {
                // No-op in deterministic parity mode (matches Python _op_noop).
            }

            "RPG.GameCore.ModifySkillPropertyByName" => {
                self.sync_views_fast();
                let targets = self.resolve_targets_or_owner_fallback(map.get("TargetType"), ctx);
                let mut skill_names: Vec<(String, bool)> = Vec::new();
                if let Some(Value::Array(arr)) = map.get("SkillTriggerKeyList") {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            if !s.is_empty() {
                                skill_names.push((s.to_string(), true));
                            }
                        }
                    }
                }
                if skill_names.is_empty() {
                    let sn = str_val(map.get("SkillName"));
                    skill_names.push((sn, false));
                }
                if let Some(Value::Array(props)) = map.get("Properties") {
                    let eval_props: Vec<(String, String, f64)> = props
                        .iter()
                        .filter_map(|p| {
                            let pm = p.as_object()?;
                            let pt = str_val(pm.get("PropertyType"));
                            let op = pm
                                .get("OperatorType")
                                .and_then(Value::as_str)
                                .unwrap_or("Set")
                                .to_string();
                            let v = if op == "Unset" {
                                0.0
                            } else {
                                self.eval_dynamic_value(pm.get("Value"), ctx, 0.0)
                            };
                            Some((pt, op, v))
                        })
                        .collect();
                    for tid in targets {
                        let list = self.skill_property_overrides.entry(tid).or_default();
                        for (sn, persistent) in &skill_names {
                            for (pt, op, v) in &eval_props {
                                if op == "Unset" {
                                    list.retain(|ov| {
                                        !(ov.skill_name == *sn && ov.property_type == *pt)
                                    });
                                } else {
                                    list.push(SkillPropertyOverride {
                                        skill_name: sn.clone(),
                                        property_type: pt.clone(),
                                        operator_type: op.clone(),
                                        value: *v,
                                        persistent: *persistent,
                                    });
                                }
                            }
                        }
                    }
                }
            }

            "RPG.GameCore.AddBattleExtraPropertyAddition" => {
                self.sync_views_fast();
                if let Some(Value::Array(additions)) = map.get("PropertyAdditionList") {
                    for item in additions {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        if obj.get("PropertyName").and_then(Value::as_str) != Some("AvatarExtraSkillLevel") {
                            continue;
                        }
                        let delta = self
                            .eval_dynamic_value(obj.get("Value"), ctx, 0.0)
                            .round_ties_even() as i64;
                        if delta == 0 {
                            continue;
                        }
                        let char_filter: rustc_hash::FxHashSet<i32> = obj
                            .get("CharacterConfigIDFilter")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_i64().map(|n| n as i32))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let skill_filter: rustc_hash::FxHashSet<String> = obj
                            .get("SkillTriggerKeyList")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let enames: Vec<String> = self
                            .entities
                            .iter()
                            .filter(|e| {
                                !e.is_enemy
                                    && !e.is_memosprite
                                    && !e.is_countdown
                                    && !e.is_battle_event
                                    && (char_filter.is_empty()
                                        || char_filter.contains(&(e.avatar_id as i32)))
                            })
                            .map(|e| e.name.clone())
                            .collect();
                        for ename in enames {
                            let matching_keys: Vec<(String, String)> = self
                                .avatar_skill_level_dynamics
                                .keys()
                                .filter(|(en, tk)| {
                                    en == &ename
                                        && (skill_filter.is_empty() || skill_filter.contains(tk))
                                })
                                .cloned()
                                .collect();
                            for key in matching_keys {
                                let updates: Vec<(i32, f64)> = if let Some((cur_lv, levels)) =
                                    self.avatar_skill_level_dynamics.get_mut(&key)
                                {
                                    if levels.is_empty() {
                                        continue;
                                    }
                                    let min_lv = levels.iter().map(|(lv, _)| *lv).min().unwrap_or(1);
                                    let max_lv = levels.iter().map(|(lv, _)| *lv).max().unwrap_or(min_lv);
                                    let new_lv = (*cur_lv + delta).clamp(min_lv, max_lv);
                                    *cur_lv = new_lv;
                                    levels
                                        .iter()
                                        .find(|(lv, _)| *lv == new_lv)
                                        .map(|(_, vals)| vals.clone())
                                        .unwrap_or_default()
                                } else {
                                    Vec::new()
                                };
                                for (dyn_hash, val) in updates {
                                    self.entity_dynamics.insert((ename.clone(), dyn_hash), val);
                                }
                            }
                        }
                    }
                }
            }

            _ => {}
        }
        Ok(())
    }


    pub(crate) fn exec_arm_modify_action_delay(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets: Vec<String> = resolve_target_type(self, map.get("TargetType"), ctx)
            .into_iter()
            .map(|mut tid| {
                for _ in 0..8 {
                    if let Some(next) = self.action_delay_redirects.get(&tid) {
                        if next == &tid || next.is_empty() {
                            break;
                        }
                        tid = next.clone();
                    } else {
                        break;
                    }
                }
                tid
            })
            .filter(|tid| {
                !self.get_entity(tid).is_some_and(|e| {
                    !e.action_state_false_keys.is_empty()
                        || (e.action_delay_locked
                            && !e.action_delay_lock_whitelist.contains(&ctx.caster_id))
                })
            })
            .collect();
        let has_add_norm = map.get("AddNormalizedValue").is_some()
            || map.get("NormalizedValue").is_some();
        let has_add_val = !has_add_norm && map.get("AddValue").is_some();
        let delta = self.eval_dynamic_value(
            map.get("AddNormalizedValue")
                .or_else(|| map.get("NormalizedValue"))
                .or_else(|| map.get("AddValue"))
                .or_else(|| map.get("DelayValue"))
                .or_else(|| map.get("Value")),
            ctx,
            0.0,
        );
        let pre_rq_rank: FxHashMap<String, usize> = self
            .ready_queue
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), i))
            .collect();
        let mut batch_prev_av: FxHashMap<String, f64> = FxHashMap::default();
        for tid in &targets {
            let spd = self.calculate_entity_stat(tid, StatType::Speed, false, None);
            let old_dist = self
                .get_entity(tid)
                .map(|e| e.distance_remaining)
                .unwrap_or(0.0);
            let old_av = if spd > 0.0 { old_dist / spd } else { 0.0 };
            let is_cur_turn = self.current_turn_entity.as_deref() == Some(tid.as_str());
            if has_add_val {
                if spd <= 0.0 {
                    continue;
                }
                if delta < 0.0 {
                    batch_prev_av.insert(tid.clone(), old_av);
                }
                if is_cur_turn
                    && self.turn_primary_action_done
                    && self.get_entity(tid).is_some_and(|e| {
                        !e.is_enemy && e.distance_remaining <= 1e-6
                    })
                {
                    let base_d = self.pending_turn_reset_distance.unwrap_or(10000.0);
                    self.pending_turn_reset_distance =
                        Some((base_d + delta * 10.0 * spd).max(0.0));
                    continue;
                }
                let new_dist = (old_dist + delta * 10.0 * spd).max(0.0);
                if let Some(e) = self.get_entity_mut(tid) {
                    e.distance_remaining = new_dist;
                }
                if !is_cur_turn {
                    if new_dist <= 1e-6 {
                        self.notify_entity_ready(tid, true);
                    } else {
                        self.ready_queue.retain(|n| n != tid);
                        self.natural_due_names.remove(tid);
                    }
                }
                continue;
            }
            if delta > -1.0 + 1e-6 && delta < 0.0 {
                batch_prev_av.insert(tid.clone(), old_av);
            }
            if delta <= -1.0 + 1e-6 && !self.in_retarget_ready_batch {
                if is_cur_turn {
                    self.pending_turn_reset_distance = Some(0.0);
                }
                if let Some(e) = self.get_entity_mut(tid) {
                    e.distance_remaining = 0.0;
                }
                self.notify_entity_ready(tid, !is_cur_turn);
                continue;
            }
            if delta.abs() <= 1e-9 {
                if !self.in_retarget_ready_batch
                    && old_dist <= 1e-6
                    && self.ready_queue.iter().any(|n| n == tid)
                    && !self.natural_due_names.contains(tid)
                {
                    self.ready_queue.retain(|n| n != tid);
                    self.notify_entity_ready(tid, false);
                }
                continue;
            }
            if is_cur_turn
                && self.turn_primary_action_done
                && self.get_entity(tid).is_some_and(|e| {
                    !e.is_enemy && e.distance_remaining <= 1e-6
                })
            {
                let base_d = self.pending_turn_reset_distance.unwrap_or(10000.0);
                let next_d = (base_d + delta * 10000.0).max(0.0);
                self.pending_turn_reset_distance = Some(next_d);
                continue;
            }
            let (became_ready, pushed_back) = if let Some(e) = self.get_entity_mut(tid) {
                if delta < 0.0 {
                    e.advance_action(-delta);
                } else if delta > 0.0 {
                    e.delay_action(delta);
                }
                (
                    e.distance_remaining <= 1e-6 && delta < 0.0,
                    e.distance_remaining > 1e-6 && delta > 0.0,
                )
            } else {
                (false, false)
            };
            if !is_cur_turn {
                if became_ready {
                    self.notify_entity_ready(tid, false);
                } else if pushed_back {
                    self.ready_queue.retain(|n| n != tid);
                    self.natural_due_names.remove(tid);
                }
            }
        }
        if targets.len() > 1 && batch_prev_av.len() >= 2 {
            let mut batch_ready: Vec<String> = self
                .ready_queue
                .iter()
                .filter(|n| {
                    batch_prev_av.contains_key(*n) && !self.natural_due_names.contains(*n)
                })
                .cloned()
                .collect();
            if batch_ready.len() >= 2 {
                if let Some(first_idx) = self
                    .ready_queue
                    .iter()
                    .position(|n| batch_ready.contains(n))
                {
                    let batch_set: FxHashSet<String> =
                        batch_ready.iter().cloned().collect();
                    let mut sort_keys: FxHashMap<String, (u8, usize, i64, i64, usize)> =
                        FxHashMap::default();
                    for name in &batch_ready {
                        let in_pre = if pre_rq_rank.contains_key(name) { 0u8 } else { 1u8 };
                        let pre_r = pre_rq_rank.get(name).copied().unwrap_or(0);
                        let prev_av_q = (batch_prev_av.get(name).copied().unwrap_or(0.0)
                            * 10000.0)
                            .round() as i64;
                        let spd_q = (self.calculate_entity_stat(
                            name,
                            StatType::Speed,
                            false,
                            None,
                        ) * 10000.0)
                            .round() as i64;
                        let pos = self
                            .entities
                            .iter()
                            .position(|e| e.name == *name)
                            .unwrap_or(usize::MAX);
                        sort_keys.insert(name.clone(), (in_pre, pre_r, prev_av_q, -spd_q, pos));
                    }
                    batch_ready.sort_by_key(|n| sort_keys[n]);
                    let mut new_rq: Vec<String> = Vec::with_capacity(self.ready_queue.len());
                    for n in &self.ready_queue[..first_idx] {
                        if !batch_set.contains(n) {
                            new_rq.push(n.clone());
                        }
                    }
                    new_rq.extend(batch_ready);
                    for n in &self.ready_queue[first_idx..] {
                        if !batch_set.contains(n) {
                            new_rq.push(n.clone());
                        }
                    }
                    self.ready_queue = new_rq;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_modify_current_skill_delay_cost(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let ratio = self.eval_dynamic_value(
            map.get("NormalizedValue")
                .or_else(|| map.get("AddNormalizedValue"))
                .or_else(|| map.get("Value")),
            ctx,
            0.0,
        );
        let mfunc = map
            .get("ModifyFunction")
            .and_then(Value::as_str)
            .unwrap_or("Add");
        let base = self.pending_turn_reset_distance.unwrap_or(10000.0);
        let next_dist = match mfunc {
            "Set" => (ratio * 10000.0).max(0.0),
            "Mul" => (base * ratio).max(0.0),
            _ => (base + ratio * 10000.0).max(0.0),
        };
        self.pending_turn_reset_distance = Some(next_dist);
        if let Some(cur_name) = self.current_turn_entity.clone() {
            if let Some(e) = self.get_entity_mut(&cur_name) {
                if e.skip_reset_dist_on_turn_end {
                    e.skip_reset_dist_on_turn_end = false;
                }
            }
        }
        if next_dist <= 1e-6 {
            self.pending_turn_immediate_jump = true;
        }
        if self.diag.trace_enabled {
            self.diag.delay_diag.push((
                self.current_av,
                self.current_turn_entity.clone().unwrap_or_default(),
                base,
                next_dist,
                format!("mod_delay_cost({:.2}->{:.1})", ratio, next_dist),
                self.current_turn_entity.clone().unwrap_or_default(),
                self.ready_queue.clone(),
            ));
        }
        Ok(())
    }

    pub(crate) fn exec_arm_set_action_delay_near_target(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let ref_tid = resolve_target_type(
            self,
            map.get("ReferenceTargetType").or_else(|| map.get("NearTargetType")),
            ctx,
        )
        .into_iter()
        .next();
        let near_type = map
            .get("NearType")
            .and_then(Value::as_str)
            .unwrap_or("After");
        if let Some(rtid) = ref_tid {
            let ref_spd = self.calculate_entity_stat(&rtid, StatType::Speed, false, None);
            let (near_dist, ref_av) = self
                .get_entity(&rtid)
                .map(|e| {
                    let d = e.distance_remaining;
                    let av = if ref_spd > 0.0 { d / ref_spd } else { 0.0 };
                    (d, av)
                })
                .unwrap_or((0.0, 0.0));
            for tid in targets {
                if tid.is_empty() || tid == rtid {
                    continue;
                }
                let skip = self.get_entity(&tid).map_or(true, |e| {
                    !e.action_state_false_keys.is_empty()
                        || (e.action_delay_locked
                            && !e.action_delay_lock_whitelist.contains(&ctx.caster_id))
                });
                if skip {
                    continue;
                }
                let spd = self.calculate_entity_stat(&tid, StatType::Speed, false, None);
                if near_dist <= 1e-6 {
                    let alive = if let Some(e) = self.get_entity_mut(&tid) {
                        e.distance_remaining = 0.0;
                        e.current_hp > 0.0 || e.is_infinite_hp
                    } else {
                        false
                    };
                    if alive && self.current_turn_entity.as_deref() != Some(tid.as_str()) {
                        self.ready_queue.retain(|n| n != &tid);
                        self.natural_due_names.remove(&tid);
                        if let Some(idx) = self.ready_queue.iter().position(|n| n == &rtid) {
                            let insert_at = if near_type == "After" { idx + 1 } else { idx };
                            self.ready_queue.insert(insert_at, tid.clone());
                        } else {
                            self.notify_entity_ready(&tid, near_type == "Before");
                        }
                    }
                } else {
                    let eps_av = if near_type == "After" { 1e-4 } else { -1e-4 };
                    let target_dist = if spd > 0.0 {
                        ((ref_av + eps_av) * spd).max(0.0)
                    } else {
                        (near_dist + if near_type == "After" { 1e-2 } else { -1e-2 }).max(0.0)
                    };
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.distance_remaining = target_dist;
                    }
                    if target_dist <= 1e-6 {
                        if self.current_turn_entity.as_deref() != Some(tid.as_str()) {
                            self.notify_entity_ready(&tid, near_type == "Before");
                        }
                    } else {
                        self.ready_queue.retain(|n| n != &tid);
                        self.natural_due_names.remove(&tid);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_action_delay_link(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let is_force_sync = map.get("$type").and_then(Value::as_str)
            == Some("RPG.GameCore.ForceSyncActionDelayLink");
        let is_init = map
            .get("IsInit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_force_sync || is_init {
            let owner_id = resolve_target_type(self, map.get("LinkOwner"), ctx)
                .into_iter()
                .next();
            let followers = resolve_target_type(self, map.get("Follower"), ctx);
            let order = map
                .get("OrderInLink")
                .and_then(Value::as_i64)
                .unwrap_or(1);
            let after = order >= 0;
            if let Some(rtid) = owner_id {
                let ref_spd =
                    self.calculate_entity_stat(&rtid, StatType::Speed, false, None);
                let (near_dist, ref_av) = self
                    .get_entity(&rtid)
                    .map(|e| {
                        let d = e.distance_remaining;
                        let av = if ref_spd > 0.0 { d / ref_spd } else { 0.0 };
                        (d, av)
                    })
                    .unwrap_or((0.0, 0.0));
                for tid in followers {
                    if tid.is_empty() || tid == rtid {
                        continue;
                    }
                    let skip = self.get_entity(&tid).map_or(true, |e| {
                        !e.action_state_false_keys.is_empty()
                            || (e.action_delay_locked
                                && !e.action_delay_lock_whitelist.contains(&ctx.caster_id))
                    });
                    if skip {
                        continue;
                    }
                    let spd =
                        self.calculate_entity_stat(&tid, StatType::Speed, false, None);
                    if near_dist <= 1e-6 {
                        let alive = if let Some(e) = self.get_entity_mut(&tid) {
                            e.distance_remaining = 0.0;
                            e.current_hp > 0.0 || e.is_infinite_hp
                        } else {
                            false
                        };
                        if alive
                            && self.current_turn_entity.as_deref() != Some(tid.as_str())
                        {
                            self.ready_queue.retain(|n| n != &tid);
                            self.natural_due_names.remove(&tid);
                            if let Some(idx) =
                                self.ready_queue.iter().position(|n| n == &rtid)
                            {
                                let insert_at = if after { idx + 1 } else { idx };
                                self.ready_queue.insert(insert_at, tid.clone());
                            } else {
                                self.notify_entity_ready(&tid, !after);
                            }
                        }
                    } else {
                        let eps_av = if after { 1e-4 } else { -1e-4 };
                        let target_dist = if spd > 0.0 {
                            ((ref_av + eps_av) * spd).max(0.0)
                        } else {
                            (near_dist + if after { 1e-2 } else { -1e-2 }).max(0.0)
                        };
                        if let Some(e) = self.get_entity_mut(&tid) {
                            e.distance_remaining = target_dist;
                        }
                        if target_dist <= 1e-6 {
                            if self.current_turn_entity.as_deref() != Some(tid.as_str()) {
                                self.notify_entity_ready(&tid, !after);
                            }
                        } else {
                            self.ready_queue.retain(|n| n != &tid);
                            self.natural_due_names.remove(&tid);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_lock_action_delay_change(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = if let Some(ts) = map.get("LockTargetType").or_else(|| map.get("TargetType")) {
            resolve_target_type(self, Some(ts), ctx)
        } else if let Some(ref oid) = ctx.modifier_owner_id {
            vec![oid.clone()]
        } else {
            Vec::new()
        };
        let is_lock = map.get("IsLock").and_then(Value::as_bool).unwrap_or(true);
        let wl_ids: FxHashSet<String> = map
            .get("WhitelistSourceEntity")
            .map(|ws| resolve_target_type(self, Some(ws), ctx).into_iter().collect())
            .unwrap_or_default();
        for tid in targets {
            if is_lock {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.action_delay_locked = true;
                    e.action_delay_lock_whitelist = wl_ids.clone();
                }
                if let Some(muid) = ctx.modifier_uid {
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(muid) {
                        m.applied_lock_action_delay = true;
                    }
                }
            } else {
                let other_lock = self
                    .modifier_engine
                    .get_owner_modifier_uids(&tid, None)
                    .into_iter()
                    .any(|uid| {
                        ctx.modifier_uid != Some(uid)
                            && self
                                .modifier_engine
                                .get_modifier(uid)
                                .is_some_and(|m| !m.destroyed && m.applied_lock_action_delay)
                    });
                if !other_lock {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.action_delay_locked = false;
                        e.action_delay_lock_whitelist.clear();
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_lock_target_action_delay(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let lock = map.get("Lock").and_then(Value::as_bool).unwrap_or(true);
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        for tid in targets {
            if let Some(e) = self.get_entity_mut(&tid) {
                e.action_delay_locked = lock;
                if !lock {
                    e.action_delay_lock_whitelist.clear();
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_turn_insert(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let ab_name = str_val(map.get("AbilityName"));
        let mut prio = map
            .get("InsertAbilityPriority")
            .or_else(|| map.get("InsertActionPriority"))
            .and_then(Value::as_str)
            .unwrap_or("Character_ChainSkill")
            .to_string();
        if let Some(Value::Object(cp)) = map.get("InsertConditionPriority") {
            if let Some(ov) = cp.get("OverridePriority").and_then(Value::as_str) {
                if !ov.is_empty() {
                    let ok = cp
                        .get("Predicate")
                        .map(|p| eval_predicate(self, Some(p), ctx).unwrap_or(false))
                        .unwrap_or(true);
                    if ok {
                        prio = ov.to_string();
                    }
                }
            }
        }
        let actors = if let Some(tt_spec) = map.get("TargetType") {
            resolve_target_type(self, Some(tt_spec), ctx)
        } else if ctx.modifier_owner_id.is_some()
            && (prio.starts_with("Monster")
                || map
                    .get("OwnerAliveState")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.contains("Limbo"))
                || self
                    .get_entity(&ctx.caster_id)
                    .is_none_or(|e| e.current_hp <= 0.0 && !e.is_infinite_hp))
        {
            vec![ctx.modifier_owner_id.clone().unwrap()]
        } else {
            vec![ctx.caster_id.clone()]
        };
        let targets = if map.contains_key("AbilityTarget") {
            resolve_target_type(self, map.get("AbilityTarget"), ctx)
        } else if map.contains_key("AutoCastTargetType") {
            resolve_target_type(self, map.get("AutoCastTargetType"), ctx)
        } else {
            Vec::new()
        };
        let mut dvals = FxHashMap::default();
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                dvals.insert(dotnet_hash(dk), self.eval_dynamic_value(Some(dv), ctx, 0.0));
            }
        }
        let mut dstrs = FxHashMap::default();
        if let Some(Value::Object(smap)) = map.get("DynamicStrings") {
            for (sk, sv) in smap {
                let resolved = match sv {
                    Value::Object(vm) => {
                        if vm.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
                            let ck = vm.get("Key").and_then(Value::as_str).unwrap_or("");
                            ctx.custom_strings.get(ck).cloned().unwrap_or_default()
                        } else {
                            let raw_s = vm
                                .get("Value")
                                .or_else(|| vm.get("RawString"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            ctx.custom_strings
                                .get(raw_s)
                                .cloned()
                                .unwrap_or_else(|| raw_s.to_string())
                        }
                    }
                    Value::String(s) => s.clone(),
                    _ => str_val(Some(sv)),
                };
                dstrs.insert(sk.clone(), resolved);
            }
        }
        let abort_behavior_flags: Vec<String> = map
            .get("AbortBehaviorFlags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let pre_check_limit: Option<usize> = map.get("PreCheck").and_then(|pc| {
            let obj = pc.as_object()?;
            let pc_type = obj.get("Type").and_then(Value::as_str).unwrap_or("");
            let pc_dollar = obj.get("$type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                pc_type,
                "AbilityOwnerInsertUnusedCount" | "AbilityOwnerInsertCount"
            ) || matches!(
                pc_dollar,
                "AbilityOwnerInsertUnusedCount" | "IKDAKCBKFAB"
            ) {
                let cnt_spec = obj.get("HOCMHABKLGJ").or_else(|| obj.get("Count"));
                let cnt = self
                    .eval_dynamic_value(cnt_spec, ctx, 1.0)
                    .round()
                    .max(0.0) as usize;
                Some(cnt)
            } else {
                None
            }
        });
        let owner_alive_state = map
            .get("OwnerAliveState")
            .and_then(Value::as_str)
            .unwrap_or("");
        let allow_limbo = owner_alive_state.contains("Limbo")
            || owner_alive_state == "Anyone";
        let can_run_unselectable = map
            .get("CanRunOnUnselectableTarget")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let active_predicate = map.get("ActivePredicate").cloned();
        if !ab_name.is_empty() {
            if self.diag.trace_enabled && (actors.is_empty() || ab_name.contains("Summon")) {
                self.diag.delay_diag.push((
                    self.current_av,
                    ctx.caster_id.clone(),
                    0.0,
                    0.0,
                    format!("insert_ab({ab_name})"),
                    self.current_turn_entity.clone().unwrap_or_default(),
                    actors.clone(),
                ));
            }
            for actor_id in actors {
                let is_level_caster = actor_id == "__LEVEL__";
                if !is_level_caster
                    && self
                        .get_entity(&actor_id)
                        .is_some_and(|e| e.avatar_change_target_id.is_some() && !e.is_enemy)
                {
                    continue;
                }
                let is_enemy_caster = !is_level_caster
                    && self.get_entity(&actor_id).is_some_and(|e| e.is_enemy);
                if !is_level_caster
                    && !is_enemy_caster
                    && !can_run_unselectable
                    && !self.entities.iter().any(|e| {
                        e.is_enemy
                            && !e.is_countdown
                            && !e.is_unselectable
                            && !e.removed_from_battle
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                    })
                {
                    if let Some(Value::Array(on_abort)) = map.get("OnInsertAbort") {
                        let mut ab_ctx = ctx.clone();
                        ab_ctx.caster_id = actor_id.clone();
                        self.execute_tasks(on_abort, &mut ab_ctx)?;
                    } else if self
                        .bundle
                        .abilities
                        .get(&ab_name)
                        .is_some_and(|ab| !ab.on_insert_abort.is_empty())
                    {
                        let mut ab_ev_ctx = ExecutionContext::new(actor_id.clone(), ab_name.clone());
                        ab_ev_ctx.param_strings.push(ab_name.clone());
                        self.dispatch_event("OnInsertAbilityAbort", Some(&actor_id), &mut ab_ev_ctx)?;
                        let mut ab_ctx = ctx.clone();
                        ab_ctx.caster_id = actor_id.clone();
                        ab_ctx.ability_name = ab_name.clone();
                        self.execute_ability(&ab_name, ab_ctx, "OnInsertAbort")?;
                    }
                    continue;
                }
                if let Some(limit) = pre_check_limit {
                    let cur = self.count_pending_actions(&actor_id, &ab_name);
                    if cur >= limit {
                        continue;
                    }
                }
                let is_limbo_insert = prio == "MonsterDeathRattle"
                    || prio == "MonsterForceKill"
                    || (self.get_entity(&actor_id).is_some_and(|e| e.in_deathrattle_limbo)
                        && (prio.starts_with("MonsterBuffOthers")
                            || owner_alive_state.contains("Limbo")));
                if is_limbo_insert {
                    if let Some(e) = self.get_entity_mut(&actor_id) {
                        e.pending_deathrattle_actions += 1;
                    }
                }
                if prio == "MonsterDeathRattleTogether"
                    || prio == "DuringElationTime_MonsterDeathRattleTogether"
                {
                    self.pending_deathrattle_together += 1;
                }
                if prio == "MonsterChangePhase" && self.include_phase_limbo {
                    if let Some(e) = self.get_entity_mut(&actor_id) {
                        e.vm_limbo_pending = true;
                        e.vm_phase_change_pending = true;
                    }
                }
                let mut pctx = ctx.clone();
                pctx.param_entity_id = Some(actor_id.clone());
                self.enqueue_insert_ability(PendingInsertAbility {
                    actor_id,
                    ability_name: ab_name.clone(),
                    target_ids: targets.clone(),
                    priority_key: prio.clone(),
                    skill_type: "FollowUp".to_string(),
                    attack_type: "Insert".to_string(),
                    dynamic_values: dvals.clone(),
                    custom_strings: dstrs.clone(),
                    abort_behavior_flags: abort_behavior_flags.clone(),
                    active_predicate: active_predicate.clone(),
                    pred_ctx: Some(pctx),
                    allow_limbo,
                });
            }
        } else if map.contains_key("SkillIndex") {
            let sk_idx = self.eval_dynamic_value(map.get("SkillIndex"), ctx, 0.0).round() as isize;
            if sk_idx >= 0 {
                let idx = sk_idx as usize;
                let custom_tags: Vec<String> = map
                    .get("CustomTags")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|v| str_val(Some(v)))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let raw_prio = map
                    .get("InsertActionPriority")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let ins_cat = if map.get("AutoCast").and_then(Value::as_bool).unwrap_or(false) {
                    ActionScheduleCategory::AutoSkill
                } else if raw_prio == "Character_ChainSkill" {
                    ActionScheduleCategory::ImmediateExtraTurn
                } else {
                    ActionScheduleCategory::ReservedExtraTurn
                };
                let can_insert_ultra_skill = map
                    .get("CanInsertUltraSkill")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let on_abort = map.get("OnInsertAbort").cloned();
                for actor_id in actors {
                    if actor_id == "__LEVEL__" {
                        continue;
                    }
                    let entry = self
                        .entity_skill_lists
                        .get(&actor_id)
                        .and_then(|list| list.get(idx))
                        .cloned();
                    if let Some((entry_ab, sk_type)) = entry {
                        if !entry_ab.is_empty() {
                            let is_insert_action = map
                                .get("$type")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.ends_with("TurnInsertAction"));
                            let ins_name = custom_tags
                                .first()
                                .cloned()
                                .unwrap_or_else(|| entry_ab.clone());
                            if let Some(limit) = pre_check_limit {
                                let check_key = if is_insert_action {
                                    ins_name.as_str()
                                } else {
                                    entry_ab.as_str()
                                };
                                let cur = self.count_pending_actions(&actor_id, check_key);
                                if cur >= limit {
                                    continue;
                                }
                            }
                            let st = if sk_type.is_empty() {
                                "Elation".to_string()
                            } else {
                                sk_type
                            };
                            if is_insert_action {
                                let is_dummy = self
                                    .get_entity(&actor_id)
                                    .is_some_and(|e| e.is_dummy);
                                let actor_cat = if is_dummy {
                                    ActionScheduleCategory::ImmediateExtraTurn
                                } else {
                                    ins_cat
                                };
                                let mut pctx = ctx.clone();
                                pctx.param_entity_id = Some(actor_id.clone());
                                if self.diag.trace_enabled {
                                    self.diag.delay_diag.push((
                                        self.current_av,
                                        actor_id.clone(),
                                        0.0,
                                        0.0,
                                        format!("insert_act({ins_name})"),
                                        self.current_turn_entity.clone().unwrap_or_default(),
                                        targets.clone(),
                                    ));
                                }
                                self.enqueue_insert_action(PendingInsertAction {
                                    actor_id,
                                    name: ins_name,
                                    action_kind: ActionKind::Skill,
                                    category: actor_cat,
                                    target_ids: targets.clone(),
                                    custom_tags: custom_tags.clone(),
                                    active_predicate: active_predicate.clone(),
                                    on_insert_abort: on_abort.clone(),
                                    pred_ctx: pctx,
                                    abort_on_wave_clear: false,
                                    emit_insert_events: true,
                                    can_insert_ultra_skill,
                                    override_ability: Some((entry_ab, st)),
                                    abort_behavior_flags: abort_behavior_flags.clone(),
                                    dynamic_values: dvals.clone(),
                                    custom_strings: dstrs.clone(),
                                });
                            } else {
                                let mut pctx = ctx.clone();
                                pctx.param_entity_id = Some(actor_id.clone());
                                self.enqueue_insert_ability(PendingInsertAbility {
                                    actor_id,
                                    ability_name: entry_ab,
                                    target_ids: targets.clone(),
                                    priority_key: prio.clone(),
                                    skill_type: st.clone(),
                                    attack_type: st,
                                    dynamic_values: dvals.clone(),
                                    custom_strings: dstrs.clone(),
                                    abort_behavior_flags: abort_behavior_flags.clone(),
                                    active_predicate: active_predicate.clone(),
                                    pred_ctx: Some(pctx),
                                    allow_limbo,
                                });
                            }
                        }
                    }
                }
            }
        } else if let Some(st) = map.get("SkillType").and_then(Value::as_str) {
            let act_kind_opt = match st {
                "ControlSkill01" => Some(ActionKind::Basic),
                "ControlSkill02" => Some(ActionKind::Skill),
                "ControlSkill03" => Some(ActionKind::Ultimate),
                _ => None,
            };
            if let Some(act_kind) = act_kind_opt {
                let can_insert_ultra_skill = map
                    .get("CanInsertUltraSkill")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let cat = if map.get("AutoCast").and_then(Value::as_bool).unwrap_or(false) {
                    ActionScheduleCategory::AutoSkill
                } else {
                    ActionScheduleCategory::ImmediateExtraTurn
                };
                let custom_tags: Vec<String> = map
                    .get("CustomTags")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|v| str_val(Some(v)))
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let active_pred = map.get("ActivePredicate").cloned();
                let on_abort = map.get("OnInsertAbort").cloned();
                for actor_id in actors {
                    if actor_id.is_empty() || actor_id == "__LEVEL__" {
                        continue;
                    }
                    let is_dummy = self
                        .get_entity(&actor_id)
                        .is_some_and(|e| e.is_dummy);
                    let actor_cat = if is_dummy {
                        ActionScheduleCategory::ImmediateExtraTurn
                    } else {
                        cat
                    };
                    let ins_name = custom_tags
                        .first()
                        .cloned()
                        .unwrap_or_else(|| format!("{actor_id}_{st}"));
                    if self.diag.trace_enabled {
                        self.diag.delay_diag.push((
                            self.current_av,
                            actor_id.clone(),
                            0.0,
                            0.0,
                            format!("insert_act({ins_name})"),
                            self.current_turn_entity.clone().unwrap_or_default(),
                            targets.clone(),
                        ));
                    }
                    self.enqueue_insert_action(PendingInsertAction {
                        actor_id,
                        name: ins_name,
                        action_kind: act_kind,
                        category: actor_cat,
                        target_ids: targets.clone(),
                        custom_tags: custom_tags.clone(),
                        active_predicate: active_pred.clone(),
                        on_insert_abort: on_abort.clone(),
                        pred_ctx: ctx.clone(),
                        abort_on_wave_clear: false,
                        emit_insert_events: true,
                        can_insert_ultra_skill,
                        override_ability: None,
                        abort_behavior_flags: abort_behavior_flags.clone(),
                        dynamic_values: dvals.clone(),
                        custom_strings: dstrs.clone(),
                    });
                }
            }
        } else if let Some(st_obj) = map.get("SkillTag").and_then(Value::as_object) {
            let ei = st_obj
                .get("EnumIndex")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
                .unwrap_or(0) as i32;
            let tv = st_obj
                .get("Value")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
                .unwrap_or(0) as i32;
            let custom_tags: Vec<String> = map
                .get("CustomTags")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| str_val(Some(v)))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let raw_prio = map
                .get("InsertActionPriority")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ins_cat = if map.get("AutoCast").and_then(Value::as_bool).unwrap_or(false) {
                ActionScheduleCategory::AutoSkill
            } else if raw_prio == "Character_ChainSkill" {
                ActionScheduleCategory::ImmediateExtraTurn
            } else {
                ActionScheduleCategory::ReservedExtraTurn
            };
            let can_insert_ultra_skill = map
                .get("CanInsertUltraSkill")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let on_abort = map.get("OnInsertAbort").cloned();
            let is_insert_action = map
                .get("$type")
                .and_then(Value::as_str)
                .is_some_and(|s| s.ends_with("TurnInsertAction"));
            for actor_id in actors {
                if actor_id.is_empty() || actor_id == "__LEVEL__" {
                    continue;
                }
                let matched_sk_key = self.get_entity(&actor_id).and_then(|e| {
                    e.skill_tags
                        .iter()
                        .find(|(_, tags)| tags.contains(&(ei, tv)))
                        .map(|(k, _)| k.clone())
                });
                let entry = matched_sk_key.as_ref().and_then(|sk_key| {
                    self.entity_skills_by_key
                        .get(&actor_id)
                        .and_then(|m| m.get(sk_key))
                        .cloned()
                });
                if let Some((entry_ab, sk_type)) = entry {
                    if !entry_ab.is_empty() {
                        let ins_name = custom_tags
                            .first()
                            .cloned()
                            .unwrap_or_else(|| entry_ab.clone());
                        if let Some(limit) = pre_check_limit {
                            let check_key = if is_insert_action {
                                ins_name.as_str()
                            } else {
                                entry_ab.as_str()
                            };
                            let cur = self.count_pending_actions(&actor_id, check_key);
                            if cur >= limit {
                                continue;
                            }
                        }
                        let st = if sk_type.is_empty() {
                            "Assist".to_string()
                        } else {
                            sk_type
                        };
                        if is_insert_action {
                            let is_dummy = self
                                .get_entity(&actor_id)
                                .is_some_and(|e| e.is_dummy);
                            let actor_cat = if is_dummy {
                                ActionScheduleCategory::ImmediateExtraTurn
                            } else {
                                ins_cat
                            };
                            let mut pctx = ctx.clone();
                            pctx.param_entity_id = Some(actor_id.clone());
                            if self.diag.trace_enabled {
                                self.diag.delay_diag.push((
                                    self.current_av,
                                    actor_id.clone(),
                                    0.0,
                                    0.0,
                                    format!("insert_act({ins_name})"),
                                    self.current_turn_entity.clone().unwrap_or_default(),
                                    targets.clone(),
                                ));
                            }
                            self.enqueue_insert_action(PendingInsertAction {
                                actor_id,
                                name: ins_name,
                                action_kind: ActionKind::Skill,
                                category: actor_cat,
                                target_ids: targets.clone(),
                                custom_tags: custom_tags.clone(),
                                active_predicate: active_predicate.clone(),
                                on_insert_abort: on_abort.clone(),
                                pred_ctx: pctx,
                                abort_on_wave_clear: false,
                                emit_insert_events: true,
                                can_insert_ultra_skill,
                                override_ability: Some((entry_ab, st)),
                                abort_behavior_flags: abort_behavior_flags.clone(),
                                dynamic_values: dvals.clone(),
                                custom_strings: dstrs.clone(),
                            });
                        } else {
                            let mut pctx = ctx.clone();
                            pctx.param_entity_id = Some(actor_id.clone());
                            self.enqueue_insert_ability(PendingInsertAbility {
                                actor_id,
                                ability_name: entry_ab,
                                target_ids: targets.clone(),
                                priority_key: prio.clone(),
                                skill_type: st.clone(),
                                attack_type: st,
                                dynamic_values: dvals.clone(),
                                custom_strings: dstrs.clone(),
                                abort_behavior_flags: abort_behavior_flags.clone(),
                                active_predicate: active_predicate.clone(),
                                pred_ctx: Some(pctx),
                                allow_limbo,
                            });
                        }
                    }
                }
            }
        } else {
            let custom_tags: Vec<String> = map
                .get("CustomTags")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| str_val(Some(v)))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let raw_prio = map
                .get("InsertActionPriority")
                .and_then(Value::as_str)
                .unwrap_or("");
            let ins_cat = if raw_prio == "Character_ChainSkill" {
                ActionScheduleCategory::ImmediateExtraTurn
            } else {
                ActionScheduleCategory::ReservedExtraTurn
            };
            let can_insert_ultra_skill = map
                .get("CanInsertUltraSkill")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let active_pred = map.get("ActivePredicate").cloned();
            let on_abort = map.get("OnInsertAbort").cloned();
            for actor_id in actors {
                if actor_id.is_empty() || actor_id == "__LEVEL__" {
                    continue;
                }
                let ins_name = custom_tags
                    .first()
                    .cloned()
                    .unwrap_or_else(|| format!("{actor_id}_InsertAction"));
                if let Some(limit) = pre_check_limit {
                    if self.count_pending_actions(&actor_id, &ins_name) >= limit {
                        continue;
                    }
                }
                let is_dummy = self
                    .get_entity(&actor_id)
                    .is_some_and(|e| e.is_dummy);
                let actor_cat = if is_dummy {
                    ActionScheduleCategory::ImmediateExtraTurn
                } else {
                    ins_cat
                };
                self.enqueue_insert_action(PendingInsertAction {
                    actor_id,
                    name: ins_name,
                    action_kind: ActionKind::Basic,
                    category: actor_cat,
                    target_ids: targets.clone(),
                    custom_tags: custom_tags.clone(),
                    active_predicate: active_pred.clone(),
                    on_insert_abort: on_abort.clone(),
                    pred_ctx: ctx.clone(),
                    abort_on_wave_clear: true,
                    emit_insert_events: true,
                    can_insert_ultra_skill,
                    override_ability: None,
                    abort_behavior_flags: abort_behavior_flags.clone(),
                    dynamic_values: dvals.clone(),
                    custom_strings: dstrs.clone(),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_set_entity_action_state(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let active = map
            .get("ActionState")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let uname = map
            .get("UniqueName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("__default__")
            .to_string();
        let cur_turn = self.current_turn_entity.clone();
        for tid in targets {
            let is_cur_turn = cur_turn.as_deref() == Some(tid.as_str());
            let mut remove_from_ready = false;
            if let Some(e) = self.get_entity_mut(&tid) {
                if !active {
                    if e.action_state_false_keys.is_empty()
                        && !is_cur_turn
                        && e.distance_remaining < 1e11
                    {
                        e.saved_distance_before_action_state_false =
                            Some(e.distance_remaining);
                    }
                    e.action_state_false_keys.insert(uname.clone());
                    e.distance_remaining = 1e12;
                    if !is_cur_turn {
                        remove_from_ready = true;
                    }
                } else {
                    e.action_state_false_keys.remove(&uname);
                    if e.action_state_false_keys.is_empty()
                        && e.distance_remaining >= 1e11
                    {
                        e.distance_remaining = e
                            .saved_distance_before_action_state_false
                            .take()
                            .unwrap_or(10000.0);
                    }
                }
            }
            if remove_from_ready {
                self.ready_queue.retain(|n| n != &tid);
                self.natural_due_names.remove(&tid);
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_stack_custom_unselectable(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = if let Some(tt_spec) = map.get("TargetType") {
            resolve_target_type(self, Some(tt_spec), ctx)
        } else {
            vec![ctx
                .modifier_owner_id
                .clone()
                .unwrap_or_else(|| ctx.caster_id.clone())]
        };
        let mut team_tokens: Vec<String> = Vec::new();
        if let Some(raw_tt) = map.get("TeamTypes").or_else(|| map.get("Team")) {
            match raw_tt {
                Value::Array(arr) => {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            let st = s.trim();
                            if !st.is_empty() {
                                team_tokens.push(st.to_string());
                            }
                        }
                    }
                }
                Value::String(raw_str) => {
                    let mut matched_known = false;
                    for tok in ["TeamLight", "TeamDark", "TeamNeutral", "All"] {
                        if raw_str.contains(tok) {
                            team_tokens.push(tok.to_string());
                            matched_known = true;
                        }
                    }
                    if !matched_known {
                        for part in raw_str.split(|c: char| c == ',' || c == '|' || c.is_whitespace()) {
                            let st = part.trim();
                            if !st.is_empty() {
                                team_tokens.push(st.to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let has_light = team_tokens.iter().any(|t| t == "TeamLight");
        let has_dark = team_tokens.iter().any(|t| t == "TeamDark");
        let has_all = team_tokens.iter().any(|t| t == "All");
        let is_global = team_tokens.is_empty() || has_all || (has_light && has_dark);
        let scoped_teams: Vec<String> = team_tokens
            .into_iter()
            .filter(|t| t == "TeamLight" || t == "TeamDark" || t == "TeamNeutral")
            .collect();
        for tid in targets {
            if is_global {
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
            } else if !scoped_teams.is_empty() {
                for team in &scoped_teams {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.unselectable_by_teams.insert(team.clone());
                    }
                    self.mark_views_dirty();
                    if let Some(uid) = ctx.modifier_uid {
                        if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                            m.attached_unselectable_team_entries
                                .push((tid.clone(), team.clone()));
                        }
                    } else if let Some(e) = self.get_entity_mut(&tid) {
                        e.static_unselectable_by_teams.insert(team.clone());
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_set_action_delay(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let has_norm = map.contains_key("NormalizedValue");
        let raw = self.eval_dynamic_value(
            map.get("NormalizedValue")
                .or_else(|| map.get("DelayValue"))
                .or_else(|| map.get("Value")),
            ctx,
            0.0,
        );
        let multi_target = targets.len() > 1;
        let mut multi_batch: Vec<String> = Vec::new();
        let mut multi_prev_av: FxHashMap<String, f64> = FxHashMap::default();
        for tid in targets {
            let spd = self.calculate_entity_stat(&tid, StatType::Speed, false, None);
            let (old_dist, is_alive_ent) = self
                .get_entity(&tid)
                .map(|e| (e.distance_remaining, e.current_hp > 0.0 || e.is_infinite_hp))
                .unwrap_or((0.0, false));
            let prev_av = if spd > 0.0 { old_dist / spd } else { 0.0 };
            let dist = if has_norm {
                (raw * 10000.0).max(0.0)
            } else {
                (raw * 10.0 * spd).max(0.0)
            };
            let is_cur_turn = self.current_turn_entity.as_deref() == Some(tid.as_str());
            if dist <= 1e-6 {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.distance_remaining = 0.0;
                }
                if is_cur_turn {
                    self.pending_turn_set_delay_dist = None;
                }
                if is_alive_ent && !self.ready_queue.iter().any(|n| n == &tid) {
                    self.natural_due_names.remove(&tid);
                    let (batch_ids, batch_prev_av) = if multi_target {
                        (&mut multi_batch, &mut multi_prev_av)
                    } else {
                        (&mut ctx.set_delay_zero_batch, &mut ctx.set_delay_zero_prev_av)
                    };
                    batch_prev_av.entry(tid.clone()).or_insert(prev_av);
                    batch_ids.push(tid.clone());
                    let batch_set: FxHashSet<&str> =
                        batch_ids.iter().map(String::as_str).collect();
                    let mut rest: Vec<String> = Vec::new();
                    let mut batch_in_rq: Vec<String> = Vec::new();
                    for name in self.ready_queue.drain(..) {
                        if batch_set.contains(name.as_str()) {
                            batch_in_rq.push(name);
                        } else {
                            rest.push(name);
                        }
                    }
                    batch_in_rq.push(tid.clone());
                    let sort_keys: FxHashMap<String, (i64, f64, usize)> = batch_in_rq
                        .iter()
                        .map(|name| {
                            let pav = batch_prev_av.get(name).copied().unwrap_or(0.0);
                            let pav_r4 = (pav * 10000.0).round() as i64;
                            let es = self.calculate_entity_stat(name, StatType::Speed, false, None);
                            let seq = self.get_entity(name).map(|e| e.spawn_seq).unwrap_or(0);
                            (name.clone(), (pav_r4, -es, seq))
                        })
                        .collect();
                    batch_in_rq.sort_by(|a, b| {
                        let ka = sort_keys[a];
                        let kb = sort_keys[b];
                        ka.0.cmp(&kb.0)
                            .then_with(|| ka.1.total_cmp(&kb.1))
                            .then_with(|| ka.2.cmp(&kb.2))
                    });
                    batch_in_rq.extend(rest);
                    self.ready_queue = batch_in_rq;
                    if self.diag.trace_enabled {
                        self.diag.delay_diag.push((
                            self.current_av,
                            tid.clone(),
                            old_dist,
                            0.0,
                            "notify_jump".to_string(),
                            self.current_turn_entity.clone().unwrap_or_default(),
                            self.ready_queue.clone(),
                        ));
                    }
                }
            } else if is_cur_turn {
                self.pending_turn_set_delay_dist = Some(dist);
            } else {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.distance_remaining = dist;
                }
                self.ready_queue.retain(|n| n != &tid);
                self.natural_due_names.remove(&tid);
            }
        }
        Ok(())
    }

    /// Obfuscated standalone elation skill insert (`BIKKDNAMGMG`).
    pub(crate) fn exec_arm_bikkdnamgmg(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let raw_targets = if let Some(spec) = map.get("HILNFHCPEAD") {
            resolve_target_type(self, Some(spec), ctx)
        } else if let Some(spec) = map.get("MAGHKLPOJJJ") {
            resolve_target_type(self, Some(spec), ctx)
        } else {
            vec![ctx.caster_id.clone()]
        };
        let desired_tag: Option<(i32, i32)> = map.get("AGOHEFBOPNO").and_then(|v| {
            let obj = v.as_object()?;
            let ei = obj.get("EnumIndex").and_then(Value::as_i64)? as i32;
            let ev = obj.get("Value").and_then(Value::as_i64)? as i32;
            Some((ei, ev))
        });
        let abort_behavior_flags: Vec<String> = map
            .get("HMOBDKGBECE")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let on_abort = map.get("OMFLDIGGPHC").cloned();
        let param_strings: Vec<String> = map
            .get("PJGLPMGOLPK")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        let s = match v {
                            Value::String(s) => s.as_str(),
                            Value::Object(o) => o.get("Value").and_then(Value::as_str)?,
                            _ => return None,
                        };
                        if s.is_empty() {
                            None
                        } else {
                            Some(s.to_string())
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let override_points = self.eval_dynamic_value(map.get("CKLLHFKPACB"), ctx, -1.0);
        let mut dynamic_values = FxHashMap::default();
        if let Some(Value::Object(dmap)) = map.get("FMCJJBALBEN") {
            for (dk, dv) in dmap {
                dynamic_values.insert(dotnet_hash(dk), self.eval_dynamic_value(Some(dv), ctx, 0.0));
            }
        }
        let run_abort = |world: &mut BattleWorld,
                         on_abort_opt: &Option<Value>,
                         base_ctx: &ExecutionContext,
                         tid: &str|
         -> Result<(), String> {
            if let Some(Value::Array(arr)) = on_abort_opt {
                let mut actx = base_ctx.clone();
                actx.caster_id = tid.to_string();
                world.execute_tasks(arr, &mut actx)?;
            }
            Ok(())
        };

        for (idx, tid) in raw_targets.into_iter().enumerate() {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            let ent_ok = self.get_entity(&tid).is_some_and(|e| {
                (e.current_hp > 0.0 || e.is_infinite_hp)
                    && !(e.avatar_change_target_id.is_some() && !e.is_enemy)
            });
            let blocked = !abort_behavior_flags.is_empty()
                && abort_behavior_flags
                    .iter()
                    .any(|f| self.modifier_engine.has_behavior_flag(&tid, f, None));
            if !ent_ok || blocked {
                run_abort(self, &on_abort, ctx, &tid)?;
                continue;
            }
            let chosen_unit: Option<PendingElationUnit> = {
                let ent = self.get_entity(&tid);
                let sk_list = self.entity_elation_skills.get(&tid);
                if let (Some(ent), Some(sk_list)) = (ent, sk_list) {
                    let mut tag_match: Option<&ElationSkillSpec> = None;
                    let mut default_match: Option<&ElationSkillSpec> = None;
                    let mut first_sk: Option<&ElationSkillSpec> = None;
                    for sk in sk_list {
                        let is_removed = ent
                            .removed_skill_tags
                            .get(&sk.sk_name)
                            .is_some_and(|tags| {
                                if let Some(dt) = desired_tag {
                                    tags.contains(&dt)
                                } else {
                                    tags.contains(&(8, 1))
                                }
                            });
                        if is_removed {
                            continue;
                        }
                        if first_sk.is_none() {
                            first_sk = Some(sk);
                        }
                        if let Some(dt) = desired_tag {
                            let has_tag = ent
                                .skill_tags
                                .get(&sk.sk_name)
                                .is_some_and(|tags| tags.contains(&dt))
                                || (dt == (8, 1) && sk.has_static_8_1);
                            if has_tag {
                                tag_match = Some(sk);
                                break;
                            }
                        }
                        let has_8_1 = ent
                            .skill_tags
                            .get(&sk.sk_name)
                            .is_some_and(|tags| tags.contains(&(8, 1)))
                            || sk.has_static_8_1;
                        if default_match.is_none() && has_8_1 {
                            default_match = Some(sk);
                        }
                    }
                    tag_match
                        .or(default_match)
                        .or(first_sk)
                        .filter(|sk| !sk.entry_ability.is_empty())
                        .map(|sk| PendingElationUnit {
                            tid: tid.clone(),
                            sk_name: sk.sk_name.clone(),
                            entry_ab: sk.entry_ability.clone(),
                            skill_id: sk.skill_id,
                            sp_base: sk.sp_base,
                            attack_type: sk.attack_type.clone(),
                            prio: sk.priority,
                            orig_idx: idx,
                            target_type: sk.target_type.clone(),
                        })
                } else {
                    None
                }
            };
            let Some(unit) = chosen_unit else {
                run_abort(self, &on_abort, ctx, &tid)?;
                continue;
            };
            let pid = self.next_payload_id;
            self.next_payload_id += 1;
            let entry_ab = unit.entry_ab.clone();
            let skill_id = unit.skill_id;
            self.scheduled_payloads.insert(
                pid,
                ScheduledPayload::InsertElationUnit {
                    item: PendingInsertElationUnit {
                        unit,
                        param_strings: param_strings.clone(),
                        override_points,
                        abort_behavior_flags: abort_behavior_flags.clone(),
                        on_abort: on_abort.clone(),
                        dynamic_values: dynamic_values.clone(),
                        pred_ctx: ctx.clone(),
                    },
                },
            );
            let sw = self.build_enqueue_scheduler_world();
            self.scheduler.enqueue(
                &sw,
                ScheduledActionIntent {
                    payload_id: pid,
                    actor_id: tid,
                    name: entry_ab,
                    category: ActionScheduleCategory::ElationSkill,
                    phase: FollowUpPhase::Normal,
                    action_kind: ActionKind::Talent,
                    skill_id: skill_id.max(0) as u32,
                    enqueue_seq: 0,
                    publish_execute_event: false,
                    preempt_follow_up: false,
                    immediate_priority: 10,
                    priority_key: Some("UseElationSkill".to_string()),
                    allow_limbo: false,
                    abort_on_wave_clear: false,
                    has_dead_abort: true,
                },
            );
        }
        Ok(())
    }

}
