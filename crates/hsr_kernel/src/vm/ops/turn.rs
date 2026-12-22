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
    PendingInsertAction, ScheduledPayload, ServantBlueprint, SkillPropertyOverride,
    SummonMonsterBlueprint,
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
        let saved_td = ctx.template_dynamics.clone();
        let saved_ld = if ctx.local_dynamics.is_empty() {
            None
        } else {
            Some(ctx.local_dynamics.clone())
        };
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
                ctx.local_dynamics.insert(h, v);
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
        if let Some(p) = saved_ld {
            ctx.local_dynamics = p;
        } else if !ctx.local_dynamics.is_empty() {
            ctx.local_dynamics.clear();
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
        let saved_ld = if ctx.local_dynamics.is_empty() {
            None
        } else {
            Some(ctx.local_dynamics.clone())
        };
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
                    ctx.local_dynamics.insert(h, v);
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
        if let Some(p) = saved_ld {
            ctx.local_dynamics = p;
        } else if !ctx.local_dynamics.is_empty() {
            ctx.local_dynamics.clear();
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
                        for sid in &valid_subs {
                            self.hp_shared_groups.insert(sid.clone(), main_id.clone());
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
                // Parity with Python UNRESOLVED_OBFUSCATED_TASK_TYPES (explicit no-op).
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

}
