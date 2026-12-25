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
    /// Sync an entity's effective `shield` as the max `shield_value` across its active modifiers.
    pub fn sync_entity_shield(&mut self, entity_id: &str) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let max_sh = self
            .modifier_engine
            .owner_modifier_uids_slice(entity_id, None)
            .iter()
            .filter_map(|&uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed { None } else { Some(m.shield_value) }
            })
            .fold(0.0_f64, f64::max);
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.shield = max_sh.max(0.0);
        }
    }

    /// Absorb incoming damage against personal shield (updating active shield modifiers)
    /// and optionally against `__LIGHT_TEAM__` team shield modifiers.
    pub fn absorb_entity_shield(
        &mut self,
        tid: &str,
        raw_dmg: f64,
        allow_team_shield: bool,
    ) -> Result<(f64, f64), String> {
        if raw_dmg <= 0.0 {
            return Ok((0.0, raw_dmg));
        }
        let mut rem = raw_dmg;
        let mut total_absorbed = 0.0;
        let (is_enemy, is_countdown, personal_shield) = match self.get_entity(tid) {
            Some(e) => (e.is_enemy, e.is_countdown, e.shield),
            None => return Ok((0.0, raw_dmg)),
        };
        if personal_shield > 0.0 {
            let absorbed = personal_shield.min(rem);
            if absorbed > 0.0 {
                if let Some(e) = self.get_entity_mut(tid) {
                    e.shield = (e.shield - absorbed).max(0.0);
                }
                rem -= absorbed;
                total_absorbed += absorbed;
                let mut depleted_uids: Vec<u64> = Vec::new();
                let mod_uids = self.modifier_engine.get_owner_modifier_uids(tid, None);
                for uid in mod_uids {
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        if !m.destroyed && m.shield_value > 0.0 {
                            let new_shd = (m.shield_value - absorbed).max(0.0);
                            m.shield_value = new_shd;
                            if new_shd <= 1e-9 {
                                m.shield_value = 0.0;
                                depleted_uids.push(uid);
                            }
                        }
                    }
                }
                let mut ev_ctx = ExecutionContext::new("", "");
                ev_ctx.param_entity_id = Some(tid.to_string());
                ev_ctx.change_value = -absorbed;
                self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                for uid in depleted_uids {
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
                self.sync_entity_shield(tid);
            }
        }
        if allow_team_shield && rem > 0.0 && !is_enemy && !is_countdown {
            let team_uids = self
                .modifier_engine
                .get_owner_modifier_uids("__LIGHT_TEAM__", None);
            for uid in team_uids {
                if rem <= 0.0 {
                    break;
                }
                let Some((destroyed, cur_shd)) = self
                    .modifier_engine
                    .get_modifier(uid)
                    .map(|m| (m.destroyed, m.shield_value))
                else {
                    continue;
                };
                if destroyed || cur_shd <= 0.0 {
                    continue;
                }
                let t_abs = cur_shd.min(rem);
                if t_abs <= 0.0 {
                    continue;
                }
                let new_shd = (cur_shd - t_abs).max(0.0);
                if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                    m.shield_value = new_shd;
                }
                total_absorbed += t_abs;
                rem -= t_abs;
                let mut ev_ctx = ExecutionContext::new("", "");
                ev_ctx.param_entity_id = Some("__LIGHT_TEAM__".to_string());
                ev_ctx.change_value = -t_abs;
                self.dispatch_event("OnListenShieldChange", None, &mut ev_ctx)?;
                if new_shd <= 1e-9 {
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.shield_value = 0.0;
                    }
                    self.destroy_modifier_with_lifecycle(uid)?;
                }
            }
        }
        Ok((total_absorbed, rem))
    }

    pub fn intercept_single_block_damage(
        &mut self,
        target_id: &str,
        raw_dmg: f64,
        allow_overflow: bool,
    ) -> Result<(f64, Option<f64>), String> {
        if raw_dmg <= 0.0 {
            return Ok((raw_dmg, None));
        }
        let uids = self.modifier_engine.get_owner_modifier_uids(target_id, None);
        for uid in uids {
            let cur_opt = self.modifier_engine.get_modifier(uid).and_then(|m| {
                if !m.destroyed
                    && m.behavior_flags.contains("SingleBlock")
                    && m.single_block_cur > 0.0
                {
                    Some(m.single_block_cur)
                } else {
                    None
                }
            });
            let Some(cur_shld) = cur_opt else {
                continue;
            };
            let absorbed = cur_shld.min(raw_dmg);
            let new_shld = (cur_shld - raw_dmg).max(0.0);
            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                m.single_block_cur = new_shld;
                m.dynamic_values.insert(-276442507, new_shld);
            }
            let mut sb_ctx = ExecutionContext::new(target_id, "");
            sb_ctx.param_entity_id = Some(target_id.to_string());
            self.dispatch_event("OnSingleBlockChange", Some(target_id), &mut sb_ctx)?;
            let mut overflow = if allow_overflow {
                (raw_dmg - absorbed).max(0.0)
            } else {
                0.0
            };
            if new_shld <= 0.0 {
                if self.diag.trace_enabled {
                    self.diag.delay_diag.push((
                        self.current_av,
                        target_id.to_string(),
                        cur_shld,
                        overflow,
                        format!("sb_break(cur={cur_shld:.1},raw={raw_dmg:.1},ov={overflow:.1})"),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        Vec::new(),
                    ));
                }
                let mut break_overflow: Option<f64> = None;
                if overflow > 0.0 {
                    if let Some(e) = self.get_entity_mut(target_id) {
                        let cur_hp = e.current_hp;
                        let hp_floor = e.min_locked_hp_floor();
                        if hp_floor > 0.0 && cur_hp >= hp_floor - 1e-6 && cur_hp - overflow < hp_floor {
                            overflow = (cur_hp - hp_floor).max(0.0);
                        }
                        if e.is_enemy && e.monster_phase.max(1) < e.max_phase.max(1) && cur_hp - overflow <= 0.0 {
                            e.vm_limbo_pending = true;
                            overflow = cur_hp.max(0.0);
                        }
                        e.current_hp = (cur_hp - overflow).max(0.0);
                    }
                    break_overflow = Some(overflow);
                }
                self.destroy_modifier_with_lifecycle(uid)?;
                return Ok((0.0, break_overflow));
            }
            return Ok((overflow, None));
        }
        Ok((raw_dmg, None))
    }

    pub fn intercept_team_block_damage(&mut self, target_id: &str, mut raw_dmg: f64) -> Result<f64, String> {
        if raw_dmg <= 0.0 || self.modifier_engine.team_block_count == 0 {
            return Ok(raw_dmg);
        }
        let mut uids: Vec<(u64, u64)> = Vec::new();
        for &uid in &self.modifier_engine.team_block_uids {
            if let Some(m) = self.modifier_engine.by_uid.get(&uid) {
                if m.team_block_cur > 0.0 && !m.destroyed && m.behavior_flags.contains("TeamBlock") {
                    uids.push((m.spawn_order, uid));
                }
            }
        }
        if uids.is_empty() {
            return Ok(raw_dmg);
        }
        uids.sort_by_key(|&(so, uid)| (so, uid));
        let team_block_hash = dotnet_hash("MDF_TeamBlockValue");
        for (_, uid) in uids {
            let Some((caster_id, ability_name, owner_id, cur, rate, pred)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| {
                    (
                        m.caster_id.clone(),
                        m.ability_name.clone(),
                        m.owner_id.clone(),
                        m.team_block_cur,
                        m.team_block_rate,
                        m.team_block_predicate.clone(),
                    )
                })
            else {
                continue;
            };
            if cur <= 0.0 {
                continue;
            }
            if let Some(ref p_val) = pred {
                let mut p_ctx = ExecutionContext::new(&caster_id, &ability_name);
                p_ctx.modifier_owner_id = Some(owner_id.clone());
                p_ctx.modifier_uid = Some(uid);
                p_ctx.param_entity_id = Some(target_id.to_string());
                if !eval_predicate(self, Some(p_val), &p_ctx)? {
                    continue;
                }
            }
            let eff_rate = rate.clamp(0.0, 1.0);
            let absorbed = cur.min(raw_dmg * eff_rate);
            if absorbed > 0.0 {
                let new_val = (cur - absorbed).max(0.0);
                if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                    m.team_block_cur = new_val;
                    m.dynamic_values.insert(team_block_hash, new_val);
                }
                self.modifier_engine.invalidate_stat_cache(&owner_id);
                self.check_dynamic_value_changes(None, Some(uid), team_block_hash, cur, new_val)?;
                raw_dmg -= absorbed;
                let mut cb_ctx = ExecutionContext::new(&caster_id, &ability_name);
                cb_ctx.modifier_owner_id = Some(owner_id.clone());
                cb_ctx.modifier_uid = Some(uid);
                cb_ctx.param_entity_id = Some(target_id.to_string());
                cb_ctx.change_value = -absorbed;
                self.dispatch_event("OnModifierTeamBlockChange", Some(&owner_id), &mut cb_ctx)?;
                if raw_dmg <= 0.0 {
                    break;
                }
            }
        }
        Ok(raw_dmg.max(0.0))
    }

    #[inline(never)]


    pub(crate) fn exec_damage_by_attack_property(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let atk_prop = map.get("AttackProperty").and_then(Value::as_object);
        let formula_type = atk_prop
            .and_then(|p| p.get("FormulaType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let prev_include_pending_dead = self.include_pending_dead_enemies;
        if formula_type != "ByBreakDamage"
            && (!self.pending_dying_entities.is_empty()
                || self.entities.iter().any(|e| {
                    e.is_enemy
                        && (e.vm_limbo_pending
                            || (e.in_deathrattle_limbo && e.pending_deathrattle_actions > 0))
                }))
        {
            self.include_pending_dead_enemies = true;
        }
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        self.include_pending_dead_enemies = prev_include_pending_dead;
        if targets.is_empty() {
            return Ok(());
        }
        let final_formula = atk_prop
            .and_then(|p| p.get("FinalFormulaType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_elation = formula_type == "ByElationDamage"
            || atk_prop.is_some_and(|p| p.contains_key("ElationDamagePercentage"))
            || atk_prop
                .and_then(|p| p.get("IsElationDamage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let dmg_prop_name = atk_prop
            .and_then(|p| p.get("DamageProperty"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let atk_type = atk_prop
            .and_then(|p| p.get("AttackType"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if ctx.current_attack_type.is_empty() {
                    "Normal".to_string()
                } else {
                    ctx.current_attack_type.clone()
                }
            });
        let is_true_dmg = atk_type == "TrueDamage"
            || atk_prop
                .and_then(|p| p.get("IsTrueDamage"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let is_break_dmg = formula_type == "ByBreakDamage";
        let ignore_weakness = atk_prop
            .and_then(|p| {
                p.get("IgnoreWeakness")
                    .or_else(|| p.get("ForceMatchStanceWeakness"))
            })
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let explicit_stance_elem: Option<&str> = atk_prop
            .and_then(|p| p.get("StanceDamageType"))
            .and_then(|sdt| {
                sdt.get("DamageType")
                    .and_then(Value::as_str)
                    .or_else(|| sdt.as_str())
            })
            .map(normalize_element)
            .filter(|s| !s.is_empty());
        let has_explicit_stance_type = explicit_stance_elem.is_some();
        let is_additional_dmg = atk_type == "Pursued" || atk_type == "ElementDamage";
        let is_dot_dmg = atk_type == "DOT";
        let is_indirect = atk_prop
            .and_then(|p| p.get("IsIndirect"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_nonlethal = atk_prop
            .and_then(|p| p.get("IsNonlethal"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let attacker_id = if let Some(ov_spec) = map.get("OverrideAttacker") {
            resolve_target_type(self, Some(ov_spec), ctx)
                .into_iter()
                .next()
                .unwrap_or_else(|| ctx.caster_id.clone())
        } else {
            ctx.caster_id.clone()
        };
        if self.in_charm_action && !self.get_entity(&attacker_id).is_some_and(|e| e.is_enemy) {
            let charm_tgt = self
                .charm_active_target
                .clone()
                .or_else(|| targets.first().cloned());
            if let Some(ctgt) = charm_tgt {
                let mut charm_ctx = ExecutionContext::new(&attacker_id, &ctx.ability_name);
                charm_ctx.param_entity_id = Some(ctgt);
                charm_ctx.param_entity2_id = Some(attacker_id.clone());
                self.dispatch_event("OnListenCharmMakeDamage", None, &mut charm_ctx)?;
            }
            return Ok(());
        }
        let prop_src_id = if let Some(ov_prop_spec) = map.get("OverrideDamagePropertySource") {
            resolve_target_type(self, Some(ov_prop_spec), ctx)
                .into_iter()
                .next()
                .unwrap_or_else(|| attacker_id.clone())
        } else {
            attacker_id.clone()
        };
        let inherit_dmg_type = atk_prop
            .and_then(|p| p.get("InheritDamageType"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let inherited_elem = if inherit_dmg_type {
            atk_prop
                .and_then(|p| p.get("InheritTargetType"))
                .and_then(|spec| resolve_target_type(self, Some(spec), ctx).into_iter().next())
                .and_then(|tid| self.get_entity(&tid))
                .map(|e| e.element.clone())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let raw_elem = if let Some(ie) = inherited_elem {
            ie
        } else {
            match atk_prop.and_then(|p| p.get("DamageType")) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(dm)) => {
                    if matches!(
                        dm.get("SourceType").and_then(Value::as_str),
                        Some("ReadTargetType" | "ReadTargetTypeNew")
                    ) {
                        resolve_target_type(self, dm.get("ReadTargetType"), ctx)
                            .first()
                            .and_then(|tid| self.get_entity(tid))
                            .map(|e| e.element.clone())
                            .unwrap_or_default()
                    } else {
                        dm.get("DamageType")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    }
                }
                _ => String::new(),
            }
        };
        let elem = if !raw_elem.is_empty() {
            normalize_element(&raw_elem).to_string()
        } else {
            self.get_entity(&attacker_id)
                .map(|e| normalize_element(&e.element).to_string())
                .unwrap_or_default()
        };

        // Pre-attack lifecycle hooks (matches combat_ops.py::_prepare_attack_hooks)
        // Dispatched ONCE per (attack_seq, attacker_id) BEFORE evaluating HitSplitRatio
        // and reading attacker stats; nested sub-attacks inside OnAfterAttack are skipped.
        let is_equip_sub = ctx.ability_name.starts_with("Ability2") || ctx.ability_name.starts_with("Ability5");
        let is_phase1_pursued =
            atk_type == "Pursued" && self.in_modifier_phase1_depth > 0 && ctx.modifier_uid.is_some();
        let is_modifier_pursued = atk_type == "Pursued" && ctx.modifier_uid.is_some();
        let is_nested_sub = is_true_dmg
            || is_dot_dmg
            || is_modifier_pursued
            || is_break_dmg
            || self.in_after_attack
            || is_equip_sub;
        let is_primary_attack = !is_nested_sub && !is_additional_dmg && !is_indirect;
        let saved_atk_targets = std::mem::replace(&mut ctx.attack_target_ids, targets.clone());
        let saved_atk_type = std::mem::replace(&mut ctx.current_attack_type, atk_type.clone());
        let saved_ddata = ctx.damage_data.take();
        let saved_dmeta = ctx.damage_meta.take();
        let saved_current_defender = ctx.current_damage_defender.take();
        let saved_dtags = std::mem::take(&mut ctx.damage_tags);
        let saved_p1 = ctx.param_entity_id.clone();
        let saved_p2 = ctx.param_entity2_id.clone();
        let saved_pstack_len = ctx.param_entity_stack.len();

        let body_res: Result<(), String> = (|| -> Result<(), String> {
        let mut first_hit_dmg_boost_offset = 0.0_f64;
        let mut first_hit_atk_offset = 0.0_f64;
        if is_primary_attack {
            let acc_targets = self
                .attack_targets_by_attacker
                .entry(attacker_id.clone())
                .or_default();
            for tid in &targets {
                if !acc_targets.contains(tid) {
                    acc_targets.push(tid.clone());
                }
            }
            let first_hit_in_scope = self.attack_scope_depth == 0
                || self
                    .prepare_attack_fired
                    .insert((self.attack_seq, attacker_id.clone()));
            if first_hit_in_scope {
                self.dispatch_event("OnAttackerPrepareAttackData", Some(&attacker_id), ctx)?;
                let pre_ba_atk = self.calculate_entity_stat(&attacker_id, StatType::AtkBase, false, None);
                self.dispatch_event("OnBeforeAttack", Some(&attacker_id), ctx)?;
                let post_ba_atk = self.calculate_entity_stat(&attacker_id, StatType::AtkBase, false, None);
                let ba_atk_delta = post_ba_atk - pre_ba_atk;
                if ba_atk_delta.abs() > 1e-12 {
                    first_hit_atk_offset = -ba_atk_delta;
                }
                let pre_lba_dmg = self.calculate_entity_stat(&attacker_id, StatType::DmgBoost, false, None);
                self.dispatch_event_with_p12(
                    "OnListenBeforeAttack",
                    None,
                    ctx,
                    Some(attacker_id.clone()),
                    targets.first().cloned(),
                )?;
                let post_lba_dmg = self.calculate_entity_stat(&attacker_id, StatType::DmgBoost, false, None);
                let lba_dmg_delta = post_lba_dmg - pre_lba_dmg;
                if lba_dmg_delta.abs() > 1e-12 {
                    first_hit_dmg_boost_offset = -lba_dmg_delta;
                }
            }
        }

        let custom_name = str_val(
            atk_prop
                .and_then(|p| p.get("CustomName"))
                .or_else(|| map.get("CustomName")),
        );
        let damage_tags: Vec<String> = atk_prop
            .and_then(|p| p.get("DamageTag"))
            .or_else(|| map.get("DamageTag"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|tag| match tag {
                        Value::Object(m) => format!(
                            "{}:{}",
                            m.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0),
                            m.get("Value").and_then(Value::as_i64).unwrap_or(0)
                        ),
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut base_ddata: FxHashMap<String, f64> = FxHashMap::default();
        let mut shared_dmeta: FxHashMap<String, String> = FxHashMap::default();
        shared_dmeta.insert("AttackerID".to_string(), attacker_id.clone());
        shared_dmeta.insert("Element".to_string(), elem.clone());
        if !custom_name.is_empty() {
            shared_dmeta.insert("CustomName".to_string(), custom_name.clone());
        }
        ctx.damage_meta = Some(shared_dmeta);
        ctx.damage_tags = damage_tags;
        if !is_true_dmg {
            ctx.damage_data = Some(base_ddata);
            self.dispatch_event("OnAttackerPrepareDamageData", Some(&attacker_id), ctx)?;
            base_ddata = ctx.damage_data.take().unwrap_or_default();
        }

        let mut hit_split = self.eval_dynamic_value(
            atk_prop.and_then(|p| p.get("HitSplitRatio")),
            ctx,
            1.0,
        );
        let equal_split = map
            .get("EqualSplitInTargets")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if equal_split {
            let real_cnt = targets
                .iter()
                .filter(|tid| {
                    tid.as_str() != "__LEVEL__"
                        && self.get_entity(tid).is_some_and(|e| {
                            e.current_hp > 0.0 || e.is_infinite_hp || e.in_deathrattle_limbo
                        })
                })
                .count();
            if real_cnt > 1 {
                hit_split /= real_cnt as f64;
            }
        }
        let raw_pct = if is_break_dmg {
            if let Some(v) = atk_prop.and_then(|p| p.get("BreakDamagePercentage")) {
                self.eval_dynamic_value(Some(v), ctx, 0.0)
            } else {
                self.eval_dynamic_value(
                    atk_prop
                        .and_then(|p| p.get("DamagePercentage"))
                        .or_else(|| map.get("DamagePercentage")),
                    ctx,
                    0.0,
                )
            }
        } else if is_elation {
            if let Some(v) = atk_prop.and_then(|p| p.get("ElationDamagePercentage")) {
                self.eval_dynamic_value(Some(v), ctx, 0.0)
            } else {
                self.eval_dynamic_value(
                    atk_prop
                        .and_then(|p| p.get("DamagePercentage"))
                        .or_else(|| map.get("DamagePercentage")),
                    ctx,
                    0.0,
                )
            }
        } else {
            self.eval_dynamic_value(
                atk_prop
                    .and_then(|p| p.get("DamagePercentage"))
                    .or_else(|| map.get("DamagePercentage")),
                ctx,
                0.0,
            )
        };
        let raw_val = self.eval_dynamic_value(
            atk_prop
                .and_then(|p| p.get("DamageValue"))
                .or_else(|| map.get("DamageValue")),
            ctx,
            0.0,
        );
        let extra_formula_type = atk_prop
            .and_then(|p| p.get("ExtraFormulaType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let extra_pct = if !extra_formula_type.is_empty() {
            if let Some(v) = atk_prop.and_then(|p| p.get("ExtraDamagePercentage")) {
                self.eval_dynamic_value(Some(v), ctx, 0.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let stance_spec = atk_prop
            .and_then(|p| p.get("StanceValue"))
            .or_else(|| map.get("StanceValue"));
        let mut raw_stance = self.eval_dynamic_value(stance_spec, ctx, 0.0);
        if raw_stance <= 0.0 && stance_spec.is_some_and(|v| !v.is_null()) {
            let ab_l = &ctx.ability_name;
            if ab_l.contains("Skill01") || atk_type == "Normal" || atk_type == "Servant" {
                raw_stance = 30.0;
            } else if ab_l.contains("Skill03")
                || atk_type == "Ultra"
                || ab_l.contains("Skill02")
                || atk_type == "BPSkill"
            {
                raw_stance = 60.0;
            } else if atk_type == "Insert" || atk_type == "Pursued" {
                raw_stance = 15.0;
            }
        }
        let stance_val = raw_stance * hit_split;
        let sp_hit_ratio = self.eval_dynamic_value(
            atk_prop
                .and_then(|p| p.get("SPHitRatio"))
                .or_else(|| map.get("SPHitRatio")),
            ctx,
            0.0,
        );

        let attacker_is_enemy = self.get_entity(&attacker_id).is_some_and(|e| e.is_enemy);
        let attacker_is_battle_event = self
            .get_entity(&attacker_id)
            .is_some_and(|e| e.is_battle_event);
        let is_enemy_to_player_base_dmg = final_formula == "ByBaseDamage"
            && raw_pct == 0.0
            && attacker_is_enemy
            && !targets.is_empty()
            && targets
                .iter()
                .all(|t| self.get_entity(t).is_some_and(|e| !e.is_enemy));
        let is_level_base_dmg =
            final_formula == "ByBaseDamage" && attacker_id == "__LEVEL__" && is_true_dmg;
        let is_enemy_self_base_dmg = final_formula == "ByBaseDamage"
            && attacker_is_enemy
            && !targets.is_empty()
            && targets
                .iter()
                .all(|t| self.get_entity(t).is_some_and(|e| e.is_enemy));
        let is_battle_event_def_hp_base_dmg = final_formula == "ByBaseDamage"
            && attacker_is_battle_event
            && formula_type == "ByDefenderMaxHP";
        let by_base_fastpath = is_enemy_to_player_base_dmg
            || is_level_base_dmg
            || is_enemy_self_base_dmg
            || is_battle_event_def_hp_base_dmg;
        if by_base_fastpath {
            let src_max_hp = if is_enemy_self_base_dmg
                && formula_type == "ByMaxHP"
                && self.get_entity(&attacker_id).is_some()
            {
                Some(self.calculate_entity_stat(&attacker_id, StatType::MaxHpPercent, false, None))
            } else {
                None
            };
            let attacker_removed = ctx.modifier_uid.is_none()
                && self.get_entity(&attacker_id).is_some_and(|e| e.removed_from_battle);
            let mut total_captured = 0.0;
            for tid in &targets {
                if attacker_removed {
                    continue;
                }
                let (target_was_alive, tgt_is_enemy) = self
                    .get_entity(tid)
                    .map(|e| ((e.current_hp > 0.0 || e.is_infinite_hp) && !e.removed_from_battle, e.is_enemy))
                    .unwrap_or((false, false));
                if !target_was_alive {
                    continue;
                }
                ctx.current_damage_defender = Some(tid.clone());
                let raw_dmg = if formula_type == "ByDefenderMaxHP" {
                    let base_hp =
                        self.calculate_entity_stat(tid, StatType::MaxHpPercent, false, None);
                    (base_hp * (raw_pct * hit_split) + raw_val * hit_split).max(0.0)
                } else if (is_level_base_dmg || is_enemy_self_base_dmg)
                    && formula_type == "ByMaxHP"
                {
                    let base_hp = src_max_hp.unwrap_or_else(|| {
                        self.calculate_entity_stat(tid, StatType::MaxHpPercent, false, None)
                    });
                    (base_hp * (raw_pct * hit_split) + raw_val * hit_split).max(0.0)
                } else {
                    (raw_val * hit_split).max(0.0)
                };
                let mut actual_hp_loss = 0.0;
                let mut neg_hp_event_dmg = 0.0;
                let mut became_dead = false;
                let mut lock_hp_reached = false;
                let is_inf = self
                    .get_entity(tid)
                    .map(|e| e.is_infinite_hp || e.vm_phase_change_pending)
                    .unwrap_or(true);
                let mut shd_absorbed = 0.0;
                let mut rem = if !is_inf && raw_dmg > 0.0 {
                    if !is_true_dmg {
                        let (abs, after_shd) = self.absorb_entity_shield(tid, raw_dmg, true)?;
                        shd_absorbed = abs;
                        if after_shd > 0.0 {
                            self.intercept_team_block_damage(tid, after_shd)?
                        } else {
                            0.0
                        }
                    } else {
                        raw_dmg
                    }
                } else {
                    0.0
                };
                let shared_main_alive = self
                    .hp_shared_groups
                    .get(tid)
                    .filter(|mid| mid.as_str() != tid.as_str())
                    .is_some_and(|mid| self.get_entity(mid).is_some_and(|m| m.current_hp > 0.0));
                let mut should_fire_mortal = false;
                let mut phase_floor: f64 = if self.hp_shared_no_sub_die.contains(tid) {
                    0.001
                } else {
                    0.0
                };
                let mut limbo_triggered = false;
                let mut can_apply_dmg = false;
                if shared_main_alive && !is_inf && rem > 0.0 {
                    actual_hp_loss = self.propagate_hp_shared_group_with_floor(
                        tid,
                        rem,
                        &attacker_id,
                        &atk_type,
                        is_nonlethal,
                    )?;
                } else {
                    if let Some(te) = self.get_entity_mut(tid) {
                        if !te.is_infinite_hp && !te.vm_phase_change_pending && raw_dmg > 0.0 {
                            can_apply_dmg = true;
                            let hp_floor = te.min_locked_hp_floor();
                            let before_hp = te.current_hp;
                            if is_nonlethal {
                                let nonlethal_floor = before_hp.min(1.0);
                                phase_floor = phase_floor.max(nonlethal_floor);
                                rem = rem.min((before_hp - nonlethal_floor).max(0.0));
                            }
                            if hp_floor > 0.0
                                && before_hp >= hp_floor - 1e-6
                                && before_hp - rem < hp_floor - 1e-6
                            {
                                lock_hp_reached = true;
                                rem = (before_hp - hp_floor).max(0.0);
                            }
                            if !is_nonlethal && phase_floor <= 0.0 && te.is_enemy && rem > 0.0 && before_hp > 0.0 && before_hp - rem <= 0.0 {
                                if te.monster_phase.max(1) < te.max_phase.max(1) {
                                    te.vm_limbo_pending = true;
                                    limbo_triggered = true;
                                } else {
                                    should_fire_mortal = true;
                                }
                            }
                        }
                    }
                    if should_fire_mortal {
                        let mut mortal_ctx = ExecutionContext::new(tid, "");
                        mortal_ctx.param_entity_id = Some(tid.clone());
                        mortal_ctx.change_value = rem;
                        mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                        self.dispatch_event("OnBeforeMortallyWonded", Some(tid), &mut mortal_ctx)?;
                    }
                    if can_apply_dmg {
                        if let Some(te) = self.get_entity_mut(tid) {
                            let hp_floor = te.min_locked_hp_floor().max(phase_floor);
                            let before_hp = te.current_hp;
                            if !te.is_enemy
                                && te.negative_hp_enabled
                                && rem > 0.0
                                && before_hp > 0.0
                                && before_hp - rem < before_hp.min(1.0)
                            {
                                let neg_floor = before_hp.min(1.0).max(hp_floor);
                                te.current_hp = neg_floor;
                                actual_hp_loss = (before_hp - neg_floor).max(0.0);
                                let overflow = (rem - actual_hp_loss).max(0.0);
                                if overflow > 0.0 {
                                    te.negative_hp += overflow;
                                }
                                if actual_hp_loss == 0.0 {
                                    neg_hp_event_dmg = rem;
                                }
                            } else {
                                te.current_hp = (te.current_hp - rem).max(hp_floor);
                                actual_hp_loss = (before_hp - te.current_hp).max(0.0);
                                if before_hp > 0.0 && te.current_hp <= 0.0 && !te.vm_limbo_pending {
                                    became_dead = true;
                                }
                            }
                        }
                    }
                    if lock_hp_reached {
                        let mut lock_ctx = ExecutionContext::new(tid, "");
                        lock_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnLockHPThresholdReached", Some(tid), &mut lock_ctx)?;
                    }
                    if actual_hp_loss > 0.0 {
                        self.sync_hp_shared_subtargets(tid);
                    }
                }
                if became_dead {
                    if self
                        .modifier_engine
                        .has_behavior_flag(tid, "Deathrattle", None)
                    {
                        if let Some(te) = self.get_entity_mut(tid) {
                            te.in_deathrattle_limbo = true;
                        }
                    }
                    if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
                        self.pending_dying_entities
                            .push((tid.clone(), attacker_id.clone()));
                    }
                }
                if actual_hp_loss > 0.0 {
                    self.emit_hp_change(
                        tid,
                        -actual_hp_loss,
                        Some(&attacker_id),
                        &atk_type,
                        true,
                    )?;
                } else if neg_hp_event_dmg > 0.0 {
                    self.emit_hp_change(
                        tid,
                        -neg_hp_event_dmg,
                        Some(&attacker_id),
                        &atk_type,
                        true,
                    )?;
                }
                if limbo_triggered {
                    self.trigger_or_defer_limbo(tid, &attacker_id)?;
                }
                if attacker_is_enemy
                    && !tgt_is_enemy
                    && !is_true_dmg
                    && !is_dot_dmg
                    && target_was_alive
                    && sp_hit_ratio > 0.0
                {
                    let sp_base = self.resolve_enemy_sp_hit_base(&attacker_id, &ctx.ability_name);
                    let sp_hit = sp_base * sp_hit_ratio * hit_split;
                    if sp_hit > 0.0 {
                        let energy_tid = self
                            .get_entity(tid)
                            .and_then(|e| {
                                if e.is_memosprite {
                                    e.master_name.clone()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_else(|| tid.clone());
                        let can_gain = self
                            .get_entity(&energy_tid)
                            .is_some_and(|e| !e.uses_special_sp);
                        if can_gain {
                            let tgt_err = self.calculate_entity_stat(&energy_tid, StatType::Err, false, None);
                            let raw_sp_gain = sp_hit * tgt_err;
                            if let Some(te) = self.get_entity_mut(&energy_tid) {
                                te.energy = (te.energy + raw_sp_gain).clamp(0.0, te.max_energy);
                            }
                            if raw_sp_gain > 0.0 {
                                self.notify_clamped_property_change(&energy_tid, "CurrentSP", raw_sp_gain)?;
                            }
                        }
                    }
                }
                let cap_dmg = if self.get_entity(tid).is_some_and(|e| e.barrier_guarded) {
                    0.0
                } else {
                    (raw_dmg - shd_absorbed).max(0.0)
                };
                total_captured += cap_dmg;
                let is_converted_base_dmg = is_enemy_self_base_dmg
                    && raw_dmg > 0.0
                    && atk_type == "Pursued"
                    && ctx
                        .modifier_owner_id
                        .as_deref()
                        .is_some_and(|oid| self.get_entity(oid).is_some_and(|e| !e.is_enemy));
                if is_enemy_to_player_base_dmg || is_converted_base_dmg {
                    if raw_dmg > 0.0 {
                        let rec_atk = if is_converted_base_dmg {
                            ctx.modifier_owner_id
                                .as_deref()
                                .unwrap_or(attacker_id.as_str())
                        } else {
                            attacker_id.as_str()
                        };
                        let bd = DamageBreakdown {
                            base_dmg: raw_dmg,
                            crit_mult: 1.0,
                            is_crit: false,
                            dmg_boost_mult: 1.0,
                            def_mult: 1.0,
                            res_mult: 1.0,
                            vuln_mult: 1.0,
                            reduction_mult: 1.0,
                            barrier_mult: 1.0,
                            fatigue_mult: 1.0,
                            final_damage: raw_dmg,
                            dmg_boost: 0.0,
                            def_shred: 0.0,
                            eff_res: 0.0,
                            elation_point_num: 0.0,
                            punchline_mult: 1.0,
                        };
                        self.record_damage_event(
                            rec_atk,
                            tid,
                            &ctx.ability_name,
                            &elem,
                            &ctx.current_skill_type,
                            &atk_type,
                            0.0,
                            false,
                            bd,
                        );
                    }
                }
                if is_enemy_to_player_base_dmg {
                    let mut dmap = base_ddata.clone();
                    dmap.insert("FinalDamage".to_string(), raw_dmg);
                    dmap.insert("Result_FinalDamageBase".to_string(), raw_dmg);
                    ctx.damage_data = Some(dmap);
                    ctx.param_entity_stack.push(saved_p1.clone());
                    let r1 = self.dispatch_event_with_p1(
                        "OnAfterBeingHitAll",
                        Some(tid),
                        ctx,
                        Some(attacker_id.clone()),
                    );
                    let r2 = if r1.is_ok() {
                        self.dispatch_event_with_p12(
                            "OnListenAfterBeingHitAll",
                            None,
                            ctx,
                            Some(tid.clone()),
                            Some(attacker_id.clone()),
                        )
                    } else {
                        r1
                    };
                    ctx.param_entity_stack.pop();
                    r2?;
                }
            }
            if is_enemy_to_player_base_dmg && !is_true_dmg {
                let mut final_dd = base_ddata;
                final_dd.insert("FinalDamage".to_string(), total_captured);
                final_dd.insert("Result_FinalDamageBase".to_string(), total_captured);
                ctx.damage_data = Some(final_dd);
                self.dispatch_event_with_p1(
                    "OnListenAfterHitAll",
                    None,
                    ctx,
                    Some(attacker_id.clone()),
                )?;
            } else if is_enemy_self_base_dmg
                && ctx.modifier_uid.is_none()
                && atk_type != "Pursued"
                && is_primary_attack
            {
                let eff_sk_type = if ctx.current_skill_type.is_empty() {
                    atk_type.clone()
                } else {
                    ctx.current_skill_type.clone()
                };
                let merged_targets = self
                    .attack_targets_by_attacker
                    .get(&attacker_id)
                    .cloned()
                    .unwrap_or_else(|| targets.clone());
                let same_attacker = self
                    .pending_after_attack
                    .as_ref()
                    .is_some_and(|p| p.attacker_id == attacker_id);
                if same_attacker {
                    if let Some(p) = self.pending_after_attack.as_mut() {
                        p.total_damage += total_captured;
                        for tid in merged_targets {
                            if !p.target_ids.contains(&tid) {
                                p.target_ids.push(tid);
                            }
                        }
                    }
                } else {
                    if self.pending_after_attack.is_some() {
                        self.settle_attack_boundary()?;
                    }
                    self.pending_after_attack = Some(PendingAfterAttack {
                        attacker_id: attacker_id.clone(),
                        ability_name: ctx.ability_name.clone(),
                        target_ids: merged_targets,
                        attack_type: atk_type,
                        skill_type: eff_sk_type,
                        total_damage: total_captured,
                        base_ddata,
                    });
                }
                if self.attack_scope_depth == 0 {
                    self.settle_attack_boundary()?;
                }
            }
            return Ok(());
        }

        let elem_pen_key = element_penetrate_prop(&elem).map(|p| format!("Attacker_{p}"));
        let mut total_captured = 0.0;
        let mut any_alive_target_hit = false;
        let mut last_attacker_is_enemy = attacker_is_enemy;
        let mut deferred_splits: Vec<(Vec<String>, f64, DamageInput)> = Vec::new();

        if is_break_dmg && is_dot_dmg {
            ctx.current_attack_type = "Dot".to_string();
        }
        ctx.param_entity_stack.push(saved_p1.clone());
        for (t_idx, tid) in targets.iter().enumerate() {
            let Some((tgt_level, tgt_is_enemy, tgt_is_broken, tgt_tdr, tgt_barrier, has_weak, target_was_alive, tgt_dr_bypass, tgt_vm_limbo_pending)) =
                self.get_entity(tid).map(|e| {
                    let hw = !elem.is_empty()
                        && e.weaknesses.iter().any(|w| normalize_element(w) == elem);
                    (
                        e.level,
                        e.is_enemy,
                        e.is_broken,
                        e.toughness_dmg_reduction,
                        e.barrier_guarded,
                        hw,
                        e.current_hp > 0.0 || e.is_infinite_hp,
                        e.in_deathrattle_limbo && e.deathrattle_stripped && !self.in_after_attack,
                        e.vm_limbo_pending,
                    )
                })
            else {
                continue;
            };
            if is_break_dmg && (!target_was_alive || tgt_vm_limbo_pending) {
                continue;
            }
            ctx.current_damage_defender = Some(tid.clone());
            if target_was_alive {
                any_alive_target_hit = true;
            }

            let mut ddata = if base_ddata.is_empty() {
                FxHashMap::default()
            } else {
                base_ddata.clone()
            };
            ddata.insert("DamagePercentage".to_string(), raw_pct * hit_split);
            ddata.insert("DamageValue".to_string(), raw_val * hit_split);
            ddata.insert("AttackData_RawDamagePercentage".to_string(), raw_pct);
            ddata.insert("AttackData_RawDamageValue".to_string(), raw_val);
            ddata.insert(
                "IsConvertDamage".to_string(),
                if is_true_dmg { 1.0 } else { 0.0 },
            );

            ctx.param_entity_id = Some(tid.clone());
            ctx.damage_data = Some(ddata);

            // Pre-hit callbacks so modifiers can inject damage bonuses via ModifyDamageData / HitDamageSplit
            let bh_lo = self.modifier_engine.next_order_snapshot();
            let prev_hit_cutoff = self.modifier_engine.active_hit_order_cutoff;
            self.hit_damage_split_stack.push((1.0, Vec::new()));
            let mut apc_deferred_this_hit = false;
            let mut hit_cutoff_active = false;
            let pre_hit_res = (|| -> Result<(), String> {
                let caster_is_non_enemy = self
                    .get_entity(&ctx.caster_id)
                    .map(|e| !e.is_enemy)
                    .unwrap_or(false);
                if caster_is_non_enemy
                    && !is_nested_sub
                    && !is_additional_dmg
                    && !is_indirect
                    && !is_true_dmg
                    && !is_dot_dmg
                {
                    let bba_key = (self.attack_seq, attacker_id.clone(), tid.clone());
                    if self.before_being_attacked_fired.insert(bba_key) {
                        self.dispatch_event_with_p1(
                            "OnBeforeBeingAttacked",
                            Some(tid),
                            ctx,
                            Some(attacker_id.clone()),
                        )?;
                    }
                }
                if !is_true_dmg {
                    self.dispatch_event("OnBeforeHitAll", Some(&attacker_id), ctx)?;
                    self.dispatch_event_with_p12(
                        "OnListenBeforeHitAll",
                        None,
                        ctx,
                        Some(attacker_id.clone()),
                        Some(tid.clone()),
                    )?;
                    self.dispatch_event_with_p1(
                        "OnBeforeBeingHitAll",
                        Some(tid),
                        ctx,
                        Some(attacker_id.clone()),
                    )?;
                }
                self.apc_defer_depth += 1;
                apc_deferred_this_hit = true;
                self.modifier_engine.active_hit_order_cutoff =
                    Some(self.modifier_engine.next_order_snapshot());
                hit_cutoff_active = true;
                if !is_true_dmg && !is_nested_sub {
                    self.dispatch_event("OnBeforeHit", Some(&attacker_id), ctx)?;
                    self.dispatch_event_with_p12(
                        "OnListenBeforeHit",
                        None,
                        ctx,
                        Some(attacker_id.clone()),
                        Some(tid.clone()),
                    )?;
                    if !is_additional_dmg && !is_indirect {
                        self.dispatch_event_with_p1(
                            "OnBeforeBeingHit",
                            Some(tid),
                            ctx,
                            Some(attacker_id.clone()),
                        )?;
                        self.dispatch_event_with_p12(
                            "OnListenBeforeBeingHit",
                            None,
                            ctx,
                            Some(tid.clone()),
                            Some(attacker_id.clone()),
                        )?;
                    }
                }
                Ok(())
            })();
            let (split_self_ratio, split_entries) = self
                .hit_damage_split_stack
                .pop()
                .unwrap_or((1.0, Vec::new()));
            if let Err(err) = pre_hit_res {
                if hit_cutoff_active {
                    self.modifier_engine.active_hit_order_cutoff = prev_hit_cutoff;
                }
                if apc_deferred_this_hit {
                    self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
                }
                return Err(err);
            }
            let bh_hi = self.modifier_engine.next_order_snapshot();
            let bh_span = if bh_hi > bh_lo { Some((bh_lo, bh_hi)) } else { None };

            // Mirror Python SimCombatPort.attack: skip damage & toughness when attacker (without modifier snapshot) or target was removed from battle (e.g. ForceKill)
            let attacker_removed = ctx.modifier_uid.is_none()
                && self.get_entity(&attacker_id).is_some_and(|e| e.removed_from_battle);
            let target_removed = self.get_entity(tid).is_some_and(|e| e.removed_from_battle);
            if attacker_removed || target_removed {
                if hit_cutoff_active {
                    self.modifier_engine.active_hit_order_cutoff = prev_hit_cutoff;
                }
                if apc_deferred_this_hit {
                    self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
                    if self.apc_defer_depth == 0 {
                        self.flush_dirty_apc()?;
                    }
                }
                continue;
            }

            // Recompute live attacker & target stats AFTER pre-attack and pre-hit callbacks
            let live_prop_ent = self.get_entity(&prop_src_id);
            let caster_snap = if live_prop_ent.is_none() {
                ctx.modifier_uid
                    .and_then(|u| self.modifier_engine.get_modifier(u))
                    .and_then(|m| m.caster_snapshot.clone())
            } else {
                None
            };
            let (attacker_level, attacker_is_enemy, elem_dmg_boost) = if let Some(e) = live_prop_ent
            {
                let edb = if elem.is_empty()
                    || e.element.is_empty()
                    || normalize_element(&e.element) == elem
                {
                    e.base_elem_dmg_boost
                } else {
                    0.0
                };
                (e.level, e.is_enemy, edb)
            } else if let Some(snap) = caster_snap.as_ref() {
                let edb = if elem.is_empty()
                    || snap.element.is_empty()
                    || normalize_element(&snap.element) == elem
                {
                    snap.base_elem_dmg_boost
                } else {
                    0.0
                };
                (snap.level, snap.is_enemy, edb)
            } else {
                (80, false, 0.0)
            };
            let base_stat = if is_elation {
                crate::damage::elation_basic_level_damage(attacker_level)
            } else if formula_type == "ByDefenderMaxHP" {
                self.calculate_entity_stat(tid, StatType::MaxHpPercent, false, None)
            } else if let Some(snap) = caster_snap.as_ref() {
                if formula_type == "ByMaxHP" || dmg_prop_name == "MaxHP" || formula_type == "BySummonerMaxHP" {
                    snap.max_hp
                } else if formula_type == "ByDefence" || dmg_prop_name == "Defence" {
                    snap.def
                } else {
                    snap.atk
                }
            } else if formula_type == "ByMaxHP" || dmg_prop_name == "MaxHP" {
                self.calculate_entity_stat(&prop_src_id, StatType::MaxHpPercent, false, None)
            } else if formula_type == "BySummonerMaxHP" {
                let sum_id = self
                    .get_entity(&prop_src_id)
                    .and_then(|e| e.master_name.clone())
                    .unwrap_or_else(|| prop_src_id.clone());
                self.calculate_entity_stat(&sum_id, StatType::MaxHpPercent, false, None)
            } else if formula_type == "ByDefence" || dmg_prop_name == "Defence" {
                self.calculate_entity_stat(&prop_src_id, StatType::Def, false, None)
            } else {
                let atk = self.calculate_entity_stat(&prop_src_id, StatType::AtkBase, false, None);
                if t_idx == 0 && prop_src_id == attacker_id && first_hit_atk_offset.abs() > 1e-12 {
                    atk + first_hit_atk_offset
                } else {
                    atk
                }
            };
            let base_crit_rate = if let Some(snap) = caster_snap.as_ref() {
                snap.crit_rate
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::CritRate, false, None)
            };
            let base_crit_dmg = if let Some(snap) = caster_snap.as_ref() {
                snap.crit_dmg
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::CritDmg, false, None)
            };
            let base_dmg_boost = (if let Some(snap) = caster_snap.as_ref() {
                snap.dmg_boost
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::DmgBoost, false, None)
            }) + elem_dmg_boost
                + if t_idx == 0 && first_hit_dmg_boost_offset.abs() > 1e-12 {
                    first_hit_dmg_boost_offset
                } else {
                    0.0
                };
            let base_res_pen = if let Some(snap) = caster_snap.as_ref() {
                snap.res_pen
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::ResPen, false, None)
                    + self.modifier_engine.get_element_res_pen(&prop_src_id, &elem)
            };
            let base_def_ignore = if let Some(snap) = caster_snap.as_ref() {
                snap.def_ignore
            } else {
                self.calculate_entity_stat(
                    &prop_src_id,
                    StatType::DefShred,
                    false,
                    Some(StatusCategory::Buff),
                )
            };
            let base_elation = if let Some(snap) = caster_snap.as_ref() {
                snap.elation
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::Elation, false, None)
            };
            let base_elation_extra = if let Some(snap) = caster_snap.as_ref() {
                snap.elation_extra
            } else {
                self.calculate_entity_stat(&prop_src_id, StatType::ElationExtra, false, None)
            };
            let perm_base_mult = self.modifier_engine.get_base_damage_multi_ratio(&attacker_id);

            let dd = ctx.damage_data.as_ref().unwrap();
            let dget = |k: &str| dd.get(k).copied().unwrap_or(0.0);
            let base_mult_ratio = dget("Attacker_BaseDamageMultiRatio");
            let (eff_mult, eff_flat) = if is_break_dmg {
                let base_break = crate::damage::avatar_break_base_damage(attacker_level);
                let mut be = if let Some(snap) = caster_snap.as_ref() {
                    snap.break_effect
                } else {
                    self.calculate_entity_stat(&prop_src_id, StatType::BreakEffect, false, None)
                };
                if let Some(master_name) = self
                    .get_entity(&prop_src_id)
                    .filter(|e| e.is_memosprite)
                    .and_then(|e| e.master_name.clone())
                {
                    let master_be = self.calculate_entity_stat(&master_name, StatType::BreakEffect, false, None);
                    be = be.max(master_be);
                }
                let tgt_max_hp =
                    self.calculate_entity_stat(tid, StatType::MaxHpPercent, false, None);
                let (tgt_max_tough, tgt_is_boss) = self
                    .get_entity(tid)
                    .map(|e| (e.max_toughness, e.is_boss))
                    .unwrap_or((0.0, false));
                let pct_eff = raw_pct * hit_split;
                let base_val = if elem == "Quantum" && atk_type == "Pursued" {
                    let tough_mult = 0.5 + (tgt_max_tough / 120.0);
                    base_break * pct_eff * tough_mult * (1.0 + be)
                } else if elem == "Physical" && atk_type == "DOT" {
                    let tough_mult = 0.5 + (tgt_max_tough / 120.0);
                    let hp_ratio = if tgt_is_boss { 0.07 } else { 0.16 };
                    (tgt_max_hp * hp_ratio).min(2.0 * base_break * tough_mult) * (1.0 + be)
                } else {
                    base_break * pct_eff * (1.0 + be)
                };
                let extra_break_boost = dget("Attacker_BreakDamageExtraAddedRatio")
                    + self
                        .modifier_engine
                        .get_modifier_property_sum(&attacker_id, "BreakDamageExtraAddedRatio");
                let mut flat_v = base_val * (1.0 + extra_break_boost.max(-0.99));
                if base_mult_ratio > 0.0 {
                    flat_v *= base_mult_ratio;
                }
                if (perm_base_mult - 1.0).abs() > 1e-12 {
                    flat_v *= perm_base_mult;
                }
                (0.0, flat_v)
            } else {
                let added_pct = dget("AttackData_DamagePercentage");
                let added_flat = dget("AttackData_DamageValue");
                let mut em = dget("DamagePercentage") + added_pct * hit_split;
                let mut ef = dget("DamageValue") + added_flat * hit_split;
                if base_mult_ratio > 0.0 {
                    em *= base_mult_ratio;
                    ef *= base_mult_ratio;
                }
                if (perm_base_mult - 1.0).abs() > 1e-12
                    && !(final_formula == "ByBaseDamage" && raw_pct == 0.0)
                {
                    em *= perm_base_mult;
                    ef *= perm_base_mult;
                }
                if !extra_formula_type.is_empty() && extra_pct.abs() > 1e-12 {
                    let extra_stat_val = match extra_formula_type {
                        "ByDefence" => {
                            self.calculate_entity_stat(&prop_src_id, StatType::Def, false, None)
                        }
                        "ByMaxHP" => self.calculate_entity_stat(
                            &prop_src_id,
                            StatType::MaxHpPercent,
                            false,
                            None,
                        ),
                        "ByDefenderMaxHP" => self.calculate_entity_stat(
                            tid,
                            StatType::MaxHpPercent,
                            false,
                            None,
                        ),
                        "ByAttack" => {
                            self.calculate_entity_stat(&prop_src_id, StatType::AtkBase, false, None)
                        }
                        _ => 0.0,
                    };
                    let mut extra_eff_pct = (if base_mult_ratio > 0.0 {
                        extra_pct * base_mult_ratio
                    } else {
                        extra_pct
                    }) * hit_split;
                    if (perm_base_mult - 1.0).abs() > 1e-12 {
                        extra_eff_pct *= perm_base_mult;
                    }
                    ef += extra_stat_val * extra_eff_pct;
                }
                (em, ef)
            };

            let bonus_cr = dget("Attacker_CriticalChanceBase")
                + dget("Attacker_CriticalChance")
                + dget("CriticalChance");
            let bonus_cd = dget("Attacker_CriticalDamageBase")
                + dget("Attacker_CriticalDamage")
                + dget("CriticalDamage");
            let bonus_dmg =
                dget("Attacker_AllDamageTypeAddedRatio") + dget("AllDamageTypeAddedRatio");
            let elem_pen_dd = elem_pen_key.as_deref().map(dget).unwrap_or(0.0);
            let bonus_rp = dget("Attacker_AllDamageTypePenetrate")
                + elem_pen_dd
                + dget("AllDamageTypePenetrate")
                - dget("Defender_AllDamageTypeResistance");
            let bonus_di = -dget("Defender_DefenceAddedRatio") + dget("DefenceIgnore");
            let bonus_vuln =
                dget("Defender_AllDamageTypeTakenRatio") + dget("AllDamageTypeTakenRatio");

            let eff_crit_rate = if let Some(&fixed_cr) = dd.get("Attacker_FixedCriticalChance") {
                fixed_cr
            } else {
                base_crit_rate + bonus_cr
            };
            let force_crit = if dget("AttackData_ForceCritical") > 0.0 {
                Some(true)
            } else {
                None
            };

            // Defender AllDamageReduce & AllDamageTypeResistance aggregation (combat_ops.py:900-910)
            let mut red_mult = 1.0;
            let def_red_dd = dget("Defender_AllDamageReduce");
            if def_red_dd > 0.0 {
                red_mult *= (1.0 - def_red_dd).max(0.0);
            }
            let mut tgt_res_mod = 0.0;
            for &uid in self.modifier_engine.owner_prop_uids_slice(tid) {
                if let Some(m) = self.modifier_engine.get_modifier(uid) {
                    if !m.stats_detached {
                        if let Some(&m_red) = m.properties.get("AllDamageReduce") {
                            if m_red > 0.0 {
                                red_mult *= (1.0 - m_red).max(0.0);
                            }
                        }
                        if let Some(&m_res) = m.properties.get("AllDamageTypeResistance") {
                            tgt_res_mod += m_res;
                        }
                    }
                }
            }
            if dd
                .get("AttackData_ConstFinalDamage")
                .is_some_and(|&v| v <= 0.0)
            {
                red_mult = 0.0;
            }
            let combined_dmg_red = (1.0 - red_mult).max(0.0);

            let tgt_def_shred = self.calculate_entity_stat(
                tid,
                StatType::DefShred,
                false,
                if tgt_is_enemy {
                    None
                } else {
                    Some(StatusCategory::Debuff)
                },
            );
            let tgt_vuln =
                self.calculate_entity_stat(tid, StatType::Vulnerability, false, None) + bonus_vuln;
            let tgt_def_override = if !tgt_is_enemy {
                Some(self.calculate_entity_stat(tid, StatType::Def, false, None))
            } else {
                None
            };
            let base_res = if tgt_is_enemy {
                self.get_entity(tid)
                    .and_then(|e| e.damage_res.get(&elem).copied())
                    .unwrap_or(if has_weak { 0.0 } else { 0.20 })
            } else {
                0.0
            };

            let base_elation_pt = if let Some(&ov) = dd.get("AttackData_ElationPointNum") {
                ov
            } else if !is_indirect && self.elation_time_override_points > 0.0 {
                self.elation_time_override_points
            } else if (self.in_elation_time || ctx.current_skill_type == "Elation") && !is_indirect {
                self.elation_points
            } else {
                let mut echo_pt = self.entity_property(&attacker_id, "ElationEchoPoint");
                if echo_pt <= 0.0 && prop_src_id != attacker_id {
                    echo_pt = self.entity_property(&prop_src_id, "ElationEchoPoint");
                }
                if echo_pt <= 0.0 && ctx.caster_id != attacker_id {
                    echo_pt = self.entity_property(&ctx.caster_id, "ElationEchoPoint");
                }
                if echo_pt > 0.0 || is_indirect {
                    echo_pt
                } else {
                    self.elation_points
                }
            };
            let elation_point_num = base_elation_pt + dget("AttackData_ElationPointNumDelta");
            let extra_elation = dget("Attacker_ElationDamageAddedRatio");
            let extra_elation_extra = dget("Attacker_ElationDamageExtraAddedRatio");

            let primary_mult = if !split_entries.is_empty() {
                eff_mult * split_self_ratio
            } else {
                eff_mult
            };
            let primary_flat = if !split_entries.is_empty() {
                eff_flat * split_self_ratio
            } else {
                eff_flat
            };
            let attacker_is_countdown = self
                .get_entity(&attacker_id)
                .map(|e| e.is_countdown || e.is_battle_event)
                .unwrap_or(false);
            let resolved_force_crit = if is_break_dmg || is_dot_dmg || is_phase1_pursued {
                Some(false)
            } else if force_crit.is_some() {
                force_crit
            } else if !self.oracle.crit_oracle_queues.is_empty() && !is_true_dmg && (attacker_is_enemy || attacker_is_countdown) {
                Some(false)
            } else if !self.oracle.crit_oracle_queues.is_empty() && !attacker_is_enemy && !is_true_dmg {
                let av_cents = (self.current_av * 100.0).round() as i64;
                let atk_base = self
                    .get_entity(&attacker_id)
                    .and_then(|e| {
                        if e.is_memosprite {
                            e.master_name.clone()
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| attacker_id.clone());
                let mut key = (av_cents, atk_base.clone());
                if !self.oracle.crit_oracle_queues.contains_key(&key) {
                    if let Some((prefix, _)) = atk_base.split_once('_') {
                        key = (av_cents, prefix.to_string());
                    }
                }
                if let Some(q) = self.oracle.crit_oracle_queues.get_mut(&key) {
                    if !q.is_empty() {
                        let ab_nm = ctx.ability_name.as_str();
                        let tgt_nm = tid.as_str();
                        let idx = q
                            .iter()
                            .position(|(_, ab, tgt)| ab == ab_nm && tgt == tgt_nm)
                            .or_else(|| q.iter().position(|(_, ab, _)| !ab_nm.is_empty() && ab == ab_nm))
                            .or_else(|| q.iter().position(|(_, _, tgt)| !tgt_nm.is_empty() && tgt == tgt_nm))
                            .unwrap_or(0);
                        let (gt_crit, _, _) = q.remove(idx);
                        if !gt_crit && eff_crit_rate < 0.9999 {
                            Some(false)
                        } else {
                            Some(true)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let dmg_input = DamageInput {
                base_stat,
                skill_multiplier: primary_mult,
                flat_damage: primary_flat,
                attacker_level,
                target_level: tgt_level,
                target_is_enemy: tgt_is_enemy,
                attacker_is_enemy,
                target_def_override: tgt_def_override,
                target_base_res: base_res + tgt_res_mod,
                target_is_broken: tgt_is_broken,
                toughness_dmg_reduction: tgt_tdr,
                in_deathrattle_bypass: tgt_dr_bypass,
                crit_rate: eff_crit_rate,
                crit_dmg: base_crit_dmg + bonus_cd,
                force_crit: resolved_force_crit,
                crit_mode: self.crit_mode,
                crit_roll: 0.99,
                dmg_boost: base_dmg_boost + bonus_dmg,
                target_def_shred: tgt_def_shred,
                attacker_def_ignore: base_def_ignore + bonus_di,
                res_pen: base_res_pen + bonus_rp,
                vuln: tgt_vuln,
                is_true_damage: is_true_dmg,
                ignore_dmg_boost: is_break_dmg,
                damage_type: if is_dot_dmg {
                    DamageType::DoT
                } else if is_break_dmg {
                    DamageType::Break
                } else {
                    DamageType::Direct
                },
                is_elation_dmg: is_elation,
                elation_val: base_elation + extra_elation,
                elation_extra_val: base_elation_extra + extra_elation_extra,
                elation_point_num,
                barrier_guarded: tgt_barrier,
                target_damage_reduction: combined_dmg_red,
                fatigue: self.calculate_entity_stat(&attacker_id, StatType::Fatigue, false, None),
                min_fatigue_ratio: 0.2,
                level_final_damage_added_ratio: self
                    .modifier_engine
                    .get_level_final_damage_added_ratio(&attacker_id),
            };

            let mut bd = calculate_damage(&dmg_input);
            let mut damage_blocked = false;
            if !is_true_dmg
                && (self.modifier_engine.has_behavior_flag(tid, "BlockDamage", None)
                    || (!is_dot_dmg
                        && self
                            .modifier_engine
                            .has_behavior_flag(tid, "BlockDamageExcludeDot", None)))
            {
                bd.final_damage = 0.0;
                damage_blocked = true;
                self.attack_blocked_targets.insert(tid.clone());
            }

            // Compute effective toughness damage (including ForceStanceDamage / IgnoreWeakness / already-broken)
            let tgt_can_stance = self
                .get_entity(tid)
                .is_some_and(|e| e.max_toughness > 0.0 && !e.toughness_locked);
            let (eff_toughness_dmg, can_reduce_stance) = if tgt_is_enemy
                && !tgt_barrier
                && !damage_blocked
                && !is_break_dmg
                && stance_val > 0.0
                && tgt_can_stance
            {
                let extra_stance_ratio = ctx
                    .damage_data
                    .as_ref()
                    .and_then(|d| d.get("Attacker_StanceBreakAddedRatio").copied())
                    .unwrap_or(0.0);
                let break_eff =
                    self.calculate_entity_stat(&attacker_id, StatType::BreakEfficiency, false, None)
                        + extra_stance_ratio;
                let mut eff_amt = stance_val * (1.0 + break_eff);
                let skill_stance_entry = self.ability_stance_damage_types.get(&ctx.ability_name);
                let untyped_skill_stance =
                    !has_explicit_stance_type && matches!(skill_stance_entry, Some(None));
                let stance_elem = if let Some(es) = explicit_stance_elem {
                    es
                } else if let Some(Some(ss)) = skill_stance_entry {
                    normalize_element(ss)
                } else {
                    elem.as_str()
                };
                let has_stance_weak = !stance_elem.is_empty()
                    && self.get_entity(tid).is_some_and(|e| {
                        e.weaknesses
                            .iter()
                            .any(|w| normalize_element(w) == stance_elem)
                    });
                let elem_match =
                    ignore_weakness || untyped_skill_stance || tgt_is_broken || has_stance_weak;
                let mut can_red = elem_match && eff_amt > 0.0;
                if !elem_match
                    && eff_amt > 0.0
                    && self
                        .modifier_engine
                        .has_behavior_flag(&attacker_id, "ForceStanceDamage", None)
                {
                    let force_ratio = self
                        .modifier_engine
                        .get_modifier_property_max(&attacker_id, "ForceStanceBreakRatio")
                        .filter(|&v| v > 0.0)
                        .unwrap_or(1.0);
                    eff_amt *= force_ratio;
                    can_red = eff_amt > 0.0;
                }
                if can_red { (eff_amt, true) } else { (0.0, false) }
            } else {
                (0.0, false)
            };
            if apc_deferred_this_hit {
                apc_deferred_this_hit = false;
                self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
                if self.apc_defer_depth == 0 {
                    self.flush_dirty_apc()?;
                }
            }
            let mut actual_hp_loss = 0.0;
            let mut neg_hp_event_dmg = 0.0;
            let mut became_dead = false;
            let mut lock_hp_reached = false;
            let is_inf = self
                .get_entity(tid)
                .map(|e| e.is_infinite_hp || e.vm_phase_change_pending)
                .unwrap_or(true);
            let mut shd_absorbed = 0.0;
            let mut single_block_break_overflow: Option<f64> = None;
            let mut rem = if !is_inf {
                let (after_sb, sb_ov) = self.intercept_single_block_damage(tid, bd.final_damage, true)?;
                single_block_break_overflow = sb_ov;
                if after_sb > 0.0 {
                    let (abs, after_shd) = self.absorb_entity_shield(tid, after_sb, true)?;
                    shd_absorbed = abs;
                    if after_shd > 0.0 {
                        self.intercept_team_block_damage(tid, after_shd)?
                    } else {
                        0.0
                    }
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let mut hit_cap = if let Some(ov) = single_block_break_overflow {
                ov
            } else if self.get_entity(tid).is_some_and(|e| e.barrier_guarded) {
                0.0
            } else {
                (bd.final_damage - shd_absorbed).max(0.0)
            };
            total_captured += hit_cap;
            let shared_main_alive = self
                .hp_shared_groups
                .get(tid)
                .filter(|mid| mid.as_str() != tid.as_str())
                .is_some_and(|mid| self.get_entity(mid).is_some_and(|m| m.current_hp > 0.0));
            let mut should_fire_mortal = false;
            let mut phase_floor: f64 = if self.hp_shared_no_sub_die.contains(tid) {
                0.001
            } else {
                0.0
            };
            let mut limbo_triggered = false;
            let mut can_apply_dmg = false;
            if shared_main_alive && !is_inf && rem > 0.0 {
                actual_hp_loss = self.propagate_hp_shared_group_with_floor(
                    tid,
                    rem,
                    &attacker_id,
                    &atk_type,
                    is_nonlethal,
                )?;
            } else {
                if let Some(te) = self.get_entity_mut(tid) {
                    if !te.is_infinite_hp && !te.vm_phase_change_pending {
                        can_apply_dmg = true;
                        let hp_floor = te.min_locked_hp_floor();
                        let before_hp = te.current_hp;
                        if is_nonlethal {
                            let nonlethal_floor = before_hp.min(1.0);
                            phase_floor = phase_floor.max(nonlethal_floor);
                            rem = rem.min((before_hp - nonlethal_floor).max(0.0));
                        }
                        if hp_floor > 0.0
                            && before_hp >= hp_floor - 1e-6
                            && before_hp - rem < hp_floor - 1e-6
                        {
                            lock_hp_reached = true;
                            rem = (before_hp - hp_floor).max(0.0);
                        }
                        if !is_nonlethal
                            && hp_floor <= 0.0
                            && phase_floor <= 0.0
                            && te.is_enemy
                            && rem > 0.0
                            && before_hp > 0.0
                            && before_hp - rem <= 0.0
                        {
                            should_fire_mortal = true;
                        }
                    }
                }
                if should_fire_mortal {
                    let mut mortal_ctx = ExecutionContext::new(tid, "");
                    mortal_ctx.param_entity_id = Some(tid.clone());
                    mortal_ctx.change_value = rem;
                    mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                    self.dispatch_event("OnBeforeMortallyWonded", Some(tid), &mut mortal_ctx)?;
                }
                if can_apply_dmg {
                    if let Some(te) = self.get_entity_mut(tid) {
                        let locked_floor = te.min_locked_hp_floor();
                        let hp_floor = locked_floor.max(phase_floor);
                        let before_hp = te.current_hp;
                        if locked_floor > 0.0
                            && before_hp >= locked_floor - 1e-6
                            && before_hp - rem < locked_floor - 1e-6
                        {
                            lock_hp_reached = true;
                            rem = (before_hp - locked_floor).max(0.0);
                        } else if !is_nonlethal
                            && hp_floor <= 0.0
                            && te.is_enemy
                            && !te.is_infinite_hp
                            && rem > 0.0
                            && before_hp > 0.0
                            && before_hp - rem <= 0.0
                            && te.monster_phase.max(1) < te.max_phase.max(1)
                        {
                            te.vm_limbo_pending = true;
                            limbo_triggered = true;
                        }
                        if !te.is_enemy
                            && te.negative_hp_enabled
                            && rem > 0.0
                            && before_hp > 0.0
                            && before_hp - rem < before_hp.min(1.0)
                        {
                            let neg_floor = before_hp.min(1.0).max(hp_floor);
                            te.current_hp = neg_floor;
                            actual_hp_loss = (before_hp - neg_floor).max(0.0);
                            let overflow = (rem - actual_hp_loss).max(0.0);
                            if overflow > 0.0 {
                                te.negative_hp += overflow;
                            }
                            if actual_hp_loss == 0.0 {
                                neg_hp_event_dmg = rem;
                            }
                        } else {
                            te.current_hp = (te.current_hp - rem).max(hp_floor);
                            actual_hp_loss = (before_hp - te.current_hp).max(0.0);
                            if before_hp > 0.0 && te.current_hp <= 0.0 && !te.vm_limbo_pending {
                                became_dead = true;
                            }
                        }
                    }
                }
                if lock_hp_reached {
                    let mut lock_ctx = ExecutionContext::new(tid, "");
                    lock_ctx.param_entity_id = Some(tid.clone());
                    self.dispatch_event("OnLockHPThresholdReached", Some(tid), &mut lock_ctx)?;
                }
                if actual_hp_loss > 0.0 {
                    self.sync_hp_shared_subtargets(tid);
                }
            }
            if became_dead {
                if self.modifier_engine.has_behavior_flag(tid, "Deathrattle", None) {
                    if let Some(te) = self.get_entity_mut(tid) {
                        te.in_deathrattle_limbo = true;
                    }
                }
                if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
                    self.pending_dying_entities.push((tid.clone(), attacker_id.clone()));
                }
            }
            if actual_hp_loss > 0.0 {
                self.emit_hp_change(tid, -actual_hp_loss, Some(&attacker_id), &atk_type, true)?;
            } else if neg_hp_event_dmg > 0.0 {
                self.emit_hp_change(tid, -neg_hp_event_dmg, Some(&attacker_id), &atk_type, true)?;
            }
            if limbo_triggered {
                self.trigger_or_defer_limbo(tid, &attacker_id)?;
            }

            last_attacker_is_enemy = attacker_is_enemy;
            // Enemy hit energy gain for ally targets
            if attacker_is_enemy
                && !tgt_is_enemy
                && !is_true_dmg
                && !is_dot_dmg
                && target_was_alive
                && sp_hit_ratio > 0.0
            {
                let sp_base = self.resolve_enemy_sp_hit_base(&attacker_id, &ctx.ability_name);
                let sp_hit = sp_base * sp_hit_ratio * hit_split;
                if sp_hit > 0.0 {
                    let energy_tid = self
                        .get_entity(tid)
                        .and_then(|e| {
                            if e.is_memosprite {
                                e.master_name.clone()
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| tid.clone());
                    let can_gain = self
                        .get_entity(&energy_tid)
                        .is_some_and(|e| !e.uses_special_sp);
                    if can_gain {
                        let tgt_err = self.calculate_entity_stat(&energy_tid, StatType::Err, false, None);
                        let raw_sp_gain = sp_hit * tgt_err;
                        if let Some(te) = self.get_entity_mut(&energy_tid) {
                            te.energy = (te.energy + raw_sp_gain).clamp(0.0, te.max_energy);
                        }
                        if raw_sp_gain > 0.0 {
                            self.notify_clamped_property_change(&energy_tid, "CurrentSP", raw_sp_gain)?;
                        }
                    }
                }
            }

            if bd.final_damage > 0.0 || bd.base_dmg > 0.0 || !split_entries.is_empty() {
                let atk_t = if is_break_dmg && !is_dot_dmg {
                    "Break"
                } else {
                    atk_type.as_str()
                };
                self.record_damage_event(
                    &attacker_id,
                    tid,
                    &ctx.ability_name,
                    &elem,
                    &ctx.current_skill_type,
                    atk_t,
                    eff_toughness_dmg,
                    is_dot_dmg,
                    bd,
                );
            }

            // Apply toughness reduction, Weakness Break, and Exo-Toughness (Red Stance) pipeline
            if can_reduce_stance && eff_toughness_dmg > 0.0 {
                let break_dmg_sum = self.apply_toughness_reduction(
                    &attacker_id,
                    tid,
                    &elem,
                    eff_toughness_dmg,
                    &ctx.ability_name,
                    bh_span,
                )?;
                hit_cap += break_dmg_sum;
                total_captured += break_dmg_sum;
            }

            for (st_ids, st_ratio) in split_entries {
                if st_ratio > 1e-9 {
                    let mut sp_tpl = dmg_input.clone();
                    sp_tpl.skill_multiplier = eff_mult * st_ratio;
                    sp_tpl.flat_damage = eff_flat * st_ratio;
                    deferred_splits.push((st_ids, st_ratio, sp_tpl));
                }
            }

            if hit_cutoff_active {
                self.modifier_engine.active_hit_order_cutoff = prev_hit_cutoff;
            }
            if apc_deferred_this_hit {
                self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
                if self.apc_defer_depth == 0 {
                    self.flush_dirty_apc()?;
                }
            }

            if let Some(dmap) = ctx.damage_data.as_mut() {
                dmap.insert("IsCrit".to_string(), if bd.is_crit { 1.0 } else { 0.0 });
                dmap.insert("FinalDamage".to_string(), hit_cap);
                dmap.insert("Result_FinalDamageBase".to_string(), hit_cap);
            }
            if !is_true_dmg && !is_nested_sub {
                self.dispatch_event("OnAfterHit", Some(&attacker_id), ctx)?;
                self.dispatch_event_with_p12(
                    "OnListenAfterHit",
                    None,
                    ctx,
                    Some(attacker_id.clone()),
                    Some(tid.clone()),
                )?;
                if !is_additional_dmg {
                    self.dispatch_event_with_p1(
                        "OnAfterBeingHit",
                        Some(tid),
                        ctx,
                        Some(attacker_id.clone()),
                    )?;
                    self.dispatch_event_with_p12(
                        "OnListenAfterBeingHit",
                        None,
                        ctx,
                        Some(tid.clone()),
                        Some(attacker_id.clone()),
                    )?;
                }
            }
            self.dispatch_event_with_p1(
                "OnAfterBeingHitAll",
                Some(tid),
                ctx,
                Some(attacker_id.clone()),
            )?;
            self.dispatch_event_with_p12(
                "OnListenAfterBeingHitAll",
                None,
                ctx,
                Some(tid.clone()),
                Some(attacker_id.clone()),
            )?;
            if !is_true_dmg {
                self.dispatch_event("OnAfterHitAll", Some(&attacker_id), ctx)?;
            }
        }
        ctx.param_entity_stack.pop();
        ctx.param_entity_id = saved_p1.clone();
        if is_break_dmg && is_dot_dmg {
            ctx.current_attack_type = atk_type.clone();
        }

        // Resolve deferred HitDamageSplit secondary targets
        for (st_ids, _st_ratio, sp_tpl) in deferred_splits {
            for st_id in st_ids {
                let Some((st_level, st_is_enemy, st_is_broken, st_tdr, st_barrier, st_has_weak)) = self
                    .get_entity(&st_id)
                    .map(|e| {
                        let hw = !elem.is_empty()
                            && e.weaknesses.iter().any(|w| normalize_element(w) == elem);
                        (
                            e.level,
                            e.is_enemy,
                            e.is_broken,
                            e.toughness_dmg_reduction,
                            e.barrier_guarded,
                            hw,
                        )
                    })
                else {
                    continue;
                };
                let mut sp_input = sp_tpl.clone();
                sp_input.target_level = st_level;
                sp_input.target_is_enemy = st_is_enemy;
                sp_input.target_is_broken = st_is_broken;
                sp_input.toughness_dmg_reduction = st_tdr;
                sp_input.barrier_guarded = st_barrier;
                let mut st_red_mult: f64 = 1.0;
                let mut st_res_mod: f64 = 0.0;
                if !is_true_dmg {
                    let mut st_ctx = ExecutionContext::new(&attacker_id, &ctx.ability_name);
                    st_ctx.param_entity_id = Some(attacker_id.clone());
                    st_ctx.current_attack_type = atk_type.clone();
                    st_ctx.damage_data = Some(FxHashMap::default());
                    st_ctx.damage_tags = ctx.damage_tags.clone();
                    self.dispatch_event("OnBeforeBeingHitAll", Some(&st_id), &mut st_ctx)?;
                    if let Some(sdd) = st_ctx.damage_data.as_ref() {
                        let sg = |k: &str| sdd.get(k).copied().unwrap_or(0.0);
                        sp_input.dmg_boost += sg("Attacker_AllDamageTypeAddedRatio");
                        sp_input.attacker_def_ignore -= sg("Defender_DefenceAddedRatio");
                        sp_input.crit_dmg += sg("Attacker_CriticalDamageBase") + sg("Attacker_CriticalDamage");
                        let bmr = sg("Attacker_BaseDamageMultiRatio");
                        if bmr > 0.0 {
                            sp_input.skill_multiplier *= bmr;
                            sp_input.flat_damage *= bmr;
                        }
                        sp_input.elation_val += sg("Attacker_ElationDamageAddedRatio");
                        sp_input.elation_extra_val += sg("Attacker_ElationDamageExtraAddedRatio");
                        sp_input.elation_point_num += sg("AttackData_ElationPointNumDelta");
                        st_res_mod += sg("Defender_AllDamageTypeResistance");
                        let sdr = sg("Defender_AllDamageReduce");
                        if sdr > 0.0 {
                            st_red_mult *= (1.0 - sdr).max(0.0);
                        }
                        sp_input.vuln = self.calculate_entity_stat(&st_id, StatType::Vulnerability, false, None)
                            + sg("Defender_AllDamageTypeTakenRatio");
                    }
                    for &uid in self.modifier_engine.owner_prop_uids_slice(&st_id) {
                        if let Some(m) = self.modifier_engine.get_modifier(uid) {
                            if !m.stats_detached {
                                if let Some(&mr) = m.properties.get("AllDamageReduce") {
                                    if mr > 0.0 {
                                        st_red_mult *= (1.0 - mr).max(0.0);
                                    }
                                }
                                if let Some(&mres) = m.properties.get("AllDamageTypeResistance") {
                                    st_res_mod += mres;
                                }
                            }
                        }
                    }
                } else {
                    sp_input.vuln = self.calculate_entity_stat(&st_id, StatType::Vulnerability, false, None);
                }
                sp_input.target_damage_reduction = (1.0 - st_red_mult).max(0.0);
                sp_input.target_def_shred = self.calculate_entity_stat(
                    &st_id,
                    StatType::DefShred,
                    false,
                    if st_is_enemy { None } else { Some(StatusCategory::Debuff) },
                );
                sp_input.target_def_override = if !st_is_enemy {
                    Some(self.calculate_entity_stat(&st_id, StatType::Def, false, None))
                } else {
                    None
                };
                let st_base_res = if st_is_enemy {
                    self.get_entity(&st_id)
                        .and_then(|e| e.damage_res.get(&elem).copied())
                        .unwrap_or(if st_has_weak { 0.0 } else { 0.20 })
                } else {
                    0.0
                };
                sp_input.target_base_res = st_base_res + st_res_mod;
                if !self.oracle.crit_oracle_queues.is_empty()
                    && !attacker_is_enemy
                    && !is_true_dmg
                    && !is_break_dmg
                    && !is_dot_dmg
                    && !is_phase1_pursued
                    && !self
                        .get_entity(&attacker_id)
                        .is_some_and(|e| e.is_countdown || e.is_battle_event)
                {
                    let av_cents = (self.current_av * 100.0).round() as i64;
                    let atk_base = self
                        .get_entity(&attacker_id)
                        .and_then(|e| {
                            if e.is_memosprite {
                                e.master_name.clone()
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| attacker_id.clone());
                    let mut key = (av_cents, atk_base.clone());
                    if !self.oracle.crit_oracle_queues.contains_key(&key) {
                        if let Some((prefix, _)) = atk_base.split_once('_') {
                            key = (av_cents, prefix.to_string());
                        }
                    }
                    if let Some(q) = self.oracle.crit_oracle_queues.get_mut(&key) {
                        if !q.is_empty() {
                            let ab_nm = ctx.ability_name.as_str();
                            let tgt_nm = st_id.as_str();
                            let idx = q
                                .iter()
                                .position(|(_, ab, tgt)| ab == ab_nm && tgt == tgt_nm)
                                .or_else(|| q.iter().position(|(_, ab, _)| !ab_nm.is_empty() && ab == ab_nm))
                                .or_else(|| q.iter().position(|(_, _, tgt)| !tgt_nm.is_empty() && tgt == tgt_nm))
                                .unwrap_or(0);
                            let (gt_crit, _, _) = q.remove(idx);
                            if !gt_crit && sp_input.crit_rate < 0.9999 {
                                sp_input.force_crit = Some(false);
                            } else {
                                sp_input.force_crit = Some(true);
                            }
                        }
                    }
                }
                let sp_bd = calculate_damage(&sp_input);
                let mut sp_actual_loss = 0.0;
                let mut sp_became_dead = false;
                let mut sp_shd_absorbed = 0.0;
                let is_inf = self
                    .get_entity(&st_id)
                    .map(|e| e.is_infinite_hp || e.vm_phase_change_pending)
                    .unwrap_or(true);
                let sp_rem = if !is_inf {
                    let (absorbed, after_shd) = self.absorb_entity_shield(&st_id, sp_bd.final_damage, true)?;
                    sp_shd_absorbed = absorbed;
                    if after_shd > 0.0 {
                        self.intercept_team_block_damage(&st_id, after_shd)?
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                if !st_barrier {
                    total_captured += (sp_bd.final_damage - sp_shd_absorbed).max(0.0);
                }
                let sp_shared_main_alive = self
                    .hp_shared_groups
                    .get(&st_id)
                    .filter(|mid| mid.as_str() != st_id.as_str())
                    .is_some_and(|mid| self.get_entity(mid).is_some_and(|m| m.current_hp > 0.0));
                let mut sp_limbo_triggered = false;
                let mut sp_lock_hp_reached = false;
                if sp_shared_main_alive && !is_inf && sp_rem > 0.0 {
                    sp_actual_loss = self.propagate_hp_shared_group(&st_id, sp_rem, &attacker_id)?;
                } else {
                    let mut sp_should_fire_mortal = false;
                    let sp_phase_floor: f64 = if self.hp_shared_no_sub_die.contains(&st_id) {
                        0.001
                    } else {
                        0.0
                    };
                    let mut sp_can_apply = false;
                    let mut rem = sp_rem;
                    if let Some(te) = self.get_entity_mut(&st_id) {
                        if !te.is_infinite_hp && !te.vm_phase_change_pending {
                            sp_can_apply = true;
                            let locked_floor = te.min_locked_hp_floor();
                            let before_hp = te.current_hp;
                            if locked_floor > 0.0
                                && before_hp >= locked_floor - 1e-6
                                && before_hp - rem < locked_floor - 1e-6
                            {
                                sp_lock_hp_reached = true;
                                rem = (before_hp - locked_floor).max(0.0);
                            }
                            if sp_phase_floor <= 0.0 && te.is_enemy && rem > 0.0 && before_hp > 0.0 && before_hp - rem <= 0.0 {
                                if te.monster_phase.max(1) < te.max_phase.max(1) {
                                    te.vm_limbo_pending = true;
                                    sp_limbo_triggered = true;
                                } else {
                                    sp_should_fire_mortal = true;
                                }
                            }
                        }
                    }
                    if sp_should_fire_mortal {
                        let mut mortal_ctx = ExecutionContext::new(&st_id, "");
                        mortal_ctx.param_entity_id = Some(st_id.clone());
                        mortal_ctx.change_value = rem;
                        mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                        self.dispatch_event("OnBeforeMortallyWonded", Some(&st_id), &mut mortal_ctx)?;
                    }
                    if sp_can_apply {
                        if let Some(te) = self.get_entity_mut(&st_id) {
                            let locked_floor = te.min_locked_hp_floor();
                            let hp_floor = locked_floor.max(sp_phase_floor);
                            let before_hp = te.current_hp;
                            if locked_floor > 0.0
                                && before_hp >= locked_floor - 1e-6
                                && before_hp - rem < locked_floor - 1e-6
                            {
                                sp_lock_hp_reached = true;
                            }
                            te.current_hp = (te.current_hp - rem).max(hp_floor);
                            sp_actual_loss = (before_hp - te.current_hp).max(0.0);
                            if before_hp > 0.0 && te.current_hp <= 0.0 && !te.vm_limbo_pending {
                                sp_became_dead = true;
                            }
                        }
                    }
                }
                if sp_lock_hp_reached {
                    let mut lock_ctx = ExecutionContext::new(&st_id, "");
                    lock_ctx.param_entity_id = Some(st_id.clone());
                    self.dispatch_event("OnLockHPThresholdReached", Some(&st_id), &mut lock_ctx)?;
                }
                if sp_actual_loss > 0.0 {
                    if !sp_shared_main_alive {
                        self.sync_hp_shared_subtargets(&st_id);
                    }
                    self.emit_hp_change(&st_id, -sp_actual_loss, Some(&attacker_id), &atk_type, true)?;
                }
                if sp_limbo_triggered {
                    self.trigger_or_defer_limbo(&st_id, &attacker_id)?;
                }
                if sp_became_dead {
                    if self.modifier_engine.has_behavior_flag(&st_id, "Deathrattle", None) {
                        if let Some(te) = self.get_entity_mut(&st_id) {
                            te.in_deathrattle_limbo = true;
                        }
                    }
                    if !self.pending_dying_entities.iter().any(|(d, _)| d == &st_id) {
                        self.pending_dying_entities.push((st_id.clone(), attacker_id.clone()));
                    }
                }
                if sp_bd.final_damage > 0.0 {
                    let atk_t = if is_break_dmg && !is_dot_dmg {
                        "Break"
                    } else {
                        atk_type.as_str()
                    };
                    self.record_damage_event(
                        &attacker_id,
                        &st_id,
                        &ctx.ability_name,
                        &elem,
                        &ctx.current_skill_type,
                        atk_t,
                        0.0,
                        is_dot_dmg,
                        sp_bd,
                    );
                }
            }
        }

        // Ally primary hit energy gain (once per DamageByAttackProperty)
        if any_alive_target_hit
            && !is_true_dmg
            && !is_dot_dmg
            && !is_additional_dmg
            && !is_indirect
            && !self.in_after_attack
            && !last_attacker_is_enemy
            && !self.skill_sp_explicit_modify_granted
            && sp_hit_ratio > 0.0
        {
            let ep_tid = self
                .get_entity(&attacker_id)
                .and_then(|ae| {
                    if ae.is_memosprite && ae.max_energy <= 0.0 {
                        ae.master_name.clone()
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| attacker_id.clone());
            let can_gain = self
                .get_entity(&ep_tid)
                .is_some_and(|e| !e.uses_special_sp);
            if can_gain {
                let err = self.calculate_entity_stat(&ep_tid, StatType::Err, false, None);
                if let Some(act_sp_base) = self.active_skill_sp_base {
                    if act_sp_base > 0.0 {
                        let gain = act_sp_base * sp_hit_ratio * hit_split * err;
                        let mut actual_gain = 0.0;
                        if let Some(ae) = self.get_entity_mut(&ep_tid) {
                            let prev = ae.energy;
                            ae.energy = (ae.energy + gain).clamp(0.0, ae.max_energy);
                            actual_gain = ae.energy - prev;
                        }
                        self.skill_sp_ratio_granted = true;
                        self.notify_clamped_property_change(&ep_tid, "CurrentSP", gain)?;
                        if self
                            .modifier_engine
                            .has_event_listeners("OnSPChange", Some(&ep_tid))
                        {
                            let mut sp_ctx =
                                ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                            sp_ctx.param_entity_id = Some(ep_tid.clone());
                            sp_ctx.change_value = actual_gain;
                            sp_ctx.change_value2 = gain;
                            sp_ctx.change_raw_delta = gain;
                            sp_ctx.change_clamped_add = (gain - actual_gain).max(0.0);
                            self.dispatch_event("OnSPChange", Some(&ep_tid), &mut sp_ctx)?;
                        }
                    }
                }
            }
        }

        let mut final_dd = base_ddata.clone();
        final_dd.insert("FinalDamage".to_string(), total_captured);
        final_dd.insert("Result_FinalDamageBase".to_string(), total_captured);
        ctx.damage_data = Some(final_dd);
        if !is_true_dmg {
            self.dispatch_event_with_p1(
                "OnListenAfterHitAll",
                None,
                ctx,
                Some(attacker_id.clone()),
            )?;
        }
        if is_primary_attack {
            let merged_targets = self
                .attack_targets_by_attacker
                .get(&attacker_id)
                .cloned()
                .unwrap_or_else(|| targets.clone());
            let same_attacker = self
                .pending_after_attack
                .as_ref()
                .is_some_and(|p| p.attacker_id == attacker_id);
            if same_attacker {
                if let Some(p) = self.pending_after_attack.as_mut() {
                    p.total_damage += total_captured;
                    for tid in merged_targets {
                        if !p.target_ids.contains(&tid) {
                            p.target_ids.push(tid);
                        }
                    }
                }
            } else {
                if self.pending_after_attack.is_some() {
                    self.settle_attack_boundary()?;
                }
                self.pending_after_attack = Some(PendingAfterAttack {
                    attacker_id: attacker_id.clone(),
                    ability_name: ctx.ability_name.clone(),
                    target_ids: merged_targets,
                    attack_type: atk_type,
                    skill_type: ctx.current_skill_type.clone(),
                    total_damage: total_captured,
                    base_ddata,
                });
            }
            if self.attack_scope_depth == 0 {
                self.settle_attack_boundary()?;
            }
        }
        Ok(())
        })();
        ctx.attack_target_ids = saved_atk_targets;
        ctx.current_attack_type = saved_atk_type;
        ctx.damage_data = saved_ddata;
        ctx.damage_meta = saved_dmeta;
        ctx.current_damage_defender = saved_current_defender;
        ctx.damage_tags = saved_dtags;
        ctx.param_entity_id = saved_p1;
        ctx.param_entity2_id = saved_p2;
        ctx.param_entity_stack.truncate(saved_pstack_len);
        if !self.in_after_attack {
            self.restore_pending_exit_break_tdr();
        }
        body_res
    }

    pub(crate) fn apply_toughness_reduction(
        &mut self,
        attacker_id: &str,
        tid: &str,
        elem: &str,
        eff_toughness_dmg: f64,
        ability_name: &str,
        bh_span: Option<(u64, u64)>,
    ) -> Result<f64, String> {
        let (is_broken_pre, is_red_active_pre, planned_bar) = self
            .get_entity(tid)
            .map(|e| {
                let brk = e.is_broken;
                let red = brk && e.red_stance_active && e.current_red_stance > 0.0;
                let bar = if red {
                    e.current_red_stance
                } else if brk {
                    0.0
                } else {
                    e.current_toughness
                };
                (brk, red, bar)
            })
            .unwrap_or((false, false, 0.0));
        let _ = (is_broken_pre, is_red_active_pre);

        let mut st_ctx = ExecutionContext::new(tid, ability_name);
        st_ctx.param_entity_id = Some(attacker_id.to_string());
        st_ctx.change_value = planned_bar.min(eff_toughness_dmg);
        st_ctx.change_value2 = eff_toughness_dmg;
        self.dispatch_event("OnBeforeBeingStanceDamage", Some(tid), &mut st_ctx)?;

        let mut rem_amount = eff_toughness_dmg;
        let break_loop_start_order = self.modifier_engine.next_order_snapshot();
        let mut did_normal_break_this_hit = false;
        let mut total_break_dmg = 0.0;

        for brk_iter in 0..8 {
            if rem_amount <= 1e-9 {
                break;
            }
            if brk_iter > 0
                && self
                    .get_entity(tid)
                    .is_some_and(|e| e.current_hp <= 0.0)
            {
                break;
            }
            let in_red = self.get_entity(tid).is_some_and(|e| e.is_broken);
            let (overflow, is_red_stance_break, was_already_broken, is_sub_stance) = if in_red {
                let Some(te) = self.get_entity_mut(tid) else {
                    break;
                };
                if te.current_hp <= 0.0 || !(te.red_stance_active && te.current_red_stance > 0.0) {
                    break;
                }
                let cur_bar = te.current_red_stance;
                let cut = cur_bar.min(rem_amount);
                let ov = (rem_amount - cut).max(0.0);
                te.current_red_stance = (cur_bar - cut).max(0.0);
                rem_amount = 0.0;
                if te.current_red_stance > 0.0 {
                    break;
                }
                te.red_stance_count = (te.red_stance_count - 1).max(0);
                if te.red_stance_count > 0 && te.max_red_stance > 0.0 {
                    te.current_red_stance = (te.max_red_stance - ov).max(0.0);
                    te.red_stance_active = true;
                    rem_amount = if te.current_red_stance > 0.0 {
                        0.0
                    } else {
                        ov - te.max_red_stance
                    };
                } else {
                    te.red_stance_active = false;
                    te.current_red_stance = 0.0;
                }
                (ov, true, true, false)
            } else {
                let Some(te) = self.get_entity_mut(tid) else {
                    break;
                };
                if te.current_toughness <= 0.0 {
                    break;
                }
                let cut = te.current_toughness.min(rem_amount);
                let ov = (rem_amount - cut).max(0.0);
                te.current_toughness = (te.current_toughness - cut).max(0.0);
                if te.current_toughness <= 1e-6 {
                    te.current_toughness = 0.0;
                }
                if te.current_toughness > 0.0 {
                    break;
                }
                let cur_sc = te.current_stance_count.max(1);
                if cur_sc > 1 {
                    te.current_stance_count = cur_sc - 1;
                    te.current_toughness = (te.max_toughness - ov).max(0.0);
                    rem_amount = if te.current_toughness <= 1e-6 && ov > te.max_toughness {
                        ov - te.max_toughness
                    } else {
                        0.0
                    };
                    (ov, false, false, true)
                } else {
                    te.current_stance_count = 0;
                    te.is_broken = true;
                    te.delay_action(0.25);
                    let pushed_back = te.distance_remaining > 1e-6;
                    if pushed_back {
                        self.ready_queue.retain(|n| n != tid);
                        self.natural_due_names.remove(tid);
                    }
                    rem_amount = ov;
                    (ov, false, false, false)
                }
            };

            // Dispatch OnBeforeBeingBreak (skipped on sub-stance bar depletion)
            if !is_sub_stance {
                let mut bbb_ctx = ExecutionContext::new(tid, ability_name);
                bbb_ctx.param_entity_id = Some(attacker_id.to_string());
                self.dispatch_event("OnBeforeBeingBreak", Some(tid), &mut bbb_ctx)?;
            }
            self.flush_dirty_apc()?;

            // Compute Weakness Break damage (matching simulator/effects.py:512-668)
            let (atk_lvl, atk_is_memo, atk_master) = self
                .get_entity(attacker_id)
                .map(|e| (e.level, e.is_memosprite, e.master_name.clone()))
                .unwrap_or((80, false, None));
            let base_break = crate::damage::avatar_break_base_damage(atk_lvl);
            let elem_mult = match elem {
                "Physical" | "Fire" => 2.0,
                "Wind" => 1.5,
                "Quantum" | "Imaginary" => 0.5,
                _ => 1.0,
            };

            let mut be = self.calculate_entity_stat(attacker_id, StatType::BreakEffect, false, None);
            if atk_is_memo {
                if let Some(ref m_name) = atk_master {
                    let m_be = self.calculate_entity_stat(m_name, StatType::BreakEffect, false, None);
                    if m_be > be {
                        be = m_be;
                    }
                }
            }
            if let Some((bh_lo, bh_hi)) = bh_span {
                for &uid in self.modifier_engine.owner_prop_uids_slice(attacker_id) {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        if !m.stats_detached && m.spawn_order >= bh_lo && m.spawn_order < bh_hi {
                            be -= m.properties.get("BreakDamageAddedRatioBase").copied().unwrap_or(0.0);
                            be -= m.properties.get("BreakDamageAddedRatio").copied().unwrap_or(0.0);
                        }
                    }
                }
            }
            be = crate::status::snap_break_effect(be);
            let (max_toughness, tgt_lvl, tgt_is_enemy, base_res, base_tdr, tgt_is_boss) = self
                .get_entity(tid)
                .map(|e| {
                    let br = e.damage_res.get(elem).copied().unwrap_or(0.0);
                    (e.max_toughness, e.level, e.is_enemy, br, e.toughness_dmg_reduction, e.is_boss)
                })
                .unwrap_or((0.0, 100, true, 0.0, 0.10, false));
            let tough_mult = 0.5 + (max_toughness / 120.0);
            let def_shred = self.calculate_entity_stat(tid, StatType::DefShred, false, None);
            let mut def_ignore = self.calculate_entity_stat(attacker_id, StatType::DefShred, false, None);
            let mut res_pen = self.calculate_entity_stat(attacker_id, StatType::ResPen, false, None);
            let mut vuln = self.calculate_entity_stat(tid, StatType::Vulnerability, false, None);
            if did_normal_break_this_hit && is_red_stance_break {
                for &uid in self.modifier_engine.owner_prop_uids_slice(tid) {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        if !m.stats_detached && m.spawn_order >= break_loop_start_order {
                            vuln -= m.properties.get("AllDamageTypeTakenRatio").copied().unwrap_or(0.0);
                        }
                    }
                }
            }
            let mut red_mult = 1.0_f64;
            let mut vm_base_multi = 1.0_f64;
            let mut extra_break_boost = 0.0_f64;

            // Collect attacker OnBeforeHitAll / OnListenBeforeHitAll for ElementDamage
            {
                let mut brk_dmeta: FxHashMap<String, String> = FxHashMap::default();
                brk_dmeta.insert("Element".to_string(), elem.to_string());
                brk_dmeta.insert("CustomName".to_string(), String::new());
                let mut brk_hit_ctx = ExecutionContext::new(attacker_id, ability_name);
                brk_hit_ctx.param_entity_id = Some(tid.to_string());
                brk_hit_ctx.attack_target_ids = vec![tid.to_string()];
                brk_hit_ctx.current_attack_type = "ElementDamage".to_string();
                brk_hit_ctx.damage_data = Some(FxHashMap::default());
                brk_hit_ctx.damage_meta = Some(brk_dmeta.clone());
                self.dispatch_event("OnBeforeHitAll", Some(attacker_id), &mut brk_hit_ctx)?;
                self.dispatch_event_with_p12(
                    "OnListenBeforeHitAll",
                    None,
                    &mut brk_hit_ctx,
                    Some(attacker_id.to_string()),
                    Some(tid.to_string()),
                )?;
                let dd = brk_hit_ctx.damage_data.as_ref();
                if let Some(dd) = dd {
                    let dget = |k: &str| dd.get(k).copied().unwrap_or(0.0);
                    def_ignore += -dget("Defender_DefenceAddedRatio");
                    let elem_pen = element_penetrate_prop(elem)
                        .map(|p| dget(&format!("Attacker_{p}")))
                        .unwrap_or(0.0);
                    res_pen += dget("Attacker_AllDamageTypePenetrate") + elem_pen;
                    res_pen += self.modifier_engine.get_element_res_pen(attacker_id, elem);
                    res_pen -= dget("Defender_AllDamageTypeResistance");
                    vuln += dget("Defender_AllDamageTypeTakenRatio");
                    vuln += dget("Defender_BreakDamageTakenRatio");
                    let atk_bmr = dget("Attacker_BaseDamageMultiRatio");
                    if atk_bmr != 0.0 {
                        vm_base_multi *= atk_bmr;
                    }
                    extra_break_boost += dget("Attacker_BreakDamageExtraAddedRatio");
                    let atk_def_red = dget("Defender_AllDamageReduce");
                    if atk_def_red > 0.0 {
                        red_mult *= (1.0 - atk_def_red).max(0.0);
                    }
                    if dd
                        .get("AttackData_ConstFinalDamage")
                        .is_some_and(|&v| v <= 0.0)
                    {
                        red_mult = 0.0;
                    }
                } else {
                    res_pen += self.modifier_engine.get_element_res_pen(attacker_id, elem);
                }
            }
            for &uid in self.modifier_engine.owner_prop_uids_slice(attacker_id) {
                if let Some(m) = self.modifier_engine.get_modifier(uid) {
                    if !m.stats_detached {
                        extra_break_boost += m
                            .properties
                            .get("BreakDamageExtraAddedRatio")
                            .copied()
                            .unwrap_or(0.0);
                    }
                }
            }
            vm_base_multi *= self.modifier_engine.get_base_damage_multi_ratio(attacker_id);

            // Collect target OnBeforeBeingHitAll & static defender modifiers
            if tgt_is_enemy {
                let mut tgt_dmeta: FxHashMap<String, String> = FxHashMap::default();
                tgt_dmeta.insert("Element".to_string(), elem.to_string());
                tgt_dmeta.insert("CustomName".to_string(), String::new());
                let mut tgt_hit_ctx = ExecutionContext::new(tid, ability_name);
                tgt_hit_ctx.param_entity_id = Some(attacker_id.to_string());
                tgt_hit_ctx.current_attack_type = "ElementDamage".to_string();
                tgt_hit_ctx.damage_data = Some(FxHashMap::default());
                tgt_hit_ctx.damage_meta = Some(tgt_dmeta);
                self.dispatch_event("OnBeforeBeingHitAll", Some(tid), &mut tgt_hit_ctx)?;
                let mut tgt_res_mod = 0.0;
                if let Some(tdd) = tgt_hit_ctx.damage_data.as_ref() {
                    let tdget = |k: &str| tdd.get(k).copied().unwrap_or(0.0);
                    vuln += tdget("Defender_AllDamageTypeTakenRatio");
                    vuln += tdget("Defender_BreakDamageTakenRatio");
                    def_ignore += -tdget("Defender_DefenceAddedRatio");
                    let t_elem_pen = element_penetrate_prop(elem)
                        .map(|p| tdget(&format!("Attacker_{p}")))
                        .unwrap_or(0.0);
                    res_pen += tdget("Attacker_AllDamageTypePenetrate") + t_elem_pen;
                    let tgt_bmr = tdget("Attacker_BaseDamageMultiRatio");
                    if tgt_bmr != 0.0 {
                        vm_base_multi *= tgt_bmr;
                    }
                    extra_break_boost += tdget("Attacker_BreakDamageExtraAddedRatio");
                    tgt_res_mod = tdget("Defender_AllDamageTypeResistance");
                    let def_red = tdget("Defender_AllDamageReduce");
                    if def_red > 0.0 {
                        red_mult *= (1.0 - def_red).max(0.0);
                    }
                    if tdd
                        .get("AttackData_ConstFinalDamage")
                        .is_some_and(|&v| v <= 0.0)
                    {
                        red_mult = 0.0;
                    }
                }
                for &uid in self.modifier_engine.owner_prop_uids_slice(tid) {
                    if let Some(m) = self.modifier_engine.get_modifier(uid) {
                        if m.stats_detached {
                            continue;
                        }
                        if did_normal_break_this_hit
                            && is_red_stance_break
                            && m.spawn_order >= break_loop_start_order
                        {
                            continue;
                        }
                        if let Some(&m_red) = m.properties.get("AllDamageReduce") {
                            if m_red > 0.0 {
                                red_mult *= (1.0 - m_red).max(0.0);
                            }
                        }
                        tgt_res_mod += m
                            .properties
                            .get("AllDamageTypeResistance")
                            .copied()
                            .unwrap_or(0.0);
                        vuln += m
                            .properties
                            .get("BreakDamageTakenRatio")
                            .copied()
                            .unwrap_or(0.0);
                    }
                }
                res_pen += -tgt_res_mod;
            }

            let dr = (1.0 - red_mult).clamp(0.0, 1.0);
            let def_mult = (atk_lvl as f64 + 20.0)
                / ((tgt_lvl as f64 + 20.0) * (1.0 - def_shred - def_ignore).max(0.0)
                    + (atk_lvl as f64 + 20.0));
            let res_mult = 1.0 - (base_res - res_pen);
            let vuln_mult = 1.0 + vuln;
            let tough_red_mult = if was_already_broken {
                1.0
            } else {
                (1.0 - base_tdr).max(0.0)
            };
            let break_dmg = base_break
                * elem_mult
                * tough_mult
                * (1.0 + be)
                * (1.0 + extra_break_boost.max(-0.99))
                * def_mult
                * res_mult
                * vuln_mult
                * tough_red_mult
                * (1.0 - dr)
                * vm_base_multi;
            total_break_dmg += break_dmg;
            if self.record_break_damage && break_dmg > 0.0 {
                let bd = DamageBreakdown {
                    base_dmg: base_break * elem_mult * tough_mult,
                    crit_mult: 1.0,
                    is_crit: false,
                    dmg_boost_mult: (1.0 + be) * (1.0 + extra_break_boost.max(-0.99)),
                    def_mult,
                    res_mult,
                    vuln_mult,
                    reduction_mult: tough_red_mult,
                    barrier_mult: 1.0 - dr,
                    fatigue_mult: 1.0,
                    final_damage: break_dmg,
                    dmg_boost: be,
                    def_shred: def_shred + def_ignore,
                    eff_res: base_res - res_pen,
                    elation_point_num: 0.0,
                    punchline_mult: 1.0,
                };
                self.record_damage_event(
                    attacker_id,
                    tid,
                    "WeaknessBreak",
                    elem,
                    "Break",
                    "Break",
                    0.0,
                    false,
                    bd,
                );
            }

            // Apply break HP loss (matching effects.py:670-704)
            let mut break_killed = false;
            let mut real_break_loss = 0.0;
            let is_inf = self
                .get_entity(tid)
                .is_some_and(|e| e.is_infinite_hp || e.vm_phase_change_pending);
            if !is_inf && break_dmg > 0.0 {
                let (_shd_abs, break_rem) = self.absorb_entity_shield(tid, break_dmg, true)?;
                let mut break_limbo_triggered = false;
                let mut break_lock_hp_reached = false;
                if break_rem > 0.0 {
                    if self.hp_shared_groups.contains_key(tid) {
                        real_break_loss =
                            self.propagate_hp_shared_group(tid, break_rem, attacker_id)?;
                    } else {
                        let mut break_should_fire_mortal = false;
                        let phase_floor = if self.hp_shared_no_sub_die.contains(tid) {
                            0.001
                        } else {
                            0.0
                        };
                        let mut rem = break_rem;
                        if let Some(te) = self.get_entity_mut(tid) {
                            let locked_floor = te.min_locked_hp_floor();
                            let old_hp = te.current_hp;
                            if locked_floor > 0.0
                                && old_hp >= locked_floor - 1e-6
                                && old_hp - rem < locked_floor - 1e-6
                            {
                                break_lock_hp_reached = true;
                                rem = (old_hp - locked_floor).max(0.0);
                            }
                            if phase_floor <= 0.0 && te.is_enemy && rem > 0.0 && old_hp > 0.0 && old_hp - rem <= 0.0 {
                                if te.monster_phase.max(1) < te.max_phase.max(1) {
                                    te.vm_limbo_pending = true;
                                    break_limbo_triggered = true;
                                } else {
                                    break_should_fire_mortal = true;
                                }
                            }
                        }
                        if break_should_fire_mortal {
                            let mut mortal_ctx = ExecutionContext::new(tid, "");
                            mortal_ctx.param_entity_id = Some(tid.to_string());
                            mortal_ctx.change_value = rem;
                            mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
                            self.dispatch_event("OnBeforeMortallyWonded", Some(tid), &mut mortal_ctx)?;
                        }
                        if let Some(te) = self.get_entity_mut(tid) {
                            let was_strictly_alive = te.current_hp > 0.0;
                            let locked_floor = te.min_locked_hp_floor();
                            let hp_floor = locked_floor.max(phase_floor);
                            let old_hp = te.current_hp;
                            if locked_floor > 0.0
                                && old_hp >= locked_floor - 1e-6
                                && old_hp - rem < locked_floor - 1e-6
                            {
                                break_lock_hp_reached = true;
                            }
                            te.current_hp = (old_hp - rem).max(hp_floor);
                            real_break_loss = (old_hp - te.current_hp).max(0.0);
                            if was_strictly_alive && te.current_hp <= 0.0 && !te.vm_limbo_pending {
                                break_killed = true;
                            }
                        }
                    }
                    if !self.hp_shared_groups.contains_key(tid) {
                        self.sync_hp_shared_subtargets(tid);
                    }
                }
                if break_lock_hp_reached {
                    let mut lock_ctx = ExecutionContext::new(tid, "");
                    lock_ctx.param_entity_id = Some(tid.to_string());
                    self.dispatch_event("OnLockHPThresholdReached", Some(tid), &mut lock_ctx)?;
                }
                if real_break_loss > 0.0 {
                    self.emit_hp_change(tid, -real_break_loss, Some(attacker_id), "ElementDamage", true)?;
                }
                if break_killed {
                    if self.modifier_engine.has_behavior_flag(tid, "Deathrattle", None) {
                        if let Some(te) = self.get_entity_mut(tid) {
                            te.in_deathrattle_limbo = true;
                        }
                    }
                    if !self.pending_dying_entities.iter().any(|(d, _)| d == tid) {
                        self.pending_dying_entities.push((tid.to_string(), attacker_id.to_string()));
                    }
                }
                if break_limbo_triggered {
                    self.trigger_or_defer_limbo(tid, attacker_id)?;
                }
            }

            // Dispatch OnBeingBreak / OnRedStanceBeingBreak + elemental debuff (skipped on sub-stance bar depletion).
            if !is_sub_stance {
            let mut brk_ev_ctx = ExecutionContext::new(tid, ability_name);
            brk_ev_ctx.param_entity_id = Some(attacker_id.to_string());
            if is_red_stance_break {
                self.dispatch_event("OnRedStanceBeingBreak", Some(tid), &mut brk_ev_ctx)?;
            } else {
                self.dispatch_event("OnBeingBreak", Some(tid), &mut brk_ev_ctx)?;
            }

            // Apply elemental break debuff modifier (matching executor.py:282-350)
            let mod_name_opt = match elem {
                "Physical" => Some("MCommon_Element_Bleed"),
                "Fire" => Some("MCommon_Element_Burn"),
                "Ice" => Some("MCommon_Element_Frozen"),
                "Lightning" | "Thunder" => Some("MCommon_Element_Electric"),
                "Wind" => Some("MCommon_Element_Poison"),
                "Quantum" => Some("MCommon_Element_Entangle"),
                "Imaginary" => Some("MCommon_Element_Confine"),
                _ => None,
            };
            if let Some(mod_name) = mod_name_opt {
                let mut entangle_ok = true;
                if matches!(elem, "Quantum" | "Imaginary") {
                    let ctrl_immune = self.modifier_engine.has_behavior_flag(tid, "Endurance", None)
                        || self.modifier_engine.has_behavior_flag(tid, "EnduranceLogicOnly", None)
                        || self.get_entity(tid).is_some_and(|e| {
                            e.debuff_resist.get("STAT_CTRL").copied().unwrap_or(0.0) >= 1.0 - 1e-6
                        });
                    if ctrl_immune {
                        entangle_ok = false;
                    } else if self.oracle.v2_modifier_oracle_enabled {
                        entangle_ok = self.check_v2_modifier_oracle(attacker_id, tid, mod_name, ability_name);
                    }
                }
                if entangle_ok {
                    let mut dyn_map: FxHashMap<i32, f64> = FxHashMap::default();
                    let mut init_count: Option<i32> = None;
                    let init_life: f64;
                    match elem {
                        "Quantum" => {
                            init_life = 1.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 0.6);
                            dyn_map.insert(dotnet_hash("MDF_BeingHitDamageValue"), 0.0);
                            dyn_map.insert(dotnet_hash("MDF_ActionDelayRatio"), 0.20);
                            dyn_map.insert(560166466, 1.0);
                            dyn_map.insert(808921108, 5.0);
                            dyn_map.insert(dotnet_hash("Max_Count"), 5.0);
                        }
                        "Wind" => {
                            init_life = 2.0;
                            init_count = Some(if tgt_is_boss { 3 } else { 1 });
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 1.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Fire" => {
                            init_life = 2.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 1.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Lightning" | "Thunder" => {
                            init_life = 2.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 2.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Ice" => {
                            init_life = 1.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 1.0);
                        }
                        "Physical" => {
                            init_life = 2.0;
                            dyn_map.insert(dotnet_hash("MDF_DamagePercentage"), 2.0);
                            dyn_map.insert(dotnet_hash("DOT_TriggerRatio"), 1.0);
                        }
                        "Imaginary" => {
                            init_life = 1.0;
                            dyn_map.insert(dotnet_hash("MDF_ActionDelayRatio"), 0.30);
                            dyn_map.insert(-811945046, 0.10);
                        }
                        _ => {
                            init_life = 2.0;
                        }
                    }
                    let brk_mod_ctx = ExecutionContext::new(attacker_id, "");
                    self.add_modifier_with_lifecycle(
                        tid,
                        mod_name,
                        "",
                        Some(init_life),
                        init_count,
                        None,
                        false,
                        None,
                        false,
                        dyn_map,
                        FxHashMap::default(),
                        &brk_mod_ctx,
                    )?;
                }
            }
            }

            // Dispatch OnTriggerBreak on breaker
            let mut tb_ctx = ExecutionContext::new(attacker_id, ability_name);
            tb_ctx.param_entity_id = Some(tid.to_string());
            self.dispatch_event("OnTriggerBreak", Some(attacker_id), &mut tb_ctx)?;

            // Global break listeners fire after break damage + OnTriggerBreak
            // (verified in live HSR 4.8.0: Silver Wolf A2 OnListenBreak Bug2 applies after Ruan Mei break dmg).
            if !is_sub_stance {
                let mut lb_ctx = ExecutionContext::new(tid, ability_name);
                lb_ctx.param_entity_id = Some(tid.to_string());
                lb_ctx.param_entity2_id = Some(attacker_id.to_string());
                self.dispatch_event("OnListenBreak", None, &mut lb_ctx)?;
                self.flush_dirty_apc()?;
            }

            if break_killed {
                break;
            }
            if is_sub_stance {
                if rem_amount > 1e-9 {
                    continue;
                }
                break;
            }
            if !is_red_stance_break {
                did_normal_break_this_hit = true;
            }
            let enter_red = !is_red_stance_break
                && self.get_entity(tid).is_some_and(|e| {
                    e.current_hp > 0.0 && e.max_red_stance > 0.0 && e.red_stance_count > 0
                });
            if enter_red {
                if let Some(te) = self.get_entity_mut(tid) {
                    te.red_stance_active = true;
                    te.current_red_stance = te.max_red_stance;
                }
                let mut ers_ctx = ExecutionContext::new(tid, ability_name);
                ers_ctx.param_entity_id = Some(attacker_id.to_string());
                self.dispatch_event("OnEnterRedStance", Some(tid), &mut ers_ctx)?;
                if overflow > 1e-9 {
                    rem_amount = overflow;
                    continue;
                }
                if rem_amount > 1e-9 {
                    continue;
                }
            }
            break;
        }

        Ok(total_break_dmg)
    }


    pub(crate) fn exec_heal_hp(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        if targets.is_empty() {
            return Ok(());
        }
        let formula_type_opt = map.get("FormulaType").and_then(Value::as_str);
        let formula_type = formula_type_opt.unwrap_or("HealByHealerMaxHP");
        let pct = self.eval_dynamic_value(map.get("HealPercentage"), ctx, 0.0);
        let flat = self.eval_dynamic_value(
            map.get("ModifyValue").or_else(|| map.get("HealValue")),
            ctx,
            0.0,
        );
        let caster_id = ctx.caster_id.clone();
        let snap_healer_max_hp =
            self.calculate_entity_stat(&caster_id, StatType::MaxHpPercent, false, None);
        let snap_healer_def = self.calculate_entity_stat(&caster_id, StatType::Def, false, None);
        let snap_healer_atk =
            self.calculate_entity_stat(&caster_id, StatType::AtkBase, false, None);
        let legacy_prop = map.get("HealProperty").and_then(Value::as_str);

        for tid in targets {
            let cur_hp = match self.get_entity(&tid) {
                Some(e) if e.current_hp > 0.0 => e.current_hp,
                _ => continue,
            };
            if self
                .modifier_engine
                .has_behavior_flag(&tid, "DisableHealHP", None)
            {
                continue;
            }
            let base_heal = if formula_type_opt.is_none() && legacy_prop.is_some() {
                let base_stat = match legacy_prop.unwrap_or("MaxHP") {
                    "Attack" => snap_healer_atk,
                    "Defence" => snap_healer_def,
                    _ => snap_healer_max_hp,
                };
                base_stat * pct + flat
            } else {
                match formula_type {
                    "HealByHealerMaxHP" => snap_healer_max_hp * pct + flat,
                    "HealByTargetMaxHP" => {
                        let tgt_max = self.calculate_entity_stat(
                            &tid,
                            StatType::MaxHpPercent,
                            false,
                            None,
                        );
                        tgt_max * pct + flat
                    }
                    "HealByTargetLostHP" => {
                        let tgt_max = self.calculate_entity_stat(
                            &tid,
                            StatType::MaxHpPercent,
                            false,
                            None,
                        );
                        (tgt_max - cur_hp).max(0.0) * pct + flat
                    }
                    "HealByBaseValue" => flat,
                    "HealByHealerDefence" => snap_healer_def * pct + flat,
                    "HealByHealerAttack" => snap_healer_atk * pct + flat,
                    _ => snap_healer_max_hp * pct + flat,
                }
            };

            let mut heal_data: FxHashMap<String, f64> = FxHashMap::default();
            heal_data.insert("HealRatioAdded".to_string(), 0.0);
            heal_data.insert("BaseHeal".to_string(), base_heal);
            heal_data.insert("HealValue".to_string(), 0.0);
            heal_data.insert("ActualHealValue".to_string(), 0.0);
            heal_data.insert("OverflowHealValue".to_string(), 0.0);

            let mut pre_deal_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            pre_deal_ctx.current_skill_type = ctx.current_skill_type.clone();
            pre_deal_ctx.current_attack_type = ctx.current_attack_type.clone();
            pre_deal_ctx.param_entity_id = Some(tid.clone());
            pre_deal_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnBeforeDealHeal", Some(&caster_id), &mut pre_deal_ctx)?;
            let heal_data = pre_deal_ctx.heal_data.unwrap_or_default();

            let mut pre_recv_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            pre_recv_ctx.current_skill_type = ctx.current_skill_type.clone();
            pre_recv_ctx.current_attack_type = ctx.current_attack_type.clone();
            pre_recv_ctx.param_entity_id = Some(caster_id.clone());
            pre_recv_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnBeforeBeingHeal", Some(&tid), &mut pre_recv_ctx)?;
            let mut heal_data = pre_recv_ctx.heal_data.unwrap_or_default();

            let final_heal = if formula_type == "HealByBaseValue" {
                base_heal.max(0.0)
            } else {
                let cur_ohb =
                    self.calculate_entity_stat(&caster_id, StatType::OutgoingHealing, false, None);
                let heal_ratio_added = heal_data.get("HealRatioAdded").copied().unwrap_or(0.0);
                (base_heal * (1.0 + cur_ohb + heal_ratio_added)).max(0.0)
            };

            let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
            let mut actual_heal = 0.0;
            if let Some(e) = self.get_entity_mut(&tid) {
                let before_hp = e.current_hp;
                let neg_cleared = e.negative_hp.min(final_heal);
                e.negative_hp -= neg_cleared;
                let rem_heal = (final_heal - neg_cleared).max(0.0);
                e.current_hp += rem_heal;
                e.clamp_hp(max_hp);
                actual_heal = neg_cleared + (e.current_hp - before_hp).max(0.0);
            }
            let overflow = (final_heal - actual_heal).max(0.0);
            heal_data.insert("HealValue".to_string(), final_heal);
            heal_data.insert("ActualHealValue".to_string(), actual_heal);
            heal_data.insert("OverflowHealValue".to_string(), overflow);
            if self.diag.trace_enabled {
                self.diag.delay_diag.push((
                    self.current_av,
                    format!("{}->{}", caster_id, tid),
                    final_heal,
                    actual_heal,
                    "heal".to_string(),
                    ctx.ability_name.clone(),
                    vec![format!("hp={:.1}", self.get_entity(&tid).map(|e| e.current_hp).unwrap_or(0.0))],
                ));
            }

            if actual_heal > 0.0 {
                self.sync_hp_shared_subtargets(&tid);
                self.emit_hp_change(&tid, actual_heal, None, "", false)?;
            }

            let mut post_deal_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            post_deal_ctx.current_skill_type = ctx.current_skill_type.clone();
            post_deal_ctx.current_attack_type = ctx.current_attack_type.clone();
            post_deal_ctx.param_entity_id = Some(tid.clone());
            post_deal_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnAfterDealHeal", Some(&caster_id), &mut post_deal_ctx)?;
            let heal_data = post_deal_ctx.heal_data.unwrap_or_default();

            let mut post_recv_ctx = ExecutionContext::new(&caster_id, &ctx.ability_name);
            post_recv_ctx.current_skill_type = ctx.current_skill_type.clone();
            post_recv_ctx.current_attack_type = ctx.current_attack_type.clone();
            post_recv_ctx.param_entity_id = Some(caster_id.clone());
            post_recv_ctx.heal_data = Some(heal_data);
            self.dispatch_event("OnAfterBeingHeal", Some(&tid), &mut post_recv_ctx)?;
        }
        Ok(())
    }

    pub fn resolve_enemy_sp_hit_base(&self, attacker_id: &str, ability_name: &str) -> f64 {
        if self.current_enemy_sp_hit_base > 0.0 {
            return self.current_enemy_sp_hit_base;
        }
        if !ability_name.is_empty() {
            if let Some(skills) = self.enemy_skill_sp_hit_bases.get(attacker_id) {
                for (sk_key, sp_base) in skills {
                    if !sk_key.is_empty()
                        && (ability_name.contains(&format!("_{}_", sk_key))
                            || ability_name.ends_with(&format!("_{}", sk_key)))
                    {
                        return *sp_base;
                    }
                }
            }
        }
        0.0
    }

    /// Dispatch `OnHPChange` and `OnListenHPChange` (1-to-1 with `runtime.py::on_hp_lost`/`on_heal_applied`).
    pub fn emit_hp_change(
        &mut self,
        target_id: &str,
        delta: f64,
        attacker_id: Option<&str>,
        attack_type: &str,
        by_damage: bool,
    ) -> Result<(), String> {
        self.emit_hp_change_ex(target_id, delta, attacker_id, attack_type, by_damage, None)
    }

    pub fn emit_hp_change_ex(
        &mut self,
        target_id: &str,
        delta: f64,
        attacker_id: Option<&str>,
        attack_type: &str,
        by_damage: bool,
        source_modifier_uid: Option<u64>,
    ) -> Result<(), String> {
        if delta == 0.0 {
            return Ok(());
        }
        let mut hp_ctx = ExecutionContext::new(target_id.to_string(), "");
        hp_ctx.change_value = delta;
        hp_ctx.callback_modifier_uid = source_modifier_uid;
        if by_damage {
            if let Some(aid) = attacker_id.filter(|s| !s.is_empty()) {
                let mut dmeta = FxHashMap::default();
                dmeta.insert("AttackerID".to_string(), aid.to_string());
                hp_ctx.damage_meta = Some(dmeta);
            }
            hp_ctx.param_entity_id = attacker_id.map(str::to_string);
            hp_ctx.current_attack_type = attack_type.to_string();
            hp_ctx.param_flags.push("IsHPChangeByDamage".to_string());
        }
        self.dispatch_event("OnHPChange", Some(target_id), &mut hp_ctx)?;

        let mut listen_ctx = ExecutionContext::new(target_id.to_string(), "");
        listen_ctx.param_entity_id = Some(target_id.to_string());
        listen_ctx.change_value = delta;
        if by_damage {
            listen_ctx.current_attack_type = attack_type.to_string();
            listen_ctx.param_flags.push("IsHPChangeByDamage".to_string());
        }
        self.dispatch_event("OnListenHPChange", None, &mut listen_ctx)?;
        Ok(())
    }


    pub fn can_consume_sp_with_boost(&self, actor_id: &str, cost: i32) -> bool {
        if cost <= 0 {
            return true;
        }
        let extra = self.entity_boost_points.get(actor_id).copied().unwrap_or(0.0).max(0.0) as i32;
        (self.sp.current_sp + extra) >= cost
    }

    pub fn consume_sp_with_boost(&mut self, actor_id: &str, amount: i32, reason: &str) -> bool {
        if amount <= 0 {
            return true;
        }
        let mut need = amount;
        let mut used_extra = 0i32;
        if let Some(&avail_raw) = self.entity_boost_points.get(actor_id) {
            let avail_extra = avail_raw.max(0.0) as i32;
            used_extra = need.min(avail_extra);
            if used_extra > 0 {
                self.entity_boost_points
                    .insert(actor_id.to_string(), (avail_extra - used_extra).max(0) as f64);
                need -= used_extra;
            }
        }
        let ok = if need > 0 {
            self.sp.consume(need, actor_id, reason, self.current_av)
        } else {
            true
        };
        if used_extra > 0 {
            let _ = self.check_property_changes(Some(actor_id));
        }
        if ok && !self.active_bp_features.is_empty() && !actor_id.is_empty() {
            let is_valid_actor = self
                .get_entity(actor_id)
                .is_some_and(|e| !e.is_enemy && e.current_hp > 0.0);
            if is_valid_actor {
                let feats: Vec<(String, String, String)> = self
                    .active_bp_features
                    .iter()
                    .map(|(m, (o, a))| (m.clone(), o.clone(), a.clone()))
                    .collect();
                for (mod_name, owner_id, ab_name) in feats {
                    let owner_alive = self
                        .get_entity(&owner_id)
                        .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                    if !owner_alive {
                        continue;
                    }
                    let mut add_ctx = ExecutionContext::new(owner_id, ab_name);
                    add_ctx.ability_target_ids = vec![actor_id.to_string()];
                    let _ = self.add_modifier_with_lifecycle(
                        actor_id,
                        &mod_name,
                        &mod_name,
                        None,
                        None,
                        None,
                        false,
                        None,
                        false,
                        FxHashMap::default(),
                        FxHashMap::default(),
                        &add_ctx,
                    );
                }
            }
        }
        ok
    }


    pub(crate) fn exec_arm_set_bp_feature(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let mod_name = {
            let s = str_val(
                map.get("SpecialBpFeature")
                    .and_then(Value::as_object)
                    .and_then(|o| o.get("ModifierName")),
            );
            if s.is_empty() {
                str_val(map.get("ModifierName"))
            } else {
                s
            }
        };
        if !mod_name.is_empty() {
            let feature_owner = ctx
                .modifier_owner_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(ctx.caster_id.as_str())
                .to_string();
            if !feature_owner.is_empty() {
                self.active_bp_features
                    .insert(mod_name.clone(), (feature_owner.clone(), ctx.ability_name.clone()));
            }
            let targets: Vec<String> = if let Some(tt_spec) = map.get("TargetType") {
                resolve_target_type(self, Some(tt_spec), ctx)
            } else if feature_owner.is_empty() {
                Vec::new()
            } else {
                vec![feature_owner]
            };
            for tid in targets {
                let mut add_ctx = ctx.clone();
                add_ctx.ability_target_ids = vec![tid.clone()];
                let _ = self.add_modifier_with_lifecycle(
                    &tid,
                    &mod_name,
                    &mod_name,
                    None,
                    None,
                    None,
                    false,
                    None,
                    false,
                    FxHashMap::default(),
                    FxHashMap::default(),
                    &add_ctx,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_modify_damage_data(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        // Legacy Property/DamageProperty + Value schema (synthetic tests)
        if let Some(field) = map
            .get("Property")
            .or_else(|| map.get("DamageProperty"))
            .and_then(Value::as_str)
        {
            let val = self.eval_dynamic_value(map.get("Value"), ctx, 0.0);
            let op = map.get("ModifyType").and_then(Value::as_str).unwrap_or("Add");
            if let Some(dd) = ctx.damage_data.as_mut() {
                let cur = dd.get(field).copied().unwrap_or(0.0);
                let nxt = match op {
                    "Set" | "Replace" => val,
                    "Multiply" => cur * val,
                    _ => cur + val,
                };
                dd.insert(field.to_string(), nxt);
            }
        } else if ctx.damage_data.is_some() {
            // Official ConfigAbility top-level key schema (1-to-1 with modifier_ops.py)
            let mut updates: Vec<(String, f64, bool)> = Vec::new();
            for (k, v) in map {
                if matches!(k.as_str(), "$type" | "TargetType") {
                    continue;
                }
                if !matches!(v, Value::Number(_) | Value::Bool(_) | Value::Object(_)) {
                    continue;
                }
                let val = self.eval_dynamic_value(Some(v), ctx, 0.0);
                let is_set = matches!(
                    k.as_str(),
                    "AttackData_ConstFinalDamage"
                        | "AttackData_ElationPointNum"
                        | "AttackData_EnableElationPointMultiplier"
                        | "Attacker_FixedCriticalChance"
                        | "AttackData_ForceCritical"
                );
                updates.push((k.clone(), val, is_set));
            }
            if let Some(dd) = ctx.damage_data.as_mut() {
                for (k, val, is_set) in updates {
                    if is_set {
                        dd.insert(k, val);
                    } else {
                        *dd.entry(k).or_insert(0.0) += val;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_modify_sp(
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
        let mfunc = map
            .get("ModifyFunction")
            .and_then(Value::as_str)
            .unwrap_or("Add");
        let val = self.eval_dynamic_value(
            if map.contains_key("ModifyValue") {
                map.get("ModifyValue")
            } else {
                map.get("Value")
            },
            ctx,
            0.0,
        );
        let ignore_block = map
            .get("IgnoreBlock")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            let ep_tid = match self.get_entity(&tid) {
                Some(e) if e.is_memosprite && e.max_energy <= 0.0 => {
                    match e.master_name.clone() {
                        Some(mn) => mn,
                        None => continue,
                    }
                }
                Some(_) => tid.clone(),
                None => continue,
            };
            let (uses_special, is_blocked) = self
                .get_entity(&ep_tid)
                .map(|e| (e.uses_special_sp, e.blocked_command_types.contains("ModifySP")))
                .unwrap_or((false, false));
            if !ignore_block
                && (is_blocked
                    || (uses_special && !(mfunc == "Set" && ep_tid == ctx.caster_id)))
            {
                continue;
            }
            if let Some(e) = self.get_entity_mut(&ep_tid) {
                let max_ep = e.max_energy;
                match mfunc {
                    "Set" => {
                        e.energy = if max_ep > 0.0 {
                            val.clamp(0.0, max_ep)
                        } else {
                            val.max(0.0)
                        };
                    }
                    "Sub" | "Minus" => {
                        e.energy = (e.energy - val).max(0.0);
                    }
                    _ => {
                        e.energy = if max_ep > 0.0 {
                            (e.energy + val).clamp(0.0, max_ep)
                        } else {
                            (e.energy + val).max(0.0)
                        };
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_modify_sp_new(
        &mut self,
        t: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let sp_base = self.active_skill_sp_base.unwrap_or(0.0);
        let is_special = t == "RPG.GameCore.ModifySpecialSP";
        let ignore_block = map
            .get("IgnoreBlock")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || is_special;
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            let ep_tid = match self.get_entity(&tid) {
                Some(e) if e.is_memosprite && e.max_energy <= 0.0 => {
                    match e.master_name.clone() {
                        Some(mn) => mn,
                        None => continue,
                    }
                }
                Some(_) => tid.clone(),
                None => continue,
            };
            let (uses_special, is_blocked) = self
                .get_entity(&ep_tid)
                .map(|e| (e.uses_special_sp, e.blocked_command_types.contains("ModifySP")))
                .unwrap_or((false, false));
            if !ignore_block && (is_blocked || uses_special) {
                continue;
            }
            let err = self.calculate_entity_stat(&ep_tid, StatType::Err, false, None);
            let max_ep = self
                .get_entity(&ep_tid)
                .map(|e| e.max_energy)
                .unwrap_or(0.0);
            if let Some(sv) = map.get("SetValue") {
                let cur_e = self.get_entity(&ep_tid).map(|e| e.energy).unwrap_or(0.0);
                let v = self.eval_dynamic_value(Some(sv), ctx, cur_e);
                if let Some(e) = self.get_entity_mut(&ep_tid) {
                    e.energy = if max_ep > 0.0 {
                        v.clamp(0.0, max_ep)
                    } else {
                        v.max(0.0)
                    };
                }
                self.check_property_changes(Some(&ep_tid))?;
                continue;
            }
            if let Some(sr) = map.get("SetMaxSPRatio") {
                let r = self.eval_dynamic_value(Some(sr), ctx, 0.0);
                if max_ep > 0.0 {
                    if let Some(e) = self.get_entity_mut(&ep_tid) {
                        e.energy = (max_ep * r).clamp(0.0, max_ep);
                    }
                    self.check_property_changes(Some(&ep_tid))?;
                }
                continue;
            }
            let mut total_gain = 0.0;
            if let Some(v) = map.get("AddValue") {
                total_gain += self.eval_dynamic_value(Some(v), ctx, 0.0) * err;
            }
            if let Some(v) = map.get("AddMaxSPRatio") {
                total_gain += max_ep * self.eval_dynamic_value(Some(v), ctx, 0.0) * err;
            }
            if let Some(v) = map.get("AddRatio") {
                self.skill_sp_ratio_granted = true;
                self.skill_sp_explicit_modify_granted = true;
                total_gain += sp_base * self.eval_dynamic_value(Some(v), ctx, 0.0) * err;
            }
            if let Some(v) = map.get("FixedAddValue") {
                total_gain += self.eval_dynamic_value(Some(v), ctx, 0.0);
            }
            if let Some(v) = map.get("FixedAddMaxSPRatio") {
                total_gain += max_ep * self.eval_dynamic_value(Some(v), ctx, 0.0);
            }
            if let Some(v) = map.get("FixedAddRatio") {
                self.skill_sp_ratio_granted = true;
                self.skill_sp_explicit_modify_granted = true;
                total_gain += sp_base * self.eval_dynamic_value(Some(v), ctx, 0.0);
            }
            if total_gain != 0.0 {
                let mut actual_gain = 0.0;
                if let Some(e) = self.get_entity_mut(&ep_tid) {
                    let prev = e.energy;
                    e.energy = if max_ep > 0.0 {
                        (e.energy + total_gain).clamp(0.0, max_ep)
                    } else {
                        (e.energy + total_gain).max(0.0)
                    };
                    actual_gain = e.energy - prev;
                }
                self.notify_clamped_property_change(
                    &ep_tid,
                    if is_special { "CurrentSpecialSP" } else { "CurrentSP" },
                    total_gain,
                )?;
                if self
                    .modifier_engine
                    .has_event_listeners("OnSPChange", Some(&ep_tid))
                {
                    let mut sp_ctx =
                        ExecutionContext::new(ctx.caster_id.clone(), ctx.ability_name.clone());
                    sp_ctx.param_entity_id = Some(ep_tid.clone());
                    sp_ctx.change_value = actual_gain;
                    sp_ctx.change_value2 = total_gain;
                    sp_ctx.change_raw_delta = total_gain;
                    sp_ctx.change_clamped_add = (total_gain - actual_gain).max(0.0);
                    if let Some(tag_obj) = map.get("Tag").and_then(Value::as_object) {
                        let ei = tag_obj.get("EnumIndex").and_then(Value::as_i64).unwrap_or(0) as i32;
                        let ev = tag_obj.get("Value").and_then(Value::as_i64).unwrap_or(0) as i32;
                        sp_ctx.sp_change_tags.push((ei, ev));
                    }
                    self.dispatch_event("OnSPChange", Some(&ep_tid), &mut sp_ctx)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_set_hp(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let change_reason = str_val(map.get("ChangeReason"));
        if map.contains_key("ModifyRatio") {
            let ratio = self.eval_dynamic_value(map.get("ModifyRatio"), ctx, -1.0);
            if ratio >= 0.0 {
                for tid in targets {
                    let eligible = self.get_entity(&tid).is_some_and(|e| {
                        if e.is_infinite_hp && change_reason == "DirtyHPDamage" {
                            return false;
                        }
                        e.current_hp > 0.0
                            || e.vm_limbo_pending
                            || e.in_deathrattle_limbo
                            || e.in_servant_init
                    });
                    if !eligible {
                        continue;
                    }
                    let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
                    let mut delta = 0.0;
                    if let Some(e) = self.get_entity_mut(&tid) {
                        let eff_max = if max_hp > 0.0 { max_hp } else { e.base_max_hp };
                        let old_hp = e.current_hp;
                        e.current_hp = (eff_max * ratio).clamp(0.0, eff_max);
                        e.hp_explicitly_set = true;
                        if e.current_hp > 0.0 {
                            e.vm_limbo_pending = false;
                            e.vm_phase_change_pending = false;
                        }
                        delta = e.current_hp - old_hp;
                    }
                    if delta.abs() > 1e-6 {
                        self.sync_hp_shared_subtargets(&tid);
                        let mut hp_ctx = ExecutionContext::new(tid.clone(), "");
                        hp_ctx.param_entity_id = Some(ctx.caster_id.clone());
                        hp_ctx.change_value = delta;
                        hp_ctx.change_reason = change_reason.clone();
                        self.dispatch_event("OnHPChange", Some(&tid), &mut hp_ctx)?;
                        let mut l_ctx = ExecutionContext::new(tid.clone(), "");
                        l_ctx.param_entity_id = Some(tid.clone());
                        l_ctx.change_value = delta;
                        self.dispatch_event("OnListenHPChange", None, &mut l_ctx)?;
                    }
                }
            }
        } else {
            let val = self.eval_dynamic_value(
                map.get("ModifyValue").or_else(|| map.get("Value")),
                ctx,
                -1.0,
            );
            if val >= 0.0 {
                for tid in targets {
                    let eligible = self.get_entity(&tid).is_some_and(|e| {
                        if e.is_infinite_hp && change_reason == "DirtyHPDamage" {
                            return false;
                        }
                        e.current_hp > 0.0 || e.in_servant_init
                    });
                    if !eligible {
                        continue;
                    }
                    let max_hp = self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
                    let mut delta = 0.0;
                    if let Some(e) = self.get_entity_mut(&tid) {
                        let eff_max = if max_hp > 0.0 { max_hp } else { e.base_max_hp.max(val) };
                        let old_hp = e.current_hp;
                        e.current_hp = val.clamp(0.0, eff_max);
                        e.hp_explicitly_set = true;
                        delta = e.current_hp - old_hp;
                    }
                    if delta.abs() > 1e-6 {
                        self.sync_hp_shared_subtargets(&tid);
                        let mut hp_ctx = ExecutionContext::new(tid.clone(), "");
                        hp_ctx.param_entity_id = Some(ctx.caster_id.clone());
                        hp_ctx.change_value = delta;
                        hp_ctx.change_reason = change_reason.clone();
                        self.dispatch_event("OnHPChange", Some(&tid), &mut hp_ctx)?;
                        let mut l_ctx = ExecutionContext::new(tid.clone(), "");
                        l_ctx.param_entity_id = Some(tid.clone());
                        l_ctx.change_value = delta;
                        self.dispatch_event("OnListenHPChange", None, &mut l_ctx)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_lose_hp(
        &mut self,
        t: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let can_kill = map.get("CanKill").and_then(Value::as_bool).unwrap_or(false);
        let consume_shield = map
            .get("ConsumeShield")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ratio_type = map
            .get("RatioType")
            .and_then(Value::as_str)
            .unwrap_or("CurrentHP");
        let has_dmg_val = map.contains_key("DamageValue") && !map.contains_key("Ratio");
        let has_ratio = map.contains_key("Ratio") || t == "RPG.GameCore.LoseHPByRatio";
        let ratio_or_val = self.eval_dynamic_value(
            if has_dmg_val {
                map.get("DamageValue")
            } else {
                map.get("Ratio")
                    .or_else(|| map.get("LoseHPValue"))
                    .or_else(|| map.get("Value"))
            },
            ctx,
            0.0,
        );
        let explicit_floor = map
            .get("Floor")
            .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0));
        let dyn_set = str_val(map.get("DynamicFloatSet"));
        for tid in targets {
            let max_hp =
                self.calculate_entity_stat(&tid, StatType::MaxHpPercent, false, None);
            let Some((cur_hp, is_enemy, is_inf, neg_enabled)) = self
                .get_entity(&tid)
                .map(|e| {
                    (
                        e.current_hp,
                        e.is_enemy,
                        e.is_infinite_hp,
                        e.negative_hp_enabled,
                    )
                })
            else {
                continue;
            };
            if is_inf || cur_hp <= 0.0 {
                continue;
            }
            let raw_loss = if has_dmg_val || !has_ratio {
                ratio_or_val
            } else {
                let base = if ratio_type == "CurrentHP" {
                    cur_hp
                } else {
                    max_hp
                };
                base * ratio_or_val.min(1.0)
            };
            if raw_loss <= 0.0 {
                continue;
            }
            let _ = can_kill;
            let eff_floor = if let Some(fl) = explicit_floor {
                fl
            } else if is_enemy {
                0.0
            } else if neg_enabled {
                1.0
            } else if has_ratio
                && !has_dmg_val
                && ratio_type == "CurrentHP"
                && ratio_or_val >= 1.0 - 1e-6
            {
                0.0
            } else {
                1.0
            };
            let mut rem = raw_loss;
            let mut actual_loss = 0.0;
            let mut lock_hp_reached = false;
            let mut should_fire_mortal = false;
            let phase_floor = if self.hp_shared_no_sub_die.contains(&tid) {
                eff_floor.max(0.001)
            } else {
                eff_floor
            };
            let mut limbo_triggered = false;
            if consume_shield && rem > 0.0 {
                if is_enemy {
                    rem = self.intercept_single_block_damage(&tid, rem, false)?.0;
                }
                if rem > 0.0 {
                    rem = self.intercept_team_block_damage(&tid, rem)?;
                }
                if rem > 0.0 {
                    rem = self.absorb_entity_shield(&tid, rem, false)?.1;
                }
            }
            if let Some(e) = self.get_entity_mut(&tid) {
                let locked_floor = e.min_locked_hp_floor();
                let hp_floor = phase_floor.max(locked_floor);
                if hp_floor <= 0.0
                    && e.is_enemy
                    && !e.is_infinite_hp
                    && rem > 0.0
                    && e.current_hp > 0.0
                    && e.current_hp - rem <= 0.0
                {
                    should_fire_mortal = true;
                }
            }
            if should_fire_mortal {
                let mut mortal_ctx = ExecutionContext::new(&tid, "");
                mortal_ctx.param_entity_id = Some(ctx.caster_id.clone());
                mortal_ctx.change_value = rem;
                self.dispatch_event("OnBeforeMortallyWonded", Some(&tid), &mut mortal_ctx)?;
            }
            if let Some(e) = self.get_entity_mut(&tid) {
                let locked_floor = e.min_locked_hp_floor();
                let before_hp = e.current_hp;
                if locked_floor > 0.0
                    && before_hp >= locked_floor - 1e-6
                    && before_hp - rem < locked_floor
                {
                    lock_hp_reached = true;
                }
                let hp_floor = phase_floor.max(locked_floor);
                if hp_floor <= 0.0
                    && e.is_enemy
                    && !e.is_infinite_hp
                    && rem > 0.0
                    && before_hp > 0.0
                    && before_hp - rem <= 0.0
                    && e.monster_phase.max(1) < e.max_phase.max(1)
                {
                    e.vm_limbo_pending = true;
                    limbo_triggered = true;
                }
                actual_loss = (e.current_hp - hp_floor).min(rem).max(0.0);
                if actual_loss > 0.0 {
                    e.current_hp -= actual_loss;
                }
            }
            if lock_hp_reached {
                let mut lock_ctx = ExecutionContext::new(&tid, "");
                lock_ctx.param_entity_id = Some(tid.clone());
                self.dispatch_event("OnLockHPThresholdReached", Some(&tid), &mut lock_ctx)?;
            }
            if actual_loss > 0.0 {
                if self.diag.trace_enabled && is_enemy && actual_loss > 1000.0 {
                    self.diag.delay_diag.push((
                        self.current_av,
                        tid.clone(),
                        raw_loss,
                        actual_loss,
                        format!("lose_hp(ab={},src={},amt={actual_loss:.1})", ctx.ability_name, ctx.caster_id),
                        self.current_turn_entity.clone().unwrap_or_default(),
                        Vec::new(),
                    ));
                }
                if !dyn_set.is_empty() && max_hp > 0.0 {
                    self.entity_dynamics.insert(
                        (ctx.caster_id.clone(), dotnet_hash(&dyn_set)),
                        actual_loss / max_hp,
                    );
                }
                self.sync_hp_shared_subtargets(&tid);
                self.emit_hp_change_ex(&tid, -actual_loss, None, "", false, ctx.modifier_uid)?;
                let became_dead = is_enemy
                    && !is_inf
                    && self
                        .get_entity(&tid)
                        .is_some_and(|e| e.current_hp <= 0.0 && !e.vm_limbo_pending);
                if became_dead {
                    if self.modifier_engine.has_behavior_flag(&tid, "Deathrattle", None) {
                        if let Some(te) = self.get_entity_mut(&tid) {
                            te.in_deathrattle_limbo = true;
                        }
                    }
                    let eff_killer = if ctx.caster_id == "__LEVEL__" || ctx.caster_id == tid {
                        ctx.param_entity_id
                            .clone()
                            .unwrap_or_else(|| ctx.caster_id.clone())
                    } else {
                        ctx.caster_id.clone()
                    };
                    if !self.pending_dying_entities.iter().any(|(d, _)| d == &tid) {
                        self.pending_dying_entities.push((tid.clone(), eff_killer));
                    }
                }
            }
            if limbo_triggered {
                let eff_killer = if ctx.caster_id == "__LEVEL__" || ctx.caster_id == tid {
                    ctx.param_entity_id
                        .clone()
                        .unwrap_or_else(|| ctx.caster_id.clone())
                } else {
                    ctx.caster_id.clone()
                };
                self.trigger_or_defer_limbo(&tid, &eff_killer)?;
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_reinit_property(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let mut targets = resolve_target_type(self, map.get("TargetType"), ctx);
        if targets.is_empty() {
            targets.push(
                ctx.modifier_owner_id
                    .clone()
                    .unwrap_or_else(|| ctx.caster_id.clone()),
            );
        }
        let prop = map.get("Property").and_then(Value::as_str).unwrap_or("");
        let val = self.eval_dynamic_value(map.get("InitValue"), ctx, 0.0);
        let has_min = map.contains_key("MinValue");
        let has_max = map.contains_key("MaxValue");
        let min_v = if has_min {
            Some(self.eval_dynamic_value(map.get("MinValue"), ctx, 0.0))
        } else {
            None
        };
        let max_v = if has_max {
            Some(self.eval_dynamic_value(map.get("MaxValue"), ctx, 0.0))
        } else {
            None
        };
        for tid in targets {
            if !prop.is_empty() && (has_min || has_max) {
                let is_zero = min_v.is_some_and(|v| v.abs() < 1e-12)
                    && max_v.is_some_and(|v| v.abs() < 1e-12);
                self.modifier_engine
                    .set_reinit_zero_prop(&tid, prop, is_zero);
            }
            if prop == "BaseHP" && val > 0.0 {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.base_max_hp = val;
                    e.base_white_hp = val;
                    if e.current_hp > val {
                        e.current_hp = val;
                    }
                }
                self.sync_views_fast();
            } else if prop == "BaseSpeed" && val > 0.0 {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.base_speed = val;
                    e.base_white_speed = val;
                    e.initial_override_base_speed = val;
                }
                self.sync_views_fast();
            } else if prop == "ElationEchoPoint" && has_max {
                let mv = max_v.unwrap_or(0.0).max(0.0);
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.elation_echo_point_max = Some(mv);
                }
            }
        }
        if !prop.is_empty() && (has_min || has_max) {
            self.sync_views_fast();
        }
        Ok(())
    }

    pub(crate) fn exec_arm_force_kill(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let mute_death = map
            .get("MuteAllTriggerDeath")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mute_hp_change = map
            .get("MuteHpChange")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for tid in targets {
            let Some((
                is_enemy,
                is_memosprite,
                is_battle_event,
                is_countdown,
                master_name,
                prev_hp,
                in_limbo_now,
                pending_dr_now,
            )) = self.get_entity(&tid).map(|e| {
                (
                    e.is_enemy,
                    e.is_memosprite,
                    e.is_battle_event,
                    e.is_countdown,
                    e.master_name.clone(),
                    e.current_hp,
                    e.in_deathrattle_limbo,
                    e.pending_deathrattle_actions,
                )
            })
            else {
                continue;
            };
            if is_enemy
                && in_limbo_now
                && pending_dr_now > 0
                && self.modifier_engine.has_behavior_flag(&tid, "Deathrattle", None)
            {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.die_immediately_after_deathrattle = true;
                }
                continue;
            }
            if is_enemy
                && !in_limbo_now
                && prev_hp > 0.0
                && !mute_death
                && self.modifier_engine.has_behavior_flag(&tid, "Deathrattle", None)
            {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.current_hp = 0.0;
                    e.in_deathrattle_limbo = true;
                }
                if !self.pending_dying_entities.iter().any(|(d, _)| d == &tid) {
                    self.pending_dying_entities
                        .push((tid.clone(), ctx.caster_id.clone()));
                }
                continue;
            }
            if is_memosprite {
                let mut dr_ctx = ExecutionContext::new(&tid, "");
                dr_ctx.param_entity_id = Some(tid.clone());
                self.dispatch_event("OnDeathrattle", Some(&tid), &mut dr_ctx)?;
                if let Some(mname) = master_name.as_deref() {
                    let mut tdr_ctx = ExecutionContext::new(mname, "");
                    tdr_ctx.param_entity_id = Some(tid.clone());
                    self.dispatch_event("OnTriggerDeathrattle", Some(mname), &mut tdr_ctx)?;
                }
                if !mute_death {
                    let mut has_enemy_td =
                        self.has_enemy_cast_trigger_death_modifier(&tid);
                    if !has_enemy_td {
                        if let Some(mname) = master_name.as_deref() {
                            has_enemy_td =
                                self.has_enemy_cast_trigger_death_modifier(mname);
                        }
                    }
                    if has_enemy_td {
                        let mut td_ctx = ExecutionContext::new(&tid, "");
                        td_ctx.param_entity_id = Some(tid.clone());
                        self.dispatch_event("OnTriggerDeath", Some(&tid), &mut td_ctx)?;
                    }
                }
            }
            if !mute_death && (prev_hp > 0.0 || is_memosprite) {
                let mut obd_ctx = ExecutionContext::new(&tid, "");
                obd_ctx.param_entity_id = Some(ctx.caster_id.clone());
                self.dispatch_event("OnBeforeDying", Some(&tid), &mut obd_ctx)?;
            }
            let (was_limbo, was_deferred_die, deferred_killer) = if let Some(e) = self.get_entity_mut(&tid) {
                let wl = e.in_deathrattle_limbo;
                let wd = e.deferred_listen_die;
                let dk = std::mem::take(&mut e.deferred_listen_die_killer);
                e.current_hp = 0.0;
                e.in_deathrattle_limbo = false;
                e.deferred_listen_die = false;
                e.die_immediately_after_deathrattle = false;
                e.pending_deathrattle_actions = 0;
                e.locked_hp_thresholds.clear();
                (wl, wd, dk)
            } else {
                (false, false, String::new())
            };
            if !mute_hp_change && !is_enemy && prev_hp > 0.0 {
                self.emit_hp_change(&tid, -prev_hp, None, "ForceKill", false)?;
            }
            self.ready_queue.retain(|n| n != &tid);
            self.natural_due_names.remove(&tid);
            if is_battle_event || is_countdown {
                if let Some(be_list) = self.named_targets_map.get_mut("BattleEventEntityList") {
                    be_list.retain(|n| n != &tid);
                }
            }
            if is_enemy && !mute_death && (prev_hp > 0.0 || was_deferred_die || was_limbo) {
                let eff_killer = if !deferred_killer.is_empty() {
                    deferred_killer
                } else {
                    ctx.caster_id.clone()
                };
                self.dispatch_listen_die_once(&tid, &eff_killer)?;
            }
            if is_enemy {
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.removed_from_battle = true;
                }
            }
            self.destroy_all_modifiers_with_lifecycle(&tid)?;
            if is_battle_event || is_countdown || is_memosprite {
                if self.current_turn_entity.as_deref() == Some(tid.as_str()) {
                    self.current_turn_entity = None;
                }
            }
            if !is_enemy && !mute_death && (prev_hp > 0.0 || is_memosprite) {
                let mut die_ctx = ExecutionContext::new(&tid, "");
                die_ctx.param_entity_id = Some(tid.clone());
                self.dispatch_event("OnListenCharacterDie", None, &mut die_ctx)?;
            }
            if is_battle_event || is_countdown {
                self.entities.retain(|e| e.name != tid);
                self.mark_entities_dirty();
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_trigger_break(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let atk_id = ctx.caster_id.clone();
        let atk_elem = self
            .get_entity(&atk_id)
            .map(|e| e.element.clone())
            .filter(|s| !s.is_empty());
        for tid in targets {
            let Some((alive, is_broken, max_t, cur_t, first_weak)) = self
                .get_entity(&tid)
                .map(|e| {
                    (
                        e.current_hp > 0.0 || e.is_infinite_hp,
                        e.is_broken,
                        e.max_toughness,
                        e.current_toughness,
                        e.weaknesses.first().cloned(),
                    )
                })
            else {
                continue;
            };
            if !alive || is_broken || max_t <= 0.0 || cur_t <= 0.0 {
                continue;
            }
            let el = first_weak
                .or_else(|| atk_elem.clone())
                .unwrap_or_else(|| "Fire".to_string());
            self.apply_toughness_reduction(
                &atk_id,
                &tid,
                &el,
                cur_t,
                &ctx.ability_name,
                None,
            )?;
        }
        Ok(())
    }

    pub(crate) fn exec_arm_set_stance_count(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let mut targets = if map.get("TargetType").is_some() {
            resolve_target_type(self, map.get("TargetType"), ctx)
        } else {
            Vec::new()
        };
        if targets.is_empty() {
            let fb = ctx
                .modifier_owner_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&ctx.caster_id)
                .to_string();
            if !fb.is_empty() {
                targets.push(fb);
            }
        }
        let cnt_spec = map
            .get("StanceCount")
            .or_else(|| map.get("Count"))
            .or_else(|| map.get("Value"));
        let explicit_cnt = cnt_spec
            .map(|v| (self.eval_dynamic_num(v, ctx, 1.0).round() as i32).max(0));
        for tid in targets {
            if tid.is_empty() || tid == "__LEVEL__" {
                continue;
            }
            if let Some(e) = self.get_entity_mut(&tid) {
                if let Some(cnt) = explicit_cnt {
                    e.current_stance_count = cnt;
                    if cnt > 0 {
                        e.max_stance_count = e.max_stance_count.max(1).max(cnt);
                    }
                } else {
                    e.current_stance_count = e.max_stance_count.max(1);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_trigger_stance_count_down(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        // 1-to-1 with Python stage_ops.py::_op_trigger_stance_count_down + enemy_port.py::break_entity_toughness_and_deduct_hp
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        for tid in targets {
            let Some((cur_hp, max_t, tgt_lvl, q_res)) = self.get_entity(&tid).map(|e| {
                (
                    e.current_hp,
                    e.max_toughness,
                    e.level.max(1),
                    e.damage_res.get("Quantum").copied().unwrap_or(0.0),
                )
            }) else {
                continue;
            };
            if cur_hp <= 0.0 {
                continue;
            }
            let (break_dmg, b_base, b_def_shred, b_vuln) = if max_t > 0.0 {
                let base_break = crate::damage::avatar_break_base_damage(tgt_lvl);
                let atk_lvl = tgt_lvl as f64;
                let def_shred = self.calculate_entity_stat(&tid, StatType::DefShred, false, None);
                let def_mult = (atk_lvl + 20.0)
                    / ((atk_lvl + 20.0) * (1.0 - def_shred).max(0.0) + (atk_lvl + 20.0));
                let res_mult = (1.0 - q_res).max(0.0);
                let vuln_mult =
                    1.0 + self.calculate_entity_stat(&tid, StatType::Vulnerability, false, None);
                (
                    base_break * 0.5 * (0.5 + max_t / 120.0) * def_mult * res_mult * vuln_mult * 0.9,
                    base_break,
                    def_shred,
                    vuln_mult,
                )
            } else {
                (0.0, 0.0, 0.0, 1.0)
            };
            if let Some(e) = self.get_entity_mut(&tid) {
                e.current_toughness = 0.0;
                e.is_broken = true;
                e.current_hp = (e.current_hp - break_dmg).max(0.0);
                if e.distance_remaining < 1e9 {
                    e.distance_remaining += 2500.0;
                }
            }
            if self.diag.trace_enabled {
                self.diag.delay_diag.push((
                    self.current_av,
                    tid.clone(),
                    cur_hp,
                    (cur_hp - break_dmg).max(0.0),
                    format!("stance_cd(lvl={tgt_lvl},base={b_base:.1},ds={b_def_shred:.3},qr={q_res:.3},vm={b_vuln:.3},brk_dmg={break_dmg:.1})"),
                    self.current_turn_entity.clone().unwrap_or_default(),
                    Vec::new(),
                ));
            }
        }
        Ok(())
    }

}
