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
    /// Grant a named modifier to `owner_id` from `caster_id` with full VM lifecycle.
    pub fn grant_modifier_simple(
        &mut self,
        owner_id: &str,
        caster_id: &str,
        mod_name: &str,
    ) -> Result<Option<u64>, String> {
        let ctx = ExecutionContext::new(caster_id.to_string(), "");
        self.add_modifier_with_lifecycle(
            owner_id,
            mod_name,
            "",
            None,
            None,
            None,
            false,
            None,
            false,
            FxHashMap::default(),
            FxHashMap::default(),
            &ctx,
        )
    }

    pub(crate) fn capture_caster_snapshot(
        &mut self,
        caster_id: &str,
        use_snapshot_entity: bool,
    ) -> Option<crate::vm::modifier_engine::CasterSnapshot> {
        if caster_id.is_empty() || caster_id == "__LEVEL__" {
            return None;
        }
        let (
            level,
            is_enemy,
            element,
            base_elem_dmg_boost,
            base_atk,
            base_hp,
            base_def,
            base_speed,
            current_hp,
            is_memosprite,
            master_name,
            ent_base_atk,
            ent_base_max_hp,
            ent_base_def,
            ent_base_speed,
            ent_base_crit_rate,
            ent_base_crit_dmg,
            ent_base_dmg_boost,
            ent_base_break_effect,
            ent_base_elation,
        ) = {
            let ent = self.get_entity(caster_id)?;
            (
                ent.level,
                ent.is_enemy,
                ent.element.clone(),
                ent.base_elem_dmg_boost,
                if ent.base_white_atk > 0.0 {
                    ent.base_white_atk
                } else {
                    ent.base_atk
                },
                if ent.base_white_hp > 0.0 {
                    ent.base_white_hp
                } else {
                    ent.base_max_hp
                },
                if ent.base_white_def > 0.0 {
                    ent.base_white_def
                } else {
                    ent.base_def
                },
                if ent.base_white_speed > 0.0 {
                    ent.base_white_speed
                } else {
                    ent.base_speed
                },
                ent.current_hp,
                ent.is_memosprite,
                ent.master_name.clone(),
                ent.base_atk,
                ent.base_max_hp,
                ent.base_def,
                ent.base_speed,
                ent.base_crit_rate,
                ent.base_crit_dmg,
                ent.base_dmg_boost,
                ent.base_break_effect,
                ent.base_elation,
            )
        };
        if use_snapshot_entity {
            let atk = self.calculate_entity_stat(caster_id, StatType::AtkBase, false, None);
            let max_hp =
                self.calculate_entity_stat(caster_id, StatType::MaxHpPercent, false, None);
            let def = self.calculate_entity_stat(caster_id, StatType::Def, false, None);
            let speed = self.calculate_entity_stat(caster_id, StatType::Speed, false, None);
            let crit_rate =
                self.calculate_entity_stat(caster_id, StatType::CritRate, false, None);
            let crit_dmg =
                self.calculate_entity_stat(caster_id, StatType::CritDmg, false, None);
            let dmg_boost =
                self.calculate_entity_stat(caster_id, StatType::DmgBoost, false, None);
            let res_pen =
                self.calculate_entity_stat(caster_id, StatType::ResPen, false, None);
            let def_ignore = self.calculate_entity_stat(
                caster_id,
                StatType::DefShred,
                false,
                Some(StatusCategory::Buff),
            );
            let mut break_effect =
                self.calculate_entity_stat(caster_id, StatType::BreakEffect, false, None);
            if is_memosprite {
                if let Some(mname) = master_name.as_deref() {
                    let master_be = self.calculate_entity_stat(
                        mname,
                        StatType::BreakEffect,
                        false,
                        None,
                    );
                    break_effect = break_effect.max(master_be);
                }
            }
            let elation =
                self.calculate_entity_stat(caster_id, StatType::Elation, false, None);
            let elation_extra =
                self.calculate_entity_stat(caster_id, StatType::ElationExtra, false, None);
            Some(crate::vm::modifier_engine::CasterSnapshot {
                caster_id: caster_id.to_string(),
                level,
                is_enemy,
                element,
                base_elem_dmg_boost,
                use_snapshot_entity: true,
                atk,
                base_atk,
                max_hp,
                base_hp,
                current_hp,
                def,
                base_def,
                speed,
                base_speed,
                crit_rate,
                crit_dmg,
                dmg_boost,
                res_pen,
                def_ignore,
                break_effect,
                elation,
                elation_extra,
            })
        } else {
            Some(crate::vm::modifier_engine::CasterSnapshot {
                caster_id: caster_id.to_string(),
                level,
                is_enemy,
                element,
                base_elem_dmg_boost,
                use_snapshot_entity: false,
                atk: ent_base_atk,
                base_atk,
                max_hp: ent_base_max_hp,
                base_hp,
                current_hp,
                def: ent_base_def,
                base_def,
                speed: ent_base_speed,
                base_speed,
                crit_rate: ent_base_crit_rate,
                crit_dmg: ent_base_crit_dmg,
                dmg_boost: ent_base_dmg_boost,
                res_pen: 0.0,
                def_ignore: 0.0,
                break_effect: ent_base_break_effect,
                elation: ent_base_elation,
                elation_extra: 0.0,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_modifier_with_lifecycle(
        &mut self,
        owner_id: &str,
        mod_name: &str,
        ref_name: &str,
        life_time: Option<f64>,
        count: Option<i32>,
        max_layer: Option<i32>,
        is_layer_add: bool,
        halo_parent_uid: Option<u64>,
        is_halo: bool,
        resolved_dyn: FxHashMap<i32, f64>,
        custom_strings: FxHashMap<String, String>,
        ctx: &ExecutionContext,
    ) -> Result<Option<u64>, String> {
        let cur_turn_ent = self.current_turn_entity.clone();
        let cur_turn_id = self.current_turn_id;
        let mut parent_ab = String::new();
        let mut parent_dyn: Option<FxHashMap<i32, f64>> = None;
        if let Some(puid) = ctx.modifier_uid {
            if let Some(pm) = self.modifier_engine.get_modifier(puid) {
                if !pm.dynamic_values.is_empty() {
                    parent_dyn = Some(pm.dynamic_values.clone());
                }
                parent_ab = pm.ability_name.clone();
            }
        }
        let eff_ab = if !ctx.ability_name.is_empty() {
            ctx.ability_name.as_str()
        } else {
            parent_ab.as_str()
        };
        let master_opt = self
            .get_entity(&ctx.caster_id)
            .and_then(|e| e.master_name.clone());
        let old_max = self.calculate_entity_stat(owner_id, StatType::MaxHpPercent, false, None);
        let equip_dyns = &self.equip_dynamics;
        let entity_dyns = &self.entity_dynamics;
        let master_ref = master_opt.as_deref();
        let outcome = self.modifier_engine.add_modifier(
            &self.bundle,
            AddModifierParams {
                owner_id,
                caster_id: &ctx.caster_id,
                mod_name,
                ability_name: &ctx.ability_name,
                reference_mod_name: ref_name,
                life_time,
                count,
                max_layer,
                halo_parent_uid,
                resolved_dynamics: resolved_dyn,
                custom_strings,
                is_layer_add,
                current_turn_entity: cur_turn_ent.as_deref(),
                current_turn_id: cur_turn_id,
                current_av: self.current_av,
                applied_by_bp_listener: self.in_bp_change_listener,
            },
            |h| {
                if let Some(td) = &ctx.template_dynamics {
                    if let Some(&v) = td.get(&h) {
                        return v;
                    }
                }
                if let Some(&v) = ctx.local_dynamics.get(&h) {
                    return v;
                }
                if let Some(pd) = &parent_dyn {
                    if let Some(&v) = pd.get(&h) {
                        return v;
                    }
                }
                if !eff_ab.is_empty() {
                    if let Some(entries) = equip_dyns.get(&h) {
                        if let Some((_, _, v)) = entries.iter().find(|(eid, ab, _)| {
                            ab == eff_ab
                                && (eid == owner_id
                                    || eid == &ctx.caster_id
                                    || master_ref == Some(eid.as_str()))
                        }) {
                            return *v;
                        }
                    }
                }
                if let Some(entries) = entity_dyns.get_hash_entries(h) {
                    if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == &ctx.caster_id) {
                        return *v;
                    }
                    if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == owner_id) {
                        return *v;
                    }
                    if let Some(m) = master_ref {
                        if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == m) {
                            return *v;
                        }
                    }
                    if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == "__LEVEL__") {
                        return *v;
                    }
                }
                0.0
            },
        );
        let Some(out) = outcome else {
            return Ok(None);
        };
        if out.skipped_unique {
            return Ok(Some(out.uid));
        }
        if is_halo {
            self.modifier_engine.set_modifier_is_halo(out.uid, true);
        }
        let use_snap_entity = self
            .modifier_engine
            .get_modifier(out.uid)
            .and_then(|m| {
                self.bundle
                    .lookup_modifier_with_ref(&m.name, &m.reference_mod_name, &m.ability_name)
            })
            .map(|d| d.use_snapshot_entity)
            .unwrap_or(false);
        if let Some(snap) = self.capture_caster_snapshot(&ctx.caster_id, use_snap_entity) {
            self.modifier_engine.set_caster_snapshot(out.uid, snap);
        }
        let mut cb_ctx = ctx.clone();
        cb_ctx.modifier_owner_id = Some(owner_id.to_string());
        cb_ctx.modifier_uid = Some(out.uid);
        let inserted_defer = self.deferred_hp_sync_uids.insert(out.uid);
        if out.is_transient_replace_dip {
            if let Some((dip_owner, saved_props, saved_conv)) = self
                .modifier_engine
                .take_modifier_props_for_transient_dip(out.uid)
            {
                let dip_res = self.check_property_changes_immediate(Some(&dip_owner));
                self.modifier_engine
                    .restore_modifier_props_after_transient_dip(out.uid, saved_props, saved_conv);
                dip_res?;
            }
        }
        self.apc_defer_depth += 1;
        let add_body_res = (|| -> Result<(), String> {
            if out.is_new {
                self.dispatch_single_modifier_event(out.uid, "OnCreate", &mut cb_ctx)?;
                self.dispatch_single_modifier_event(out.uid, "OnAdded", &mut cb_ctx)?;
            } else {
                self.dispatch_single_modifier_event(out.uid, "OnRefresh", &mut cb_ctx)?;
            }
            {
                let equip_dyns = &self.equip_dynamics;
                let entity_dyns = &self.entity_dynamics;
                let master_ref = master_opt.as_deref();
                self.modifier_engine.reset_properties_for_on_stack(
                    &self.bundle,
                    out.uid,
                    |h| {
                        if let Some(td) = &ctx.template_dynamics {
                            if let Some(&v) = td.get(&h) {
                                return v;
                            }
                        }
                        if let Some(&v) = ctx.local_dynamics.get(&h) {
                            return v;
                        }
                        if let Some(pd) = &parent_dyn {
                            if let Some(&v) = pd.get(&h) {
                                return v;
                            }
                        }
                        if !eff_ab.is_empty() {
                            if let Some(entries) = equip_dyns.get(&h) {
                                if let Some((_, _, v)) = entries.iter().find(|(eid, ab, _)| {
                                    ab == eff_ab
                                        && (eid == owner_id
                                            || eid == &ctx.caster_id
                                            || master_ref == Some(eid.as_str()))
                                }) {
                                    return *v;
                                }
                            }
                        }
                        if let Some(entries) = entity_dyns.get_hash_entries(h) {
                            if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == &ctx.caster_id) {
                                return *v;
                            }
                            if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == owner_id) {
                                return *v;
                            }
                            if let Some(m) = master_ref {
                                if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == m) {
                                    return *v;
                                }
                            }
                            if let Some((_, v)) = entries.iter().find(|(eid, _)| eid == "__LEVEL__") {
                                return *v;
                            }
                        }
                        0.0
                    },
                );
            }
            self.dispatch_single_modifier_event(out.uid, "OnStack", &mut cb_ctx)?;
            if inserted_defer {
                self.deferred_hp_sync_uids.remove(&out.uid);
            }
            self.sync_entity_hp_after_max_hp_change(owner_id, old_max, false);
            if self
                .modifier_engine
                .get_modifier(out.uid)
                .is_some_and(|m| m.properties.contains_key("DirtyHPRatio"))
            {
                self.recompute_dirty_hp_ratio(owner_id)?;
            }
            if let Some(spd_ov) = self
                .modifier_engine
                .get_modifier(out.uid)
                .and_then(|m| m.properties.get("SpeedOverride").copied())
            {
                self.apply_speed_override_side_effect(owner_id, spd_ov);
            }
            if self
                .modifier_engine
                .get_modifier(out.uid)
                .is_some_and(|m| m.properties.contains_key("BaseSpeed"))
            {
                self.recompute_countdown_base_speed(owner_id);
            }
            if self.modifier_engine.get_modifier(out.uid).is_some_and(|m| {
                m.properties
                    .keys()
                    .any(|k| crate::vm::modifier_engine::element_resistance_delta_prop(k).is_some())
            }) {
                self.recompute_entity_damage_res(owner_id);
            }
            if let Some((m_name, m_flags, m_status, m_caster)) = self
                .modifier_engine
                .get_modifier(out.uid)
                .map(|m| {
                    (
                        m.name.clone(),
                        m.behavior_flags.iter().cloned().collect::<Vec<_>>(),
                        m.status_type.clone(),
                        m.caster_id.clone(),
                    )
                })
            {
                if self.diag.trace_enabled && m_status == "Debuff" {
                    self.diag.debuff_stack_diag.push((
                        self.current_av,
                        owner_id.to_string(),
                        m_name.clone(),
                        m_caster.clone(),
                    ));
                }
                let mut lc_ctx = ExecutionContext::new(&m_caster, &ctx.ability_name);
                lc_ctx.param_entity_id = Some(owner_id.to_string());
                lc_ctx.param_entity2_id = Some(m_caster.clone());
                lc_ctx.callback_modifier_name = m_name;
                lc_ctx.callback_behavior_flags = m_flags;
                lc_ctx.callback_status_type = m_status;
                lc_ctx.callback_modifier_uid = Some(out.uid);
                if out.is_new && !out.replaced_existing {
                    self.dispatch_event_ex("OnModifierAdd", Some(owner_id), None, &mut lc_ctx)?;
                    self.dispatch_event_ex("OnListenModifierAdd", None, None, &mut lc_ctx)?;
                }
                self.dispatch_event_ex("OnModifierOnStack", Some(owner_id), Some(out.uid), &mut lc_ctx)?;
                self.dispatch_event_ex("OnListenModifierOnStack", None, Some(out.uid), &mut lc_ctx)?;
                if !m_caster.is_empty() {
                    self.dispatch_event_ex("OnAddModifierSuc", Some(&m_caster), Some(out.uid), &mut lc_ctx)?;
                }
            }
            self.dirty_apc_entities.insert(owner_id.to_string());
            Ok(())
        })();
        if inserted_defer {
            self.deferred_hp_sync_uids.remove(&out.uid);
        }
        self.apc_defer_depth = self.apc_defer_depth.saturating_sub(1);
        add_body_res?;
        if self.apc_defer_depth == 0 || out.is_transient_replace_dip {
            self.flush_dirty_apc()?;
        }
        self.attach_sub_modifiers(out.uid, mod_name, ref_name, &cb_ctx)?;
        if out.is_new {
            self.init_dynamic_value_ranges(out.uid)?;
        }
        Ok(Some(out.uid))
    }

    pub(crate) fn recompute_entity_blocked_commands(&mut self, entity_id: &str) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let Some(mut blocked) = self
            .get_entity(entity_id)
            .map(|e| e.static_blocked_command_types.clone())
        else {
            return;
        };
        let live_uids = self.modifier_engine.all_active_uids();
        for luid in live_uids {
            if let Some(m) = self.modifier_engine.get_modifier(luid) {
                if !m.destroyed {
                    if let Some(cmds) = m.attached_blocked_commands.get(entity_id) {
                        blocked.extend(cmds.iter().cloned());
                    }
                }
            }
        }
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.blocked_command_types = blocked;
        }
    }

    pub fn destroy_modifier_with_lifecycle(&mut self, uid: u64) -> Result<(), String> {
        let Some((
            owner_id,
            caster_id,
            mod_name,
            ab_name,
            flags,
            status_type,
            child_uids,
            attached_departed,
            attached_departed_targets,
            attached_unselectable,
            attached_unselectable_targets,
            attached_unselectable_team_entries,
            enabled_negative_hp,
            enabled_negative_hp_targets,
            applied_lock_action_delay,
            stacked_weakness_targets,
            weak_res_targets,
            status_res_targets,
            had_shield,
            has_res_delta_prop,
            stacked_red_stance,
            attached_blocked_command_targets,
        )) = self.modifier_engine.get_modifier(uid).map(|m| {
            (
                m.owner_id.clone(),
                m.caster_id.clone(),
                m.name.clone(),
                m.ability_name.clone(),
                m.behavior_flags.iter().cloned().collect::<Vec<_>>(),
                m.status_type.clone(),
                m.sub_modifier_links
                    .iter()
                    .map(|(_, _, cuid)| *cuid)
                    .collect::<Vec<_>>(),
                m.attached_departed,
                m.attached_departed_targets.iter().cloned().collect::<Vec<_>>(),
                m.attached_unselectable,
                m.attached_unselectable_targets
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                m.attached_unselectable_team_entries.clone(),
                m.enabled_negative_hp,
                m.enabled_negative_hp_targets.iter().cloned().collect::<Vec<_>>(),
                m.applied_lock_action_delay,
                m.stacked_weaknesses.keys().cloned().collect::<Vec<_>>(),
                m.weak_resistance_deltas.keys().cloned().collect::<Vec<_>>(),
                m.stacked_status_resistance.keys().cloned().collect::<Vec<_>>(),
                m.shield_value > 0.0,
                m.properties
                    .keys()
                    .any(|k| crate::vm::modifier_engine::element_resistance_delta_prop(k).is_some()),
                m.stacked_red_stance,
                m.attached_blocked_commands.keys().cloned().collect::<Vec<_>>(),
            )
        })
        else {
            return Ok(());
        };
        if self
            .modifier_engine
            .get_modifier(uid)
            .is_some_and(|m| m.destroyed || m.stats_detached)
        {
            return Ok(());
        }
        let ref_name = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| m.reference_mod_name.clone())
            .unwrap_or_default();
        let on_destroy_tasks: Vec<std::sync::Arc<[Value]>> = self
            .bundle
            .lookup_modifier_with_ref(&mod_name, &ref_name, &ab_name)
            .and_then(|def| def.callbacks_by_event.get("OnDestroy"))
            .map(|cbs| cbs.iter().map(|c| c.tasks.clone()).collect())
            .unwrap_or_default();
        if !on_destroy_tasks.is_empty() {
            let custom_strings = self
                .modifier_engine
                .get_modifier_mut(uid)
                .map(|m| {
                    m.stats_detached = true;
                    m.custom_strings.clone()
                })
                .unwrap_or_default();
            let mut d_ctx = ExecutionContext::new(&caster_id, &ab_name);
            d_ctx.modifier_owner_id = Some(owner_id.clone());
            d_ctx.modifier_uid = Some(uid);
            d_ctx.custom_strings = custom_strings;
            for tasks in on_destroy_tasks {
                self.execute_tasks(&tasks, &mut d_ctx)?;
            }
        }
        for child_uid in child_uids {
            if child_uid != uid {
                self.destroy_modifier_with_lifecycle(child_uid)?;
            }
        }
        // Cascade AdditionConfig.DependencyOnRemove via full lifecycle so OnDestroy,
        // damage_res/weakness recomputation, and OnModifierRemove run on dependent modifiers.
        let has_other_same = self
            .modifier_engine
            .get_owner_modifier_uids(&owner_id, Some(&mod_name))
            .into_iter()
            .any(|u| {
                u != uid
                    && self
                        .modifier_engine
                        .get_modifier(u)
                        .is_some_and(|m| !m.destroyed && !m.stats_detached)
            });
        if !has_other_same {
            let dep_uids: Vec<u64> = self
                .modifier_engine
                .get_owner_modifier_uids(&owner_id, None)
                .into_iter()
                .filter(|&u| {
                    u != uid
                        && self.modifier_engine.get_modifier(u).is_some_and(|dm| {
                            !dm.destroyed
                                && !dm.stats_detached
                                && dm.dependency_on_remove.as_deref() == Some(mod_name.as_str())
                        })
                })
                .collect();
            for du in dep_uids {
                self.destroy_modifier_with_lifecycle(du)?;
            }
        }
        let (had_dirty_hp, had_base_speed, saved_single_block_tdr) = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| (
                m.properties.contains_key("DirtyHPRatio"),
                m.properties.contains_key("BaseSpeed"),
                m.saved_toughness_dmg_reduction,
            ))
            .unwrap_or((false, false, None));
        let old_max = self.calculate_entity_stat(&owner_id, StatType::MaxHpPercent, false, None);
        self.modifier_engine.destroy_modifier(&self.bundle, uid);
        if owner_id != "__LEVEL__" && flags.iter().any(|f| f == "SingleBlock") {
            let has_other_lock = self
                .modifier_engine
                .get_owner_modifier_uids(&owner_id, None)
                .into_iter()
                .any(|u| {
                    u != uid
                        && self.modifier_engine.get_modifier(u).is_some_and(|m| {
                            !m.destroyed
                                && (m.behavior_flags.contains("MuteBreak")
                                    || m.behavior_flags.contains("SingleBlock"))
                        })
                });
            if let Some(e) = self.get_entity_mut(&owner_id) {
                e.barrier_guarded = false;
                if !has_other_lock {
                    e.toughness_locked = false;
                }
                if let Some(s_tdr) = saved_single_block_tdr {
                    e.toughness_dmg_reduction = s_tdr;
                }
            }
        }
        let mod_lock_key = format!("__lock_hp_mod_{}", uid);
        for e in &mut self.entities {
            e.locked_hp_thresholds.remove(&mod_lock_key);
        }
        if attached_departed && !attached_departed_targets.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for tid in attached_departed_targets {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.attached_departed && m.attached_departed_targets.contains(&tid)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.static_departed {
                            e.is_departed = false;
                            if e.distance_remaining >= 1e11 {
                                if let Some(saved) = e.saved_distance_before_departed.take() {
                                    e.distance_remaining = saved;
                                }
                            }
                        }
                    }
                }
            }
        }
        if attached_unselectable && !attached_unselectable_targets.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for tid in attached_unselectable_targets {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.attached_unselectable && m.attached_unselectable_targets.contains(&tid)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.static_unselectable {
                            e.is_unselectable = false;
                        }
                    }
                }
            }
        }
        if !attached_unselectable_team_entries.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for (tid, team) in attached_unselectable_team_entries {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.attached_unselectable_team_entries
                            .iter()
                            .any(|(mtid, mteam)| mtid == &tid && mteam == &team)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        if !e.static_unselectable_by_teams.contains(&team) {
                            e.unselectable_by_teams.remove(&team);
                        }
                    }
                }
            }
        }
        if !attached_blocked_command_targets.is_empty() {
            for tid in attached_blocked_command_targets {
                self.recompute_entity_blocked_commands(&tid);
            }
        }
        if enabled_negative_hp && !enabled_negative_hp_targets.is_empty() {
            let live_uids = self.modifier_engine.all_active_uids();
            for tid in enabled_negative_hp_targets {
                let still_held = live_uids.iter().any(|&luid| {
                    self.modifier_engine.get_modifier(luid).is_some_and(|m| {
                        m.enabled_negative_hp && m.enabled_negative_hp_targets.contains(&tid)
                    })
                });
                if !still_held {
                    if let Some(e) = self.get_entity_mut(&tid) {
                        e.negative_hp_enabled = false;
                    }
                }
            }
        }
        if applied_lock_action_delay {
            let still_locked = self
                .modifier_engine
                .get_owner_modifier_uids(&owner_id, None)
                .into_iter()
                .any(|luid| {
                    self.modifier_engine
                        .get_modifier(luid)
                        .is_some_and(|m| !m.destroyed && m.applied_lock_action_delay)
                });
            if !still_locked {
                if let Some(e) = self.get_entity_mut(&owner_id) {
                    e.action_delay_locked = false;
                    e.action_delay_lock_whitelist.clear();
                }
            }
        }
        for tid in &stacked_weakness_targets {
            self.recompute_entity_weaknesses(tid, true);
        }
        for tid in &weak_res_targets {
            self.recompute_entity_damage_res(tid);
        }
        if has_res_delta_prop && !weak_res_targets.contains(&owner_id) {
            self.recompute_entity_damage_res(&owner_id);
        }
        if had_dirty_hp {
            self.recompute_dirty_hp_ratio(&owner_id)?;
        }
        if had_base_speed {
            self.recompute_countdown_base_speed(&owner_id);
        }
        for tid in &status_res_targets {
            self.recompute_entity_debuff_resist(tid);
        }
        if had_shield {
            self.sync_entity_shield(&owner_id);
        }
        if stacked_red_stance.0 > 0.0 || stacked_red_stance.1 > 0 {
            if let Some(e) = self.get_entity_mut(&owner_id) {
                e.max_red_stance = (e.max_red_stance - stacked_red_stance.0).max(0.0);
                e.base_red_stance_count = (e.base_red_stance_count - stacked_red_stance.1).max(0);
                e.red_stance_count = e.red_stance_count.min(e.base_red_stance_count);
                if e.max_red_stance <= 0.0 {
                    e.current_red_stance = 0.0;
                    e.red_stance_active = false;
                } else {
                    e.current_red_stance = e.current_red_stance.min(e.max_red_stance);
                }
            }
        }
        self.sync_entity_hp_after_max_hp_change(&owner_id, old_max, true);
        let mut rem_ctx = ExecutionContext::new(&caster_id, &ab_name);
        rem_ctx.param_entity_id = Some(owner_id.clone());
        rem_ctx.param_entity2_id = Some(caster_id);
        rem_ctx.callback_modifier_name = mod_name;
        rem_ctx.callback_behavior_flags = flags;
        rem_ctx.callback_status_type = status_type;
        rem_ctx.callback_modifier_uid = Some(uid);
        self.dispatch_event_ex("OnModifierRemove", Some(&owner_id), None, &mut rem_ctx)?;
        self.dispatch_event_ex("OnListenModifierRemove", None, None, &mut rem_ctx)?;
        self.check_property_changes(Some(&owner_id))?;
        Ok(())
    }

    pub fn tick_life_step_with_lifecycle(
        &mut self,
        moment: &str,
        actor_id: &str,
    ) -> Result<(), String> {
        if moment == "TurnEnd" {
            // Several actors can resolve at the same action value. A wearer's
            // own buff refreshed by its listener during an ally's action in
            // that same window has not yet completed a full owner turn.
            let same_av_self_buffs: Vec<u64> = self
                .modifier_engine
                .get_owner_modifier_uids(actor_id, None)
                .into_iter()
                .filter(|&uid| {
                    self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                        !m.destroyed
                            && m.life_time.is_some()
                            && m.life_step_moment == "TurnEnd"
                            && m.applied_by_bp_listener
                            && (m.applied_av - self.current_av).abs() <= 1e-4
                    })
                })
                .collect();
            for uid in same_av_self_buffs {
                self.modifier_engine.skip_turn_end_uids.insert(uid);
            }
        }
        let expired = self.modifier_engine.collect_expired_life_step(
            moment,
            actor_id,
            self.current_turn_id,
        );
        for uid in expired {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        Ok(())
    }


    /// Recompute an entity's effective weakness list and toughness lock from its base weaknesses
    /// and all active modifiers' `stacked_weaknesses` declarations (matches Python `ModifierEngine.recompute_entity_weaknesses`).
    pub fn recompute_entity_weaknesses(&mut self, entity_id: &str, unlock_if_unprotected: bool) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let base_weaknesses: Vec<String> = {
            let Some(e) = self.get_entity_mut(entity_id) else {
                return;
            };
            if e.base_weaknesses.is_none() {
                e.base_weaknesses = Some(e.weaknesses.clone());
            }
            e.base_weaknesses.clone().unwrap_or_default()
        };
        let mut cur = base_weaknesses;
        let mut mods: Vec<(u64, Vec<(String, Vec<String>)>)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed {
                    return None;
                }
                let ops = m.stacked_weaknesses.get(entity_id)?;
                Some((m.spawn_order, ops.clone()))
            })
            .collect();
        mods.sort_by_key(|(so, _)| *so);
        let mut has_protected: Option<bool> = None;
        let mut protected_elems: FxHashSet<String> = FxHashSet::default();
        for (_, ops) in mods {
            for (op, elems) in ops {
                match op.as_str() {
                    "Override" => {
                        cur = elems;
                    }
                    "Attach" | "Add" => {
                        for el in elems {
                            if !cur.contains(&el) {
                                cur.push(el);
                            }
                        }
                    }
                    "Remove" | "Clear" | "ClearAttach" => {
                        cur.retain(|el| !elems.contains(el));
                    }
                    "Protected" => {
                        has_protected = Some(true);
                        for el in elems {
                            protected_elems.insert(el);
                        }
                    }
                    "ClearProtected" => {
                        has_protected = Some(false);
                        if elems.is_empty() {
                            protected_elems.clear();
                        } else {
                            for el in &elems {
                                protected_elems.remove(el);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let has_flag_lock = self
            .modifier_engine
            .get_owner_modifier_uids(entity_id, None)
            .into_iter()
            .any(|uid| {
                self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                    !m.destroyed
                        && (m.behavior_flags.contains("MuteBreak")
                            || m.behavior_flags.contains("SingleBlock"))
                })
            });
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.weaknesses = cur;
            e.protected_weaknesses = protected_elems;
            if has_protected == Some(true) {
                e.toughness_locked = true;
            } else if has_protected == Some(false) || unlock_if_unprotected {
                if !has_flag_lock {
                    e.toughness_locked = false;
                }
            }
        }
    }

    /// Recompute an entity's elemental `damage_res` from its base `damage_res`,
    /// all active modifiers' `weak_resistance_deltas`, and owner `*ResistanceDelta` properties.
    #[inline(never)]
    pub fn recompute_dirty_hp_ratio(&mut self, owner_id: &str) -> Result<(), String> {
        let Some((is_enemy, old_hp)) = self
            .get_entity(owner_id)
            .map(|e| (e.is_enemy, e.current_hp))
        else {
            return Ok(());
        };
        if !is_enemy && self.modifier_engine.has_behavior_flag(owner_id, "ImmuneDebuff", None) {
            return Ok(());
        }
        let total_dirty = self
            .modifier_engine
            .get_modifier_property_sum(owner_id, "DirtyHPRatio");
        let cap_ratio = if is_enemy { 1.0 } else { 0.50 };
        let new_lock = total_dirty.clamp(0.0, cap_ratio);
        let max_hp = self.calculate_entity_stat(owner_id, StatType::MaxHpPercent, false, None);
        let mut enemy_clamped = false;
        if let Some(e) = self.get_entity_mut(owner_id) {
            e.hp_lock_ratio = new_lock;
            if !is_enemy {
                e.clamp_hp(max_hp);
            } else if old_hp > 1.0 {
                let cap = e.effective_hp_cap(max_hp).max(1.0);
                if e.current_hp > cap {
                    e.current_hp = cap;
                    enemy_clamped = true;
                }
            }
        }
        if enemy_clamped {
            self.sync_hp_shared_subtargets(owner_id);
        }
        if !is_enemy {
            let new_hp = self
                .get_entity(owner_id)
                .map(|e| e.current_hp)
                .unwrap_or(old_hp);
            let lost = old_hp - new_hp;
            if lost > 1e-6 {
                self.emit_hp_change(owner_id, -lost, None, "", false)?;
            }
        }
        Ok(())
    }

    pub fn apply_speed_override_side_effect(&mut self, owner_id: &str, val: f64) {
        if owner_id.is_empty() || owner_id == "__LEVEL__" || owner_id == "__LIGHT_TEAM__" {
            return;
        }
        if val.abs() < 1e-12 {
            return;
        }
        if let Some(e) = self.get_entity_mut(owner_id) {
            e.base_speed = val;
            if val <= 0.0 {
                e.distance_remaining = 1e12;
            }
        }
    }

    pub fn recompute_countdown_base_speed(&mut self, owner_id: &str) {
        if owner_id.is_empty() || owner_id == "__LEVEL__" || owner_id == "__LIGHT_TEAM__" {
            return;
        }
        let Some((is_countdown, init_ov)) = self
            .get_entity(owner_id)
            .map(|e| (e.is_countdown, e.initial_override_base_speed))
        else {
            return;
        };
        if !is_countdown {
            return;
        }
        let stacked = self
            .modifier_engine
            .get_modifier_property_sum(owner_id, "BaseSpeed");
        if stacked > 0.0 || init_ov > 0.0 {
            if let Some(e) = self.get_entity_mut(owner_id) {
                e.base_speed = (init_ov + stacked).max(1.0);
            }
        }
    }

    pub fn recompute_entity_damage_res(&mut self, entity_id: &str) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let (base_res, is_enemy, base_weak): (FxHashMap<String, f64>, bool, Vec<String>) = {
            let Some(e) = self.get_entity_mut(entity_id) else {
                return;
            };
            if e.base_damage_res.is_none() {
                e.base_damage_res = Some(e.damage_res.clone());
            }
            let bw = e
                .base_weaknesses
                .clone()
                .unwrap_or_else(|| e.weaknesses.clone());
            (e.base_damage_res.clone().unwrap_or_default(), e.is_enemy, bw)
        };
        let default_res_for = |elem: &str| -> f64 {
            if !is_enemy {
                0.0
            } else if base_weak.iter().any(|w| normalize_element(w) == elem) {
                0.0
            } else {
                0.20
            }
        };
        let mut res = base_res;
        let mut mods: Vec<(u64, u64)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed {
                    return None;
                }
                Some((m.spawn_order, uid))
            })
            .collect();
        mods.sort_by_key(|(so, _)| *so);
        for (_, uid) in mods {
            let Some(m) = self.modifier_engine.get_modifier(uid) else {
                continue;
            };
            if let Some(deltas) = m.weak_resistance_deltas.get(entity_id) {
                for (stype, elem, val) in deltas {
                    if stype == "Delta" {
                        let d = default_res_for(elem);
                        *res.entry(elem.clone()).or_insert(d) += *val;
                    } else {
                        res.insert(elem.clone(), *val);
                    }
                }
            }
            if m.owner_id == entity_id {
                for (prop_name, &pval) in &m.properties {
                    if let Some(elem) = crate::vm::modifier_engine::element_resistance_delta_prop(prop_name) {
                        let d = default_res_for(elem);
                        *res.entry(elem.to_string()).or_insert(d) += pval;
                    }
                }
            }
        }
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.damage_res = res;
        }
    }

    /// Recompute an entity's `debuff_resist` from its base `debuff_resist` and
    /// all active modifiers' `stacked_status_resistance` declarations.
    pub fn recompute_entity_debuff_resist(&mut self, entity_id: &str) {
        if entity_id.is_empty() || entity_id == "__LEVEL__" {
            return;
        }
        let base_res: FxHashMap<String, f64> = {
            let Some(e) = self.get_entity_mut(entity_id) else {
                return;
            };
            if e.base_debuff_resist.is_none() {
                e.base_debuff_resist = Some(e.debuff_resist.clone());
            }
            e.base_debuff_resist.clone().unwrap_or_default()
        };
        let mut res = base_res;
        let mut mods: Vec<(u64, Vec<(String, f64)>)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                if m.destroyed {
                    return None;
                }
                let entries = m.stacked_status_resistance.get(entity_id)?;
                Some((m.spawn_order, entries.clone()))
            })
            .collect();
        mods.sort_by_key(|(so, _)| *so);
        for (_, entries) in mods {
            for (flag, val) in entries {
                if !flag.is_empty() {
                    *res.entry(flag).or_insert(0.0) += val;
                }
            }
        }
        if let Some(e) = self.get_entity_mut(entity_id) {
            e.debuff_resist = res;
        }
    }


    /// Proportionally scale `current_hp` when an entity's `MaxHP` changes due to
    /// modifier add/remove or `StackProperty`/`ModifyProperty` (matches `simulator/status.py`).
    pub(crate) fn sync_entity_hp_after_max_hp_change(
        &mut self,
        entity_id: &str,
        old_max: f64,
        is_removal: bool,
    ) {
        if old_max <= 0.0 || !old_max.is_finite() {
            return;
        }
        let new_max = self.calculate_entity_stat(entity_id, StatType::MaxHpPercent, false, None);
        if !new_max.is_finite() || (new_max - old_max).abs() < 1e-9 {
            return;
        }
        let Some(e) = self.get_entity_mut(entity_id) else {
            return;
        };
        if !is_removal {
            if new_max > old_max && e.current_hp > 0.0 {
                e.current_hp = (e.current_hp * (new_max / old_max)).min(new_max);
            } else if new_max < old_max {
                if !e.is_countdown && e.current_hp > 0.0 {
                    e.current_hp = (e.current_hp * (new_max / old_max)).min(new_max).max(1.0);
                } else {
                    e.current_hp = e.current_hp.min(new_max);
                }
            }
        } else if !e.is_countdown && new_max > 0.0 && new_max < old_max && e.current_hp > 1.0 {
            e.current_hp = (e.current_hp * (new_max / old_max)).min(new_max).max(1.0);
        } else if new_max > 0.0 && e.current_hp > new_max {
            e.current_hp = new_max;
        }
    }

    /// Initialize `OnDynamicValueChange` range states for a newly created modifier
    /// and fire `OnEnterRange` if its current value is already in range.
    pub(crate) fn init_dynamic_value_ranges(&mut self, uid: u64) -> Result<(), String> {
        let Some((owner_id, caster_id, mod_name, ability_name)) = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| {
                (
                    m.owner_id.clone(),
                    m.caster_id.clone(),
                    m.name.clone(),
                    m.ability_name.clone(),
                )
            })
        else {
            return Ok(());
        };
        let dvc_list = self
            .bundle
            .lookup_modifier(&mod_name, &ability_name)
            .map(|d| d.on_dynamic_value_change.clone())
            .unwrap_or_default();
        if dvc_list.is_empty() {
            return Ok(());
        }
        for (w_idx, watch) in dvc_list.iter().enumerate() {
            let cur_val = if watch.scope_is_caster {
                self.entity_dynamics
                    .get(&(caster_id.clone(), watch.key_hash))
                    .copied()
                    .unwrap_or(0.0)
            } else {
                self.modifier_engine
                    .get_modifier(uid)
                    .and_then(|m| {
                        m.resolve_bound_value(watch.key_hash)
                            .or_else(|| m.dynamic_values.get(&watch.key_hash).copied())
                    })
                    .or_else(|| {
                        self.entity_dynamics
                            .get(&(owner_id.clone(), watch.key_hash))
                            .copied()
                    })
                    .unwrap_or(0.0)
            };
            for (r_idx, rng) in watch.ranges.iter().enumerate() {
                let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                cb_ctx.modifier_owner_id = Some(owner_id.clone());
                cb_ctx.modifier_uid = Some(uid);
                cb_ctx.param_entity_id = Some(owner_id.clone());
                let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                let in_range = cur_val >= lo - 1e-9 && cur_val <= hi + 1e-9;
                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                    m.range_states
                        .insert(("dvc".to_string(), w_idx, r_idx), in_range);
                }
                if in_range && !rng.on_enter.is_empty() {
                    self.execute_tasks(&rng.on_enter, &mut cb_ctx)?;
                }
            }
        }
        Ok(())
    }

    /// Attach all active `IsHaloStatus` sub-modifiers whose target selector matches
    /// `new_entity_id` (matches `modifier_engine.py:attach_halos_to_new_entity`).
    pub(crate) fn attach_halos_to_new_entity(&mut self, new_entity_id: &str) -> Result<(), String> {
        let mut holders: Vec<(u8, u64, u64, String, String, String, String)> = self
            .modifier_engine
            .all_active_uids()
            .into_iter()
            .filter_map(|uid| {
                let m = self.modifier_engine.get_modifier(uid)?;
                let bucket = if m.owner_id == "__LEVEL__" { 0 } else { 1 };
                Some((
                    bucket,
                    m.spawn_order,
                    uid,
                    m.owner_id.clone(),
                    m.caster_id.clone(),
                    m.name.clone(),
                    m.ability_name.clone(),
                ))
            })
            .collect();
        holders.sort_by_key(|h| (h.0, h.1));

        for (_, _, parent_uid, owner_id, caster_id, mod_name, ability_name) in holders {
            let halo_subs: Vec<_> = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) => def
                    .sub_modifiers
                    .iter()
                    .filter(|s| s.is_halo)
                    .cloned()
                    .collect(),
                None => continue,
            };
            if halo_subs.is_empty() {
                continue;
            }
            let mut parent_ctx = ExecutionContext::new(&caster_id, &ability_name);
            parent_ctx.modifier_owner_id = Some(owner_id.clone());
            parent_ctx.modifier_uid = Some(parent_uid);
            for sub in halo_subs {
                self.sync_views();
                if let Some(pred) = &sub.predicate {
                    if !eval_predicate(self, Some(pred), &parent_ctx)? {
                        continue;
                    }
                }
                let sub_targets =
                    resolve_target_type(self, sub.target_type.as_ref(), &parent_ctx);
                if !sub_targets.iter().any(|t| t == new_entity_id) {
                    continue;
                }
                let eff_sub_name = if !sub.name.is_empty() {
                    sub.name.as_str()
                } else {
                    sub.reference_mod_name.as_str()
                };
                if self.modifier_engine.has_modifier(
                    new_entity_id,
                    eff_sub_name,
                    Some(&caster_id),
                ) {
                    continue;
                }
                let mut sub_dyn = FxHashMap::default();
                for (dh, spec) in &sub.dynamic_values {
                    let v = spec.eval(|h| self.resolve_hash_value(h, &parent_ctx), 0.0);
                    sub_dyn.insert(*dh, v);
                }
                if let Some(child_uid) = self.add_modifier_with_lifecycle(
                    new_entity_id,
                    &sub.name,
                    &sub.reference_mod_name,
                    None,
                    None,
                    None,
                    false,
                    Some(parent_uid),
                    true,
                    sub_dyn,
                    FxHashMap::default(),
                    &parent_ctx,
                )? {
                    self.modifier_engine.record_sub_modifier_link(
                        parent_uid,
                        new_entity_id.to_string(),
                        sub.name.clone(),
                        child_uid,
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn attach_sub_modifiers(
        &mut self,
        parent_uid: u64,
        mod_name: &str,
        ref_name: &str,
        parent_ctx: &ExecutionContext,
    ) -> Result<(), String> {
        let eff_name = if !mod_name.is_empty() {
            mod_name
        } else {
            ref_name
        };
        let subs = {
            let def_opt = self
                .bundle
                .lookup_modifier(eff_name, &parent_ctx.ability_name)
                .or_else(|| {
                    if !ref_name.is_empty() && ref_name != eff_name {
                        self.bundle
                            .lookup_modifier(ref_name, &parent_ctx.ability_name)
                    } else {
                        None
                    }
                });
            let Some(def) = def_opt else {
                return Ok(());
            };
            if def.sub_modifiers.is_empty() {
                return Ok(());
            }
            def.sub_modifiers.clone()
        };
        for sub in subs {
            self.sync_views();
            if let Some(pred) = &sub.predicate {
                if !eval_predicate(self, Some(pred), parent_ctx)? {
                    continue;
                }
            }
            let sub_targets = resolve_target_type(self, sub.target_type.as_ref(), parent_ctx);
            if sub_targets.is_empty() {
                continue;
            }
            let mut sub_dyn = FxHashMap::default();
            for (dh, spec) in &sub.dynamic_values {
                let v = spec.eval(|h| self.resolve_hash_value(h, parent_ctx), 0.0);
                sub_dyn.insert(*dh, v);
            }
            for stid in sub_targets {
                if let Some(child_uid) = self.add_modifier_with_lifecycle(
                    &stid,
                    &sub.name,
                    &sub.reference_mod_name,
                    None,
                    None,
                    None,
                    false,
                    Some(parent_uid),
                    sub.is_halo,
                    sub_dyn.clone(),
                    FxHashMap::default(),
                    parent_ctx,
                )? {
                    self.modifier_engine.record_sub_modifier_link(
                        parent_uid,
                        stid,
                        sub.name.clone(),
                        child_uid,
                    );
                }
            }
        }
        Ok(())
    }

    pub fn dispatch_event_to_modifiers(
        &mut self,
        uids: &[u64],
        event_name: &str,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        for &uid in uids {
            let Some((owner_id, caster_id, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .filter(|m| !m.destroyed)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            let mut mctx = ctx.clone();
            mctx.caster_id = caster_id;
            mctx.ability_name = ability_name;
            mctx.modifier_owner_id = Some(owner_id);
            mctx.modifier_uid = Some(uid);
            self.dispatch_single_modifier_event(uid, event_name, &mut mctx)?;
        }
        Ok(())
    }

    pub(crate) fn dispatch_single_modifier_event(
        &mut self,
        uid: u64,
        event_name: &str,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let Some((mod_name, ref_name, ability_name)) = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| (m.name.clone(), m.reference_mod_name.clone(), m.ability_name.clone()))
        else {
            return Ok(());
        };
        let tasks_list: Vec<std::sync::Arc<[Value]>> = {
            let Some(def) = self.bundle.lookup_modifier_with_ref(&mod_name, &ref_name, &ability_name) else {
                return Ok(());
            };
            let Some(cbs) = def.callbacks_by_event.get(event_name) else {
                return Ok(());
            };
            cbs.iter().map(|c| c.tasks.clone()).collect()
        };
        for tasks in tasks_list {
            self.execute_tasks(&tasks, ctx)?;
        }
        Ok(())
    }


    /// Pre-populate `last_apc_val` and `range_states` on all active modifiers after snapshot restore.
    pub fn seed_property_watches(&mut self) {
        self.sync_views();
        let uids = self.modifier_engine.all_active_uids();
        for uid in uids {
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            let (apc_list, dvc_list) = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) => (def.on_property_change.clone(), def.on_dynamic_value_change.clone()),
                None => continue,
            };
            let mut ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
            ctx.modifier_owner_id = Some(owner_id.clone());
            ctx.modifier_uid = Some(uid);
            for (w_idx, watch) in apc_list.iter().enumerate() {
                let cur_val = self.read_property_mut(&owner_id, &watch.property);
                self.last_apc_val.insert((uid, w_idx), cur_val);
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &ctx), 1e18);
                    let in_range = rng.contains(cur_val, lo, hi);
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(("apc".to_string(), w_idx, r_idx), in_range);
                    }
                }
            }
            for (w_idx, watch) in dvc_list.iter().enumerate() {
                let cur_val = if watch.scope_is_caster {
                    self.entity_dynamics
                        .get(&(caster_id.clone(), watch.key_hash))
                        .copied()
                        .unwrap_or(0.0)
                } else {
                    self.modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| {
                            m.resolve_bound_value(watch.key_hash)
                                .or_else(|| m.dynamic_values.get(&watch.key_hash).copied())
                        })
                        .or_else(|| self.entity_dynamics.get(&(owner_id.clone(), watch.key_hash)).copied())
                        .unwrap_or(0.0)
                };
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &ctx), 1e18);
                    let in_range = rng.contains(cur_val, lo, hi);
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(("dvc".to_string(), w_idx, r_idx), in_range);
                    }
                }
            }
        }
    }

    /// Check `OnAbilityPropertyChange` watchers when stats change (defers while `apc_defer_depth > 0`).
    pub fn check_property_changes(&mut self, changed_owner: Option<&str>) -> Result<(), String> {
        if self.apc_defer_depth > 0 {
            if let Some(co) = changed_owner {
                self.dirty_apc_entities.insert(co.to_string());
            } else {
                for eid in self.entities.iter().map(|e| e.name.clone()) {
                    self.dirty_apc_entities.insert(eid);
                }
            }
            return Ok(());
        }
        self.check_property_changes_immediate(changed_owner)
    }

    /// Flush all entities whose `OnAbilityPropertyChange` checks were deferred.
    pub fn flush_dirty_apc(&mut self) -> Result<(), String> {
        while !self.dirty_apc_entities.is_empty() {
            let mut batch: Vec<(usize, String)> = self
                .dirty_apc_entities
                .drain()
                .map(|eid| {
                    let idx = self
                        .entities
                        .iter()
                        .position(|e| e.name == eid)
                        .unwrap_or(usize::MAX);
                    (idx, eid)
                })
                .collect();
            batch.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (_, eid) in batch {
                self.check_property_changes_immediate(Some(&eid))?;
            }
        }
        Ok(())
    }

    pub(crate) fn check_property_changes_immediate(&mut self, changed_owner: Option<&str>) -> Result<(), String> {
        if !self.modifier_engine.has_apc_watchers() || self.watch_depth >= 8 {
            return Ok(());
        }
        self.watch_depth += 1;
        let uids = self.modifier_engine.apc_watcher_uids();
        let mut res = Ok(());
        for uid in uids {
            if res.is_err() {
                break;
            }
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            if changed_owner.is_some_and(|co| co != owner_id) {
                continue;
            }
            let apc_list = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) if !def.on_property_change.is_empty() => def.on_property_change.clone(),
                _ => continue,
            };
            for (w_idx, watch) in apc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                let cur_val = self.read_property_mut(&owner_id, &watch.property);
                let prev_opt = self.last_apc_val.insert((uid, w_idx), cur_val);
                if prev_opt.is_some_and(|pv| (pv - cur_val).abs() < 1e-9) {
                    continue;
                }
                let delta = cur_val - prev_opt.unwrap_or(cur_val);
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    if res.is_err() {
                        break;
                    }
                    let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                    cb_ctx.modifier_owner_id = Some(owner_id.clone());
                    cb_ctx.modifier_uid = Some(uid);
                    cb_ctx.param_entity_id = Some(owner_id.clone());
                    cb_ctx.change_value = delta;
                    cb_ctx.change_raw_delta = delta;
                    cb_ctx.change_clamped_add = delta;
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                    let in_range = rng.contains(cur_val, lo, hi);
                    let key = ("apc".to_string(), w_idx, r_idx);
                    let was_in = self
                        .modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| m.range_states.get(&key).copied())
                        .unwrap_or(false);
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(key, in_range);
                    }
                    if !was_in && in_range && !rng.on_enter.is_empty() {
                        res = self.execute_tasks(&rng.on_enter, &mut cb_ctx);
                    } else if was_in && !in_range && !rng.on_exit.is_empty() {
                        res = self.execute_tasks(&rng.on_exit, &mut cb_ctx);
                    }
                    if res.is_ok() && (in_range || rng.trigger_clamped_change) && !rng.on_change.is_empty() {
                        res = self.execute_tasks(&rng.on_change, &mut cb_ctx);
                    }
                }
            }
        }
        self.watch_depth = self.watch_depth.saturating_sub(1);
        res
    }

    /// Check `OnDynamicValueChange` watchers when an entity or modifier dynamic value changes.
    pub fn check_dynamic_value_changes(
        &mut self,
        target_entity: Option<&str>,
        mod_uid: Option<u64>,
        key_hash: i32,
        old_val: f64,
        new_val: f64,
    ) -> Result<(), String> {
        if (new_val - old_val).abs() < 1e-12 || self.watch_depth >= 8 {
            return Ok(());
        }
        if mod_uid.is_none() && !self.modifier_engine.has_dvc_watchers() {
            return Ok(());
        }
        self.watch_depth += 1;
        let uids = match mod_uid {
            Some(u) => vec![u],
            None => self.modifier_engine.dvc_watcher_uids(),
        };
        let mut res = Ok(());
        let delta = new_val - old_val;
        for uid in uids {
            if res.is_err() {
                break;
            }
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.name.clone(), m.ability_name.clone()))
            else {
                continue;
            };
            let dvc_list = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) if !def.on_dynamic_value_change.is_empty() => def.on_dynamic_value_change.clone(),
                _ => continue,
            };
            for (w_idx, watch) in dvc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                if watch.key_hash != key_hash {
                    continue;
                }
                if let Some(te) = target_entity {
                    let expected = if watch.scope_is_caster {
                        caster_id.as_str()
                    } else {
                        owner_id.as_str()
                    };
                    if expected != te {
                        continue;
                    }
                }
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    if res.is_err() {
                        break;
                    }
                    let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                    cb_ctx.modifier_owner_id = Some(owner_id.clone());
                    cb_ctx.modifier_uid = Some(uid);
                    cb_ctx.param_entity_id = Some(owner_id.clone());
                    cb_ctx.change_value = delta;
                    cb_ctx.change_raw_delta = delta;
                    cb_ctx.change_clamped_add = delta;
                    let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                    let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                    let in_range = rng.contains(new_val, lo, hi);
                    let key = ("dvc".to_string(), w_idx, r_idx);
                    let was_in = self
                        .modifier_engine
                        .get_modifier(uid)
                        .and_then(|m| m.range_states.get(&key).copied())
                        .unwrap_or(false);
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        m.range_states.insert(key, in_range);
                    }
                    if !was_in && in_range && !rng.on_enter.is_empty() {
                        res = self.execute_tasks(&rng.on_enter, &mut cb_ctx);
                    } else if was_in && !in_range && !rng.on_exit.is_empty() {
                        res = self.execute_tasks(&rng.on_exit, &mut cb_ctx);
                    }
                    if res.is_ok() && (in_range || rng.trigger_clamped_change) && !rng.on_change.is_empty() {
                        res = self.execute_tasks(&rng.on_change, &mut cb_ctx);
                    }
                }
            }
        }
        self.watch_depth = self.watch_depth.saturating_sub(1);
        res
    }

    pub fn modify_elation_points(&mut self, value: f64, is_set: bool) -> Result<(), String> {
        let old_val = self.elation_points;
        let trunc_val = if value >= 0.0 {
            (value + 1e-9).floor()
        } else {
            (value - 1e-9).ceil()
        };
        let new_val = if is_set {
            trunc_val.max(0.0)
        } else {
            (old_val + trunc_val).max(0.0)
        };
        let actual_delta = new_val - old_val;
        self.elation_points = new_val;
        self.check_elation_point_changes(old_val, new_val, actual_delta)
    }

    pub fn check_elation_point_changes(
        &mut self,
        old_val: f64,
        new_val: f64,
        delta: f64,
    ) -> Result<(), String> {
        if !self.modifier_engine.has_epc_watchers() || self.watch_depth >= 8 {
            return Ok(());
        }
        self.watch_depth += 1;
        let uids = self.modifier_engine.epc_watcher_uids();
        let mut res = Ok(());
        for uid in uids {
            if res.is_err() {
                break;
            }
            let Some((owner_id, caster_id, mod_name, ability_name)) = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| {
                    (
                        m.owner_id.clone(),
                        m.caster_id.clone(),
                        m.name.clone(),
                        m.ability_name.clone(),
                    )
                })
            else {
                continue;
            };
            let epc_list = match self.bundle.lookup_modifier(&mod_name, &ability_name) {
                Some(def) if !def.on_elation_point_change.is_empty() => {
                    def.on_elation_point_change.clone()
                }
                _ => continue,
            };
            for (r_idx, rng) in epc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                cb_ctx.modifier_owner_id = Some(owner_id.clone());
                cb_ctx.modifier_uid = Some(uid);
                cb_ctx.param_entity_id = Some(owner_id.clone());
                cb_ctx.change_value = delta;
                cb_ctx.change_raw_delta = delta;
                cb_ctx.change_clamped_add = delta;
                let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                let now_in = new_val >= lo - 1e-9 && new_val <= hi + 1e-9;
                let default_was_in = old_val >= lo - 1e-9 && old_val <= hi + 1e-9;
                let key = ("epc".to_string(), 0, r_idx);
                let was_in = self
                    .modifier_engine
                    .get_modifier(uid)
                    .and_then(|m| m.range_states.get(&key).copied())
                    .unwrap_or(default_was_in);
                if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                    m.range_states.insert(key, now_in);
                }
                if now_in && !was_in && !rng.on_enter.is_empty() {
                    res = self.execute_tasks(&rng.on_enter, &mut cb_ctx);
                }
                if res.is_ok() && now_in && !rng.on_change.is_empty() {
                    res = self.execute_tasks(&rng.on_change, &mut cb_ctx);
                }
                if res.is_ok() && !now_in && was_in && !rng.on_exit.is_empty() {
                    res = self.execute_tasks(&rng.on_exit, &mut cb_ctx);
                }
            }
        }
        self.watch_depth = self.watch_depth.saturating_sub(1);
        res
    }

}
