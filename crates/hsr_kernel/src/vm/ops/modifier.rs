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

const RANGE_KEY_APC: u8 = 0;
const RANGE_KEY_DVC: u8 = 1;
const RANGE_KEY_EPC: u8 = 2;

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
        let cur_turn_id = self.current_turn_id;
        let mut parent_ab = String::new();
        let mut parent_dyn: Option<FxHashMap<i32, f64>> = None;
        if let Some(puid) = ctx.modifier_uid {
            if let Some(pm) = self.modifier_engine.get_modifier(puid) {
                if !pm.dynamic_values.is_empty() {
                    parent_dyn = Some(pm.dynamic_values.clone());
                }
                if ctx.ability_name.is_empty() && !pm.ability_name.is_empty() {
                    parent_ab = pm.ability_name.clone();
                }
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
        let is_virtual_owner = owner_id == "__LEVEL__" || owner_id == "__LIGHT_TEAM__";
        let old_max = if is_virtual_owner {
            0.0
        } else {
            self.calculate_entity_stat(owner_id, StatType::MaxHpPercent, false, None)
        };
        let equip_dyns = &self.equip_dynamics;
        let entity_dyns = &self.entity_dynamics;
        let master_ref = master_opt.as_deref();
        let cur_turn_ent = self.current_turn_entity.as_deref();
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
                current_turn_entity: cur_turn_ent,
                current_turn_id: cur_turn_id,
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
                self.bundle.lookup_instance_modifier(
                    m.def_id,
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                )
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
            if !is_virtual_owner {
                self.sync_entity_hp_after_max_hp_change(owner_id, old_max, false);
            }
            let (has_dirty_hp, spd_ov, has_base_speed, has_res_delta) = self
                .modifier_engine
                .get_modifier(out.uid)
                .map(|m| {
                    if m.properties.is_empty() {
                        (false, None, false, false)
                    } else {
                        (
                            m.properties.contains_key("DirtyHPRatio"),
                            m.properties.get("SpeedOverride").copied(),
                            m.properties.contains_key("BaseSpeed"),
                            m.properties.keys().any(|k| {
                                crate::vm::modifier_engine::element_resistance_delta_prop(k)
                                    .is_some()
                            }),
                        )
                    }
                })
                .unwrap_or((false, None, false, false));
            if has_dirty_hp {
                self.recompute_dirty_hp_ratio(owner_id)?;
            }
            if let Some(spd_ov) = spd_ov {
                self.apply_speed_override_side_effect(owner_id, spd_ov);
            }
            if has_base_speed {
                self.recompute_countdown_base_speed(owner_id);
            }
            if has_res_delta {
                self.recompute_entity_damage_res(owner_id);
            }
            let has_add_ev = out.is_new
                && !out.replaced_existing
                && (self
                    .modifier_engine
                    .has_event_listeners("OnModifierAdd", Some(owner_id))
                    || self
                        .modifier_engine
                        .has_event_listeners("OnListenModifierAdd", None));
            let has_stack_ev = self
                .modifier_engine
                .has_event_listeners("OnModifierOnStack", Some(owner_id))
                || self
                    .modifier_engine
                    .has_event_listeners("OnListenModifierOnStack", None);
            let has_any_add_suc = self
                .modifier_engine
                .has_event_listeners("OnAddModifierSuc", None);
            let trace_on = self.diag.trace_enabled;
            if trace_on || has_add_ev || has_stack_ev || has_any_add_suc {
                let lc_info = self.modifier_engine.get_modifier(out.uid).and_then(|m| {
                    let is_debuff_trace = trace_on && m.status_type == "Debuff";
                    let has_add_suc = has_any_add_suc
                        && !m.caster_id.is_empty()
                        && self
                            .modifier_engine
                            .has_event_listeners("OnAddModifierSuc", Some(&m.caster_id));
                    if !(is_debuff_trace || has_add_ev || has_stack_ev || has_add_suc) {
                        return None;
                    }
                    Some((
                        is_debuff_trace,
                        has_add_ev || has_stack_ev || has_add_suc,
                        m.name.clone(),
                        if has_add_ev || has_stack_ev || has_add_suc {
                            m.behavior_flags.iter().cloned().collect::<Vec<_>>()
                        } else {
                            Vec::new()
                        },
                        m.status_type.clone(),
                        m.caster_id.clone(),
                    ))
                });
                if let Some((is_debuff_trace, need_dispatch, m_name, m_flags, m_status, m_caster)) =
                    lc_info
                {
                    if is_debuff_trace {
                        self.diag.debuff_stack_diag.push((
                            self.current_av,
                            owner_id.to_string(),
                            m_name.clone(),
                            m_caster.clone(),
                        ));
                    }
                    if need_dispatch {
                        let mut lc_ctx = ExecutionContext::new(&m_caster, &ctx.ability_name);
                        lc_ctx.param_entity_id = Some(owner_id.to_string());
                        lc_ctx.param_entity2_id = Some(m_caster.clone());
                        lc_ctx.callback_modifier_name = m_name;
                        lc_ctx.callback_behavior_flags = m_flags;
                        lc_ctx.callback_status_type = m_status;
                        lc_ctx.callback_modifier_uid = Some(out.uid);
                        if out.is_new && !out.replaced_existing {
                            self.dispatch_event_ex(
                                "OnModifierAdd",
                                Some(owner_id),
                                None,
                                &mut lc_ctx,
                            )?;
                            self.dispatch_event_ex(
                                "OnListenModifierAdd",
                                None,
                                None,
                                &mut lc_ctx,
                            )?;
                        }
                        self.dispatch_event_ex(
                            "OnModifierOnStack",
                            Some(owner_id),
                            Some(out.uid),
                            &mut lc_ctx,
                        )?;
                        self.dispatch_event_ex(
                            "OnListenModifierOnStack",
                            None,
                            Some(out.uid),
                            &mut lc_ctx,
                        )?;
                        if !m_caster.is_empty() {
                            self.dispatch_event_ex(
                                "OnAddModifierSuc",
                                Some(&m_caster),
                                Some(out.uid),
                                &mut lc_ctx,
                            )?;
                        }
                    }
                }
            }
            if !self.dirty_apc_entities.contains(owner_id)
                && self.modifier_engine.has_apc_watcher_for_owner(owner_id)
            {
                self.dirty_apc_entities.insert(owner_id.to_string());
            }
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
        let has_listen_rem = self
            .modifier_engine
            .has_event_listeners("OnListenModifierRemove", None);
        let has_any_rem = self
            .modifier_engine
            .has_event_listeners("OnModifierRemove", None);
        let Some((
            owner_id,
            caster_id,
            mod_name,
            ab_name,
            flags,
            is_single_block,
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
            on_destroy_tasks,
            need_rem_event,
            removed_echo_pt,
        )) = self.modifier_engine.get_modifier(uid).and_then(|m| {
            if m.destroyed || m.stats_detached {
                return None;
            }
            let need_rem = has_listen_rem
                || (has_any_rem
                    && self
                        .modifier_engine
                        .has_event_listeners("OnModifierRemove", Some(&m.owner_id)));
            let need_raw_multi = self.oracle.v2_modifier_oracle_enabled;
            let on_destroy_tasks: Vec<(
                std::sync::Arc<[crate::vm::ir::CompiledTask]>,
                Option<std::sync::Arc<[Value]>>,
            )> = self
                .bundle
                .lookup_instance_modifier(
                    m.def_id,
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                )
                .and_then(|def| def.callbacks_by_event.get("OnDestroy"))
                .map(|cbs| {
                    cbs.iter()
                        .map(|c| {
                            let raw = if need_raw_multi && c.tasks.len() >= 2 {
                                Some(std::sync::Arc::clone(&c.tasks))
                            } else {
                                None
                            };
                            (std::sync::Arc::clone(&c.compiled_tasks), raw)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let removed_echo_pt = if m.behavior_flags.contains("ElationEchoPoint") {
                let echo_hash = dotnet_hash("ElationEchoPoint");
                m.dynamic_values
                    .get(&echo_hash)
                    .copied()
                    .or_else(|| m.properties.get("ElationEchoPoint").copied())
                    .unwrap_or(0.0)
                    .max(0.0)
            } else {
                0.0
            };
            Some((
                m.owner_id.clone(),
                m.caster_id.clone(),
                m.name.clone(),
                m.ability_name.clone(),
                if need_rem {
                    m.behavior_flags.iter().cloned().collect::<Vec<_>>()
                } else {
                    Vec::new()
                },
                m.behavior_flags.contains("SingleBlock"),
                if need_rem {
                    m.status_type.clone()
                } else {
                    String::new()
                },
                if m.sub_modifier_links.is_empty() {
                    Vec::new()
                } else {
                    m.sub_modifier_links
                        .iter()
                        .map(|(_, _, cuid)| *cuid)
                        .collect::<Vec<_>>()
                },
                m.attached_departed,
                if m.attached_departed_targets.is_empty() {
                    Vec::new()
                } else {
                    m.attached_departed_targets.iter().cloned().collect::<Vec<_>>()
                },
                m.attached_unselectable,
                if m.attached_unselectable_targets.is_empty() {
                    Vec::new()
                } else {
                    m.attached_unselectable_targets
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                },
                m.attached_unselectable_team_entries.clone(),
                m.enabled_negative_hp,
                if m.enabled_negative_hp_targets.is_empty() {
                    Vec::new()
                } else {
                    m.enabled_negative_hp_targets.iter().cloned().collect::<Vec<_>>()
                },
                m.applied_lock_action_delay,
                if m.stacked_weaknesses.is_empty() {
                    Vec::new()
                } else {
                    m.stacked_weaknesses.keys().cloned().collect::<Vec<_>>()
                },
                if m.weak_resistance_deltas.is_empty() {
                    Vec::new()
                } else {
                    m.weak_resistance_deltas.keys().cloned().collect::<Vec<_>>()
                },
                if m.stacked_status_resistance.is_empty() {
                    Vec::new()
                } else {
                    m.stacked_status_resistance.keys().cloned().collect::<Vec<_>>()
                },
                m.shield_value > 0.0,
                !m.properties.is_empty()
                    && m.properties.keys().any(|k| {
                        crate::vm::modifier_engine::element_resistance_delta_prop(k).is_some()
                    }),
                m.stacked_red_stance,
                if m.attached_blocked_commands.is_empty() {
                    Vec::new()
                } else {
                    m.attached_blocked_commands.keys().cloned().collect::<Vec<_>>()
                },
                on_destroy_tasks,
                need_rem,
                removed_echo_pt,
            ))
        })
        else {
            return Ok(());
        };
        if !on_destroy_tasks.is_empty() {
            let custom_strings = self
                .modifier_engine
                .get_modifier_mut_preserving_flags(uid)
                .map(|m| {
                    m.stats_detached = true;
                    m.custom_strings.clone()
                })
                .unwrap_or_default();
            let mut d_ctx = ExecutionContext::new(&caster_id, &ab_name);
            d_ctx.modifier_owner_id = Some(owner_id.clone());
            d_ctx.modifier_uid = Some(uid);
            d_ctx.custom_strings = custom_strings;
            for (ctasks, raw_opt) in on_destroy_tasks {
                if let Some(raw) = raw_opt {
                    self.execute_tasks(&raw, &mut d_ctx)?;
                } else {
                    self.execute_compiled_tasks(&ctasks, &mut d_ctx)?;
                }
            }
        }
        for child_uid in child_uids {
            if child_uid != uid {
                self.destroy_modifier_with_lifecycle(child_uid)?;
            }
        }
        // Cascade AdditionConfig.DependencyOnRemove via full lifecycle so OnDestroy,
        // damage_res/weakness recomputation, and OnModifierRemove run on dependent modifiers.
        if !self
            .modifier_engine
            .has_other_active_modifier(&owner_id, &mod_name, uid, true)
        {
            let dep_uids = self
                .modifier_engine
                .collect_dependency_on_remove_uids(&owner_id, &mod_name, uid, true);
            for du in dep_uids {
                self.destroy_modifier_with_lifecycle(du)?;
            }
        }
        let (had_dirty_hp, had_base_speed, saved_single_block_tdr) = self
            .modifier_engine
            .get_modifier(uid)
            .map(|m| {
                (
                    m.properties.contains_key("DirtyHPRatio"),
                    m.properties.contains_key("BaseSpeed"),
                    m.saved_toughness_dmg_reduction,
                )
            })
            .unwrap_or((false, false, None));
        let is_virtual_owner = owner_id == "__LEVEL__" || owner_id == "__LIGHT_TEAM__";
        let old_max = if is_virtual_owner {
            0.0
        } else {
            self.calculate_entity_stat(&owner_id, StatType::MaxHpPercent, false, None)
        };
        self.modifier_engine.destroy_modifier(&self.bundle, uid);
        if owner_id != "__LEVEL__" && is_single_block {
            let has_other_lock = self
                .modifier_engine
                .owner_modifier_uids_slice(&owner_id, None)
                .iter()
                .any(|&u| {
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
        if self.entities.iter().any(|e| !e.locked_hp_thresholds.is_empty()) {
            let mod_lock_key = format!("__lock_hp_mod_{}", uid);
            for e in &mut self.entities {
                if !e.locked_hp_thresholds.is_empty() {
                    e.locked_hp_thresholds.remove(&mod_lock_key);
                }
            }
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
                    self.mark_views_dirty();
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
                .owner_modifier_uids_slice(&owner_id, None)
                .iter()
                .any(|&luid| {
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
        if !is_virtual_owner {
            self.sync_entity_hp_after_max_hp_change(&owner_id, old_max, true);
        }
        if need_rem_event {
            let mut rem_ctx = ExecutionContext::new(&caster_id, &ab_name);
            rem_ctx.param_entity_id = Some(owner_id.clone());
            rem_ctx.param_entity2_id = Some(caster_id);
            rem_ctx.callback_modifier_name = mod_name;
            rem_ctx.callback_behavior_flags = flags;
            rem_ctx.callback_status_type = status_type;
            rem_ctx.callback_modifier_uid = Some(uid);
            self.dispatch_event_ex("OnModifierRemove", Some(&owner_id), None, &mut rem_ctx)?;
            self.dispatch_event_ex("OnListenModifierRemove", None, None, &mut rem_ctx)?;
        }
        if removed_echo_pt > 0.0
            && self
                .modifier_engine
                .has_event_listeners("OnListenElationEchoPointBuffRemove", None)
        {
            let mut echo_ctx = ExecutionContext::new(&owner_id, &ab_name);
            echo_ctx.param_entity_id = Some(owner_id.clone());
            echo_ctx.change_value = removed_echo_pt;
            self.dispatch_event(
                "OnListenElationEchoPointBuffRemove",
                None,
                &mut echo_ctx,
            )?;
        }
        self.check_property_changes(Some(&owner_id))?;
        Ok(())
    }

    pub fn tick_life_step_with_lifecycle(
        &mut self,
        moment: &str,
        actor_id: &str,
    ) -> Result<(), String> {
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
            .owner_modifier_uids_slice(entity_id, None)
            .iter()
            .any(|&uid| {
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
        self.mark_views_dirty();
    }

    /// Recompute an entity's elemental `damage_res` from its base `damage_res`,
    /// all active modifiers' `weak_resistance_deltas`, and owner `*ResistanceDelta` properties.
    #[inline(never)]
    pub fn recompute_dirty_hp_ratio(&mut self, owner_id: &str) -> Result<(), String> {
        let Some((is_enemy, is_infinite_hp, old_hp)) = self
            .get_entity(owner_id)
            .map(|e| (e.is_enemy, e.is_infinite_hp, e.current_hp))
        else {
            return Ok(());
        };
        if is_enemy && is_infinite_hp {
            // Training dummies ignore Elation debt / DirtyHPRatio max-HP clamping.
            return Ok(());
        }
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
        let Some((owner_id, caster_id, ability_name, dvc_list)) = self
            .modifier_engine
            .get_modifier(uid)
            .and_then(|m| {
                let def = self.bundle.lookup_instance_modifier(
                    m.def_id,
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                )?;
                if def.on_dynamic_value_change.is_empty() {
                    return None;
                }
                Some((
                    m.owner_id.clone(),
                    m.caster_id.clone(),
                    m.ability_name.clone(),
                    std::sync::Arc::clone(&def.on_dynamic_value_change),
                ))
            })
        else {
            return Ok(());
        };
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
                if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                    m.range_states
                        .insert((RANGE_KEY_DVC, w_idx, r_idx), in_range);
                }
                if in_range && !rng.compiled_on_enter.is_empty() {
                    self.execute_compiled_tasks(&rng.compiled_on_enter, &mut cb_ctx)?;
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
            let target_count = sub_targets.len();
            for (idx, stid) in sub_targets.into_iter().enumerate() {
                let dyn_map = if idx + 1 == target_count {
                    std::mem::take(&mut sub_dyn)
                } else {
                    sub_dyn.clone()
                };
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
                    dyn_map,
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
        let need_raw_multi = self.oracle.v2_modifier_oracle_enabled;
        let Some((first_task, extra_tasks)) = self.modifier_engine.get_modifier(uid).and_then(|m| {
            let def = self.bundle.lookup_instance_modifier(
                m.def_id,
                &m.name,
                &m.reference_mod_name,
                &m.ability_name,
            )?;
            let cbs = def.callbacks_by_event.get(event_name)?;
            let (first, rest) = cbs.split_first()?;
            let first_pair = (
                std::sync::Arc::clone(&first.compiled_tasks),
                if need_raw_multi && first.tasks.len() >= 2 {
                    Some(std::sync::Arc::clone(&first.tasks))
                } else {
                    None
                },
            );
            let extra = if rest.is_empty() {
                Vec::new()
            } else {
                rest.iter()
                    .map(|c| {
                        (
                            std::sync::Arc::clone(&c.compiled_tasks),
                            if need_raw_multi && c.tasks.len() >= 2 {
                                Some(std::sync::Arc::clone(&c.tasks))
                            } else {
                                None
                            },
                        )
                    })
                    .collect()
            };
            Some((first_pair, extra))
        }) else {
            return Ok(());
        };
        if let Some(raw) = first_task.1 {
            self.execute_tasks(&raw, ctx)?;
        } else {
            self.execute_compiled_tasks(&first_task.0, ctx)?;
        }
        for (ctasks, raw_opt) in extra_tasks {
            if let Some(raw) = raw_opt {
                self.execute_tasks(&raw, ctx)?;
            } else {
                self.execute_compiled_tasks(&ctasks, ctx)?;
            }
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
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.range_states.insert((RANGE_KEY_APC, w_idx, r_idx), in_range);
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
                    if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                        m.range_states.insert((RANGE_KEY_DVC, w_idx, r_idx), in_range);
                    }
                }
            }
        }
    }

    /// Check `OnAbilityPropertyChange` watchers when stats change (defers while `apc_defer_depth > 0`).
    pub fn check_property_changes(&mut self, changed_owner: Option<&str>) -> Result<(), String> {
        if self.apc_defer_depth > 0 {
            if let Some(co) = changed_owner {
                if !self.dirty_apc_entities.contains(co) {
                    self.dirty_apc_entities.insert(co.to_string());
                }
            } else {
                for e in &self.entities {
                    if !self.dirty_apc_entities.contains(&e.name) {
                        self.dirty_apc_entities.insert(e.name.clone());
                    }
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

    pub fn notify_clamped_property_change(
        &mut self,
        owner: &str,
        property: &str,
        raw_delta: f64,
    ) -> Result<(), String> {
        if raw_delta.abs() >= 1e-9 {
            *self
                .pending_clamped_prop_deltas
                .entry((owner.to_string(), property.to_string()))
                .or_insert(0.0) += raw_delta;
        }
        self.check_property_changes(Some(owner))
    }

    pub(crate) fn check_property_changes_immediate(&mut self, changed_owner: Option<&str>) -> Result<(), String> {
        if !self.modifier_engine.has_apc_watchers() || self.watch_depth >= 8 {
            return Ok(());
        }
        let clamped_deltas: FxHashMap<(String, String), f64> =
            if self.pending_clamped_prop_deltas.is_empty() {
                FxHashMap::default()
            } else if let Some(co) = changed_owner {
                let mut extracted = FxHashMap::default();
                let keys: Vec<(String, String)> = self
                    .pending_clamped_prop_deltas
                    .keys()
                    .filter(|k| k.0 == co)
                    .cloned()
                    .collect();
                for k in keys {
                    if let Some(v) = self.pending_clamped_prop_deltas.remove(&k) {
                        extracted.insert(k, v);
                    }
                }
                extracted
            } else {
                std::mem::take(&mut self.pending_clamped_prop_deltas)
            };
        let slice = match changed_owner {
            Some(co) => {
                if !self.modifier_engine.has_apc_watcher_for_owner(co) {
                    return Ok(());
                }
                self.modifier_engine.apc_watcher_slice_for_owner(co)
            }
            None => self.modifier_engine.apc_watcher_slice(),
        };
        let mut first_uid: Option<u64> = None;
        let mut extra_uids: Vec<u64> = Vec::new();
        for &uid in slice {
            if let Some(m) = self.modifier_engine.get_modifier(uid) {
                if changed_owner.is_some_and(|co| co != m.owner_id) {
                    continue;
                }
                if first_uid.is_none() {
                    first_uid = Some(uid);
                } else {
                    extra_uids.push(uid);
                }
            }
        }
        let Some(f_uid) = first_uid else {
            return Ok(());
        };
        self.watch_depth += 1;
        let mut res = Ok(());
        for uid in std::iter::once(f_uid).chain(extra_uids) {
            if res.is_err() {
                break;
            }
            let (owner_id, apc_list) = {
                let Some(m) = self.modifier_engine.get_modifier(uid) else {
                    continue;
                };
                match self.bundle.lookup_instance_modifier(
                    m.def_id,
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                ) {
                    Some(def) if !def.on_property_change.is_empty() => {
                        (m.owner_id.clone(), std::sync::Arc::clone(&def.on_property_change))
                    }
                    _ => continue,
                }
            };
            let mut cached_meta: Option<(String, String)> = None;
            for (w_idx, watch) in apc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                let cur_val = self.read_property_mut(&owner_id, &watch.property);
                let prev_opt = self.last_apc_val.insert((uid, w_idx), cur_val);
                let clamped_raw_delta = if clamped_deltas.is_empty() {
                    None
                } else {
                    clamped_deltas
                        .get(&(owner_id.clone(), watch.property.clone()))
                        .copied()
                };
                let val_changed = prev_opt.is_none_or(|pv| (pv - cur_val).abs() >= 1e-9);
                let has_clamped_delta = clamped_raw_delta.is_some_and(|rd| rd.abs() >= 1e-9);
                if !val_changed && !has_clamped_delta {
                    continue;
                }
                let clamped_delta = cur_val - prev_opt.unwrap_or(cur_val);
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    if res.is_err() {
                        break;
                    }
                    if !val_changed && !rng.trigger_clamped_change {
                        continue;
                    }
                    let key = (RANGE_KEY_APC, w_idx, r_idx);
                    if let (Some(lo), Some(hi)) = (rng.min.as_fixed(), rng.max.as_fixed()) {
                        let in_range = rng.contains(cur_val, lo, hi);
                        let was_in = self
                            .modifier_engine
                            .get_modifier_mut_preserving_flags(uid)
                            .and_then(|m| m.range_states.insert(key, in_range))
                            .unwrap_or(false);
                        let fire_enter = val_changed && !was_in && in_range && !rng.on_enter.is_empty();
                        let fire_exit = val_changed && !fire_enter && was_in && !in_range && !rng.on_exit.is_empty();
                        let fire_change = ((val_changed && in_range)
                            || (rng.trigger_clamped_change && (val_changed || has_clamped_delta)))
                            && !rng.on_change.is_empty();
                        if !(fire_enter || fire_exit || fire_change) {
                            continue;
                        }
                        let (caster_id, ability_name) = cached_meta.get_or_insert_with(|| {
                            self.modifier_engine
                                .get_modifier(uid)
                                .map(|m| (m.caster_id.clone(), m.ability_name.clone()))
                                .unwrap_or_default()
                        });
                        let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                        cb_ctx.modifier_owner_id = Some(owner_id.clone());
                        cb_ctx.modifier_uid = Some(uid);
                        cb_ctx.param_entity_id = Some(owner_id.clone());
                        let raw_delta = clamped_raw_delta.unwrap_or(clamped_delta);
                        cb_ctx.change_value = clamped_delta;
                        cb_ctx.change_raw_delta = raw_delta;
                        cb_ctx.change_clamped_add = (raw_delta - clamped_delta).max(0.0);
                        cb_ctx.stack_property_force_refresh = true;
                        if fire_enter {
                            res = self.execute_compiled_tasks(&rng.compiled_on_enter, &mut cb_ctx);
                        } else if fire_exit {
                            res = self.execute_compiled_tasks(&rng.compiled_on_exit, &mut cb_ctx);
                        }
                        if res.is_ok() && fire_change {
                            res = self.execute_compiled_tasks(&rng.compiled_on_change, &mut cb_ctx);
                        }
                    } else {
                        let (caster_id, ability_name) = cached_meta.get_or_insert_with(|| {
                            self.modifier_engine
                                .get_modifier(uid)
                                .map(|m| (m.caster_id.clone(), m.ability_name.clone()))
                                .unwrap_or_default()
                        });
                        let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                        cb_ctx.modifier_owner_id = Some(owner_id.clone());
                        cb_ctx.modifier_uid = Some(uid);
                        cb_ctx.param_entity_id = Some(owner_id.clone());
                        let raw_delta = clamped_raw_delta.unwrap_or(clamped_delta);
                        cb_ctx.change_value = clamped_delta;
                        cb_ctx.change_raw_delta = raw_delta;
                        cb_ctx.change_clamped_add = (raw_delta - clamped_delta).max(0.0);
                        cb_ctx.stack_property_force_refresh = true;
                        let lo = rng.min.eval(|h| self.resolve_hash_value(h, &cb_ctx), -1e18);
                        let hi = rng.max.eval(|h| self.resolve_hash_value(h, &cb_ctx), 1e18);
                        let in_range = rng.contains(cur_val, lo, hi);
                        let was_in = self
                            .modifier_engine
                            .get_modifier_mut_preserving_flags(uid)
                            .and_then(|m| m.range_states.insert(key, in_range))
                            .unwrap_or(false);
                        if val_changed && !was_in && in_range && !rng.compiled_on_enter.is_empty() {
                            res = self.execute_compiled_tasks(&rng.compiled_on_enter, &mut cb_ctx);
                        } else if val_changed && was_in && !in_range && !rng.compiled_on_exit.is_empty() {
                            res = self.execute_compiled_tasks(&rng.compiled_on_exit, &mut cb_ctx);
                        }
                        if res.is_ok()
                            && ((val_changed && in_range)
                                || (rng.trigger_clamped_change && (val_changed || has_clamped_delta)))
                            && !rng.compiled_on_change.is_empty()
                        {
                            res = self.execute_compiled_tasks(&rng.compiled_on_change, &mut cb_ctx);
                        }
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
        let mut first_uid: Option<u64> = None;
        let mut extra_uids: Vec<u64> = Vec::new();
        if let Some(u) = mod_uid {
            if let Some(m) = self.modifier_engine.get_modifier(u) {
                if let Some(def) = self.bundle.lookup_instance_modifier(
                    m.def_id,
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                ) {
                    let has_match = def.on_dynamic_value_change.iter().any(|w| {
                        w.key_hash == key_hash
                            && target_entity.is_none_or(|te| {
                                let expected = if w.scope_is_caster {
                                    m.caster_id.as_str()
                                } else {
                                    m.owner_id.as_str()
                                };
                                expected == te
                            })
                    });
                    if has_match {
                        first_uid = Some(u);
                    }
                }
            }
        } else {
            if !self.modifier_engine.has_dvc_watcher_for_key(key_hash) {
                return Ok(());
            }
            for &uid in self.modifier_engine.dvc_watcher_slice_for_key(key_hash) {
                if let Some(m) = self.modifier_engine.get_modifier(uid) {
                    if let Some(def) = self.bundle.lookup_instance_modifier(
                        m.def_id,
                        &m.name,
                        &m.reference_mod_name,
                        &m.ability_name,
                    ) {
                        let has_match = def.on_dynamic_value_change.iter().any(|w| {
                            w.key_hash == key_hash
                                && target_entity.is_none_or(|te| {
                                    let expected = if w.scope_is_caster {
                                        m.caster_id.as_str()
                                    } else {
                                        m.owner_id.as_str()
                                    };
                                    expected == te
                                })
                        });
                        if has_match {
                            if first_uid.is_none() {
                                first_uid = Some(uid);
                            } else {
                                extra_uids.push(uid);
                            }
                        }
                    }
                }
            }
        }
        let Some(f_uid) = first_uid else {
            return Ok(());
        };
        self.watch_depth += 1;
        let mut res = Ok(());
        let delta = new_val - old_val;
        for uid in std::iter::once(f_uid).chain(extra_uids) {
            if res.is_err() {
                break;
            }
            let dvc_list = {
                let Some(m) = self.modifier_engine.get_modifier(uid) else {
                    continue;
                };
                match self.bundle.lookup_instance_modifier(
                    m.def_id,
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                ) {
                    Some(def) if !def.on_dynamic_value_change.is_empty() => {
                        std::sync::Arc::clone(&def.on_dynamic_value_change)
                    }
                    _ => continue,
                }
            };
            let mut cached_meta: Option<(String, String, String)> = None;
            for (w_idx, watch) in dvc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                if watch.key_hash != key_hash {
                    continue;
                }
                if let Some(te) = target_entity {
                    let matches = self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                        let expected = if watch.scope_is_caster {
                            m.caster_id.as_str()
                        } else {
                            m.owner_id.as_str()
                        };
                        expected == te
                    });
                    if !matches {
                        continue;
                    }
                }
                for (r_idx, rng) in watch.ranges.iter().enumerate() {
                    if res.is_err() {
                        break;
                    }
                    let key = (RANGE_KEY_DVC, w_idx, r_idx);
                    if let (Some(lo), Some(hi)) = (rng.min.as_fixed(), rng.max.as_fixed()) {
                        let in_range = rng.contains(new_val, lo, hi);
                        let was_in = self
                            .modifier_engine
                            .get_modifier_mut_preserving_flags(uid)
                            .and_then(|m| m.range_states.insert(key, in_range))
                            .unwrap_or(false);
                        let fire_enter = !was_in && in_range && !rng.on_enter.is_empty();
                        let fire_exit = !fire_enter && was_in && !in_range && !rng.on_exit.is_empty();
                        let fire_change = (in_range || rng.trigger_clamped_change) && !rng.on_change.is_empty();
                        if !(fire_enter || fire_exit || fire_change) {
                            continue;
                        }
                        let (owner_id, caster_id, ability_name) = cached_meta.get_or_insert_with(|| {
                            self.modifier_engine
                                .get_modifier(uid)
                                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.ability_name.clone()))
                                .unwrap_or_default()
                        });
                        let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                        cb_ctx.modifier_owner_id = Some(owner_id.clone());
                        cb_ctx.modifier_uid = Some(uid);
                        cb_ctx.param_entity_id = Some(owner_id.clone());
                        cb_ctx.change_value = delta;
                        cb_ctx.change_raw_delta = delta;
                        cb_ctx.change_clamped_add = delta;
                        if fire_enter {
                            res = self.execute_compiled_tasks(&rng.compiled_on_enter, &mut cb_ctx);
                        } else if fire_exit {
                            res = self.execute_compiled_tasks(&rng.compiled_on_exit, &mut cb_ctx);
                        }
                        if res.is_ok() && fire_change {
                            res = self.execute_compiled_tasks(&rng.compiled_on_change, &mut cb_ctx);
                        }
                    } else {
                        let (owner_id, caster_id, ability_name) = cached_meta.get_or_insert_with(|| {
                            self.modifier_engine
                                .get_modifier(uid)
                                .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.ability_name.clone()))
                                .unwrap_or_default()
                        });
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
                        let was_in = self
                            .modifier_engine
                            .get_modifier_mut_preserving_flags(uid)
                            .and_then(|m| m.range_states.insert(key, in_range))
                            .unwrap_or(false);
                        if !was_in && in_range && !rng.compiled_on_enter.is_empty() {
                            res = self.execute_compiled_tasks(&rng.compiled_on_enter, &mut cb_ctx);
                        } else if was_in && !in_range && !rng.compiled_on_exit.is_empty() {
                            res = self.execute_compiled_tasks(&rng.compiled_on_exit, &mut cb_ctx);
                        }
                        if res.is_ok() && (in_range || rng.trigger_clamped_change) && !rng.compiled_on_change.is_empty() {
                            res = self.execute_compiled_tasks(&rng.compiled_on_change, &mut cb_ctx);
                        }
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
        let mut first_uid: Option<u64> = None;
        let mut extra_uids: Vec<u64> = Vec::new();
        for &uid in self.modifier_engine.epc_watcher_slice() {
            if self.modifier_engine.get_modifier(uid).is_some() {
                if first_uid.is_none() {
                    first_uid = Some(uid);
                } else {
                    extra_uids.push(uid);
                }
            }
        }
        let Some(f_uid) = first_uid else {
            return Ok(());
        };
        self.watch_depth += 1;
        let mut res = Ok(());
        for uid in std::iter::once(f_uid).chain(extra_uids) {
            if res.is_err() {
                break;
            }
            let epc_list = {
                let Some(m) = self.modifier_engine.get_modifier(uid) else {
                    continue;
                };
                match self.bundle.lookup_instance_modifier(
                    m.def_id,
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                ) {
                    Some(def) if !def.on_elation_point_change.is_empty() => {
                        std::sync::Arc::clone(&def.on_elation_point_change)
                    }
                    _ => continue,
                }
            };
            let mut cached_meta: Option<(String, String, String)> = None;
            for (r_idx, rng) in epc_list.iter().enumerate() {
                if res.is_err() {
                    break;
                }
                let key = (RANGE_KEY_EPC, 0, r_idx);
                if let (Some(lo), Some(hi)) = (rng.min.as_fixed(), rng.max.as_fixed()) {
                    let now_in = new_val >= lo - 1e-9 && new_val <= hi + 1e-9;
                    let default_was_in = old_val >= lo - 1e-9 && old_val <= hi + 1e-9;
                    let was_in = self
                        .modifier_engine
                        .get_modifier_mut_preserving_flags(uid)
                        .and_then(|m| m.range_states.insert(key, now_in))
                        .unwrap_or(default_was_in);
                    let fire_enter = now_in && !was_in && !rng.on_enter.is_empty();
                    let fire_change = now_in && !rng.on_change.is_empty();
                    let fire_exit = !now_in && was_in && !rng.on_exit.is_empty();
                    if !(fire_enter || fire_change || fire_exit) {
                        continue;
                    }
                    let (owner_id, caster_id, ability_name) = cached_meta.get_or_insert_with(|| {
                        self.modifier_engine
                            .get_modifier(uid)
                            .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.ability_name.clone()))
                            .unwrap_or_default()
                    });
                    let mut cb_ctx = ExecutionContext::new(caster_id.clone(), ability_name.clone());
                    cb_ctx.modifier_owner_id = Some(owner_id.clone());
                    cb_ctx.modifier_uid = Some(uid);
                    cb_ctx.param_entity_id = Some(owner_id.clone());
                    cb_ctx.change_value = delta;
                    cb_ctx.change_raw_delta = delta;
                    cb_ctx.change_clamped_add = delta;
                    if fire_enter {
                        res = self.execute_compiled_tasks(&rng.compiled_on_enter, &mut cb_ctx);
                    }
                    if res.is_ok() && fire_change {
                        res = self.execute_compiled_tasks(&rng.compiled_on_change, &mut cb_ctx);
                    }
                    if res.is_ok() && fire_exit {
                        res = self.execute_compiled_tasks(&rng.compiled_on_exit, &mut cb_ctx);
                    }
                } else {
                    let (owner_id, caster_id, ability_name) = cached_meta.get_or_insert_with(|| {
                        self.modifier_engine
                            .get_modifier(uid)
                            .map(|m| (m.owner_id.clone(), m.caster_id.clone(), m.ability_name.clone()))
                            .unwrap_or_default()
                    });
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
                    let was_in = self
                        .modifier_engine
                        .get_modifier_mut_preserving_flags(uid)
                        .and_then(|m| m.range_states.insert(key, now_in))
                        .unwrap_or(default_was_in);
                    if now_in && !was_in && !rng.compiled_on_enter.is_empty() {
                        res = self.execute_compiled_tasks(&rng.compiled_on_enter, &mut cb_ctx);
                    }
                    if res.is_ok() && now_in && !rng.compiled_on_change.is_empty() {
                        res = self.execute_compiled_tasks(&rng.compiled_on_change, &mut cb_ctx);
                    }
                    if res.is_ok() && !now_in && was_in && !rng.compiled_on_exit.is_empty() {
                        res = self.execute_compiled_tasks(&rng.compiled_on_exit, &mut cb_ctx);
                    }
                }
            }
        }
        self.watch_depth = self.watch_depth.saturating_sub(1);
        res
    }


    pub(crate) fn exec_arm_remodifier(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let mname = str_val(map.get("ModifierName"));
        let mname_opt = if mname.is_empty() { None } else { Some(mname.as_str()) };
        let bf_filter: Vec<String> = map
            .get("BehaviorFlagFilter")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let pred_filter = map.get("PredicateFilter");
        if let Some(Value::Array(tl)) = map.get("TaskList") {
            for tid in targets {
                let uids = self.modifier_engine.get_owner_modifier_uids(&tid, mname_opt);
                for uid in uids {
                    let Some((mod_name, mod_flags, mod_status)) = self
                        .modifier_engine
                        .get_modifier(uid)
                        .filter(|m| !m.destroyed)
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
                    if !bf_filter.is_empty()
                        && !bf_filter.iter().any(|f| mod_flags.iter().any(|mf| mf == f))
                    {
                        continue;
                    }
                    let mut sub = ctx.clone();
                    sub.modifier_owner_id = Some(tid.clone());
                    sub.modifier_uid = Some(uid);
                    sub.param_entity_id = Some(tid.clone());
                    sub.callback_modifier_name = mod_name;
                    sub.callback_behavior_flags = mod_flags;
                    sub.callback_status_type = mod_status;
                    sub.callback_modifier_uid = Some(uid);
                    if let Some(pf) = pred_filter {
                        if !self.eval_filter_predicate(pf, &sub) {
                            continue;
                        }
                    }
                    self.execute_tasks(tl, &mut sub)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_add_modifier(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let ref_name = str_val(map.get("ReferenceModifierName"));
        let mut mod_name = resolve_custom_str(map.get("ModifierName"), ctx);
        if mod_name.is_empty() {
            mod_name = ref_name.clone();
        }
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let life_time = map
            .get("LifeTime")
            .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0));
        let count = map
            .get("Count")
            .or_else(|| map.get("LayerAddWhenStack"))
            .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0).round_ties_even() as i32);
        let max_layer = map
            .get("MaxLayer")
            .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0).round_ties_even() as i32);
        let is_layer_add = map.contains_key("LayerAddWhenStack");

        let mut resolved_dyn = FxHashMap::default();
        if let Some(Value::Object(dmap)) = map.get("DynamicValues") {
            for (dk, dv) in dmap {
                let dh = dk.parse::<i32>().unwrap_or_else(|_| dotnet_hash(dk));
                resolved_dyn.insert(dh, self.eval_dynamic_value(Some(dv), ctx, 0.0));
            }
        }
        let mut custom_strings = FxHashMap::default();
        if let Some(Value::Object(smap)) = map.get("DynamicStrings") {
            for (sk, sv) in smap {
                custom_strings.insert(sk.clone(), resolve_custom_str(Some(sv), ctx));
            }
        }

        let inherit = map.get("InheritCaster").and_then(Value::as_str).unwrap_or("");
        let alive_only = map.get("AliveOnly").and_then(Value::as_bool).unwrap_or(true);
        let chance_val = map
            .get("Chance")
            .map(|v| self.eval_dynamic_value(Some(v), ctx, 1.0));
        let has_success_tasks = map
            .get("SuccessTaskList")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let has_fail_tasks = map
            .get("FailTaskList")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        for tid in targets {
            if alive_only && tid != "__LEVEL__" && tid != "__LIGHT_TEAM__" {
                let alive = self.get_entity(&tid).is_some_and(|e| {
                    (e.current_hp > 0.0 || e.is_infinite_hp || e.in_servant_init)
                        && !e.vm_limbo_pending
                });
                if !alive {
                    continue;
                }
            }
            let prev_caster = if inherit == "TargetSelf" {
                Some(std::mem::replace(&mut ctx.caster_id, tid.clone()))
            } else if inherit == "CasterSelf" {
                ctx.modifier_owner_id
                    .clone()
                    .map(|oid| std::mem::replace(&mut ctx.caster_id, oid))
            } else {
                None
            };
            let mut hit_ok = true;
            let mut oracle_consumed = false;
            if let Some(c) = chance_val {
                if c <= 0.0 {
                    hit_ok = false;
                } else {
                    let caster_is_enemy = self.get_entity(&ctx.caster_id).map(|e| e.is_enemy);
                    let tgt_is_enemy = self.get_entity(&tid).map(|e| e.is_enemy);
                    if let (Some(c_enemy), Some(t_enemy)) = (caster_is_enemy, tgt_is_enemy) {
                        if c_enemy && !t_enemy {
                            if self.oracle.v2_modifier_oracle_enabled {
                                hit_ok = self.check_v2_modifier_oracle(&ctx.caster_id, &tid, &mod_name, &ctx.ability_name);
                                oracle_consumed = hit_ok;
                            } else {
                                let eff_res = self.calculate_entity_stat(&tid, StatType::EffectRes, false, None);
                                let atk_ehr = self
                                    .get_entity(&ctx.caster_id)
                                    .map(|e| e.base_effect_hit_rate)
                                    .unwrap_or(0.0);
                                if c * (1.0 + atk_ehr) * (1.0 - eff_res).max(0.0) < 0.5 {
                                    hit_ok = false;
                                }
                            }
                        } else if t_enemy {
                            let atk_ehr = self.calculate_entity_stat(&ctx.caster_id, StatType::Ehr, false, None);
                            let eff_res = self.calculate_entity_stat(&tid, StatType::EffectRes, false, None);
                            let eff_prob = c * (1.0 + atk_ehr) * (1.0 - eff_res).max(0.0);
                            if eff_prob <= 1e-9 {
                                hit_ok = false;
                            } else if eff_prob < 1.0 - 1e-9 {
                                if self.oracle.v2_modifier_oracle_enabled {
                                    hit_ok = self.check_v2_modifier_oracle(&ctx.caster_id, &tid, &mod_name, &ctx.ability_name);
                                    oracle_consumed = hit_ok;
                                } else if has_success_tasks || has_fail_tasks {
                                    hit_ok = eff_prob >= 0.5;
                                }
                            }
                        }
                    }
                }
            }
            let add_res = if hit_ok {
                self.add_modifier_with_lifecycle(
                    &tid,
                    &mod_name,
                    &ref_name,
                    life_time,
                    count,
                    max_layer,
                    is_layer_add,
                    None,
                    false,
                    resolved_dyn.clone(),
                    custom_strings.clone(),
                    ctx,
                )
            } else {
                Ok(None)
            };
            let add_caster = if prev_caster.is_some() {
                Some(std::mem::replace(&mut ctx.caster_id, prev_caster.unwrap()))
            } else {
                None
            };
            let succeeded = add_res?.is_some();
            if succeeded {
                if self.oracle.v2_modifier_oracle_enabled && !oracle_consumed {
                    let eff_c = add_caster.as_deref().unwrap_or(&ctx.caster_id);
                    if !self.oracle.v2_modifier_timeline.borrow().is_empty() {
                        self.consume_v2_mod_applied(eff_c, &tid, &mod_name);
                    } else {
                        let _ = self.check_v2_modifier_oracle(eff_c, &tid, &mod_name, &ctx.ability_name);
                    }
                }
                if let Some(Value::Array(st)) = map.get("SuccessTaskList") {
                    let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                    let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                    let saved_td = ctx.template_dynamics.clone();
                    let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                    let r = self.execute_tasks(st, ctx);
                    ctx.param_entity_id = prev_p1;
                    if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                    ctx.template_dynamics = saved_td;
                    if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                    r?;
                }
            } else if let Some(Value::Array(ft)) = map.get("FailTaskList") {
                let prev_p1 = std::mem::replace(&mut ctx.param_entity_id, Some(tid.clone()));
                let saved_ld = if ctx.local_dynamics.is_empty() { None } else { Some(ctx.local_dynamics.clone()) };
                let saved_td = ctx.template_dynamics.clone();
                let saved_cs = if ctx.custom_strings.is_empty() { None } else { Some(ctx.custom_strings.clone()) };
                let r = self.execute_tasks(ft, ctx);
                ctx.param_entity_id = prev_p1;
                if let Some(p) = saved_ld { ctx.local_dynamics = p; } else if !ctx.local_dynamics.is_empty() { ctx.local_dynamics.clear(); }
                ctx.template_dynamics = saved_td;
                if let Some(p) = saved_cs { ctx.custom_strings = p; } else if !ctx.custom_strings.is_empty() { ctx.custom_strings.clear(); }
                r?;
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_remove_modifier(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let mod_name = resolve_custom_str(map.get("ModifierName"), ctx);
        let only_caster = map
            .get("OnlyRemoveCasterAdded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let prev_limbo = self.include_limbo;
        let prev_phase_limbo = self.include_phase_limbo;
        self.include_limbo = true;
        self.include_phase_limbo = true;
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        self.include_limbo = prev_limbo;
        self.include_phase_limbo = prev_phase_limbo;
        if mod_name == "ParamModifier" {
            if let Some(cb_uid) = ctx.callback_modifier_uid {
                let should_destroy = self
                    .modifier_engine
                    .get_modifier(cb_uid)
                    .is_some_and(|m| {
                        (!map.contains_key("TargetType")
                            || targets.iter().any(|t| t == &m.owner_id))
                            && (!only_caster || m.caster_id == ctx.caster_id)
                    });
                if should_destroy {
                    self.destroy_modifier_with_lifecycle(cb_uid)?;
                }
                return Ok(());
            }
        }
        for tid in targets {
            let uids: Vec<u64> = self
                .modifier_engine
                .owner_modifier_uids_slice(&tid, Some(&mod_name))
                .iter()
                .copied()
                .filter(|&uid| {
                    self.modifier_engine.get_modifier(uid).is_some_and(|m| {
                        !only_caster || m.caster_id == ctx.caster_id
                    })
                })
                .collect();
            for uid in uids {
                self.destroy_modifier_with_lifecycle(uid)?;
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_infect_modifier(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        if !targets.is_empty() {
            let infect_type = map
                .get("InfectType")
                .and_then(Value::as_str)
                .unwrap_or("");
            let use_param = map
                .get("UseParamModifierToInfect")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut to_infect: Vec<(
                String,
                String,
                String,
                String,
                Option<f64>,
                i32,
                FxHashMap<i32, f64>,
                FxHashMap<String, String>,
            )> = Vec::new();
            if use_param {
                if let Some(cb_uid) = ctx.callback_modifier_uid {
                    if let Some(m) = self
                        .modifier_engine
                        .get_modifier(cb_uid)
                        .filter(|m| !m.destroyed)
                    {
                        to_infect.push((
                            m.owner_id.clone(),
                            m.caster_id.clone(),
                            m.name.clone(),
                            m.ability_name.clone(),
                            m.life_time,
                            m.layer,
                            m.dynamic_values.clone(),
                            m.custom_strings.clone(),
                        ));
                    }
                }
            } else {
                let sources = resolve_target_type(self, map.get("SourceType"), ctx);
                let want_name = str_val(map.get("ModifierName"));
                let want_st = map
                    .get("StatusType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let st_list: Vec<String> = map
                    .get("StatusTypeListFilter")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                for sid in sources {
                    let uids = self.modifier_engine.get_owner_modifier_uids(&sid, None);
                    for uid in uids {
                        let Some(m) = self
                            .modifier_engine
                            .get_modifier(uid)
                            .filter(|m| !m.destroyed)
                        else {
                            continue;
                        };
                        if !want_name.is_empty() && m.name != want_name {
                            continue;
                        }
                        if !want_st.is_empty() && m.status_type != want_st {
                            continue;
                        }
                        if !st_list.is_empty()
                            && !st_list.iter().any(|s| s == &m.status_type)
                        {
                            continue;
                        }
                        to_infect.push((
                            sid.clone(),
                            m.caster_id.clone(),
                            m.name.clone(),
                            m.ability_name.clone(),
                            m.life_time,
                            m.layer,
                            m.dynamic_values.clone(),
                            m.custom_strings.clone(),
                        ));
                    }
                }
            }
            for (src_owner, caster_id, mod_name, ab_name, life_time, layer, dyn_vals, cstrings) in to_infect {
                for tid in &targets {
                    if tid == &src_owner {
                        continue;
                    }
                    if infect_type == "Override" {
                        let rem_uids = self
                            .modifier_engine
                            .get_owner_modifier_uids(tid, Some(&mod_name));
                        for ruid in rem_uids {
                            self.destroy_modifier_with_lifecycle(ruid)?;
                        }
                    }
                    let mut add_ctx = ExecutionContext::new(caster_id.clone(), ab_name.clone());
                    add_ctx.ability_target_ids = vec![tid.clone()];
                    self.add_modifier_with_lifecycle(
                        tid,
                        &mod_name,
                        "",
                        life_time,
                        Some(layer),
                        None,
                        false,
                        None,
                        false,
                        dyn_vals.clone(),
                        cstrings.clone(),
                        &add_ctx,
                    )?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_stack_or_modify_property(
        &mut self,
        t: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let prop_name = map.get("Property").and_then(Value::as_str).unwrap_or("");
        let val = self.eval_dynamic_value(
            map.get("ModifyValue")
                .or_else(|| map.get("PropertyValue"))
                .or_else(|| map.get("Value")),
            ctx,
            0.0,
        );
        if t == "RPG.GameCore.ModifyProperty" && prop_name == "CurExtraSpecialSP" {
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
            for tid in targets {
                if tid.is_empty() || tid == "__LEVEL__" {
                    continue;
                }
                let Some(cur_val) = self.get_entity(&tid).map(|e| e.extra_special_sp) else {
                    continue;
                };
                let raw_nxt = match mfunc {
                    "Set" => val,
                    "Sub" | "Minus" => cur_val - val,
                    _ => cur_val + val,
                };
                let max_extra = self
                    .modifier_engine
                    .get_modifier_property_sum(&tid, "MaxExtraSpecialSP");
                let nxt = if max_extra > 0.0 {
                    raw_nxt.clamp(0.0, max_extra)
                } else {
                    raw_nxt.max(0.0)
                };
                if let Some(e) = self.get_entity_mut(&tid) {
                    e.extra_special_sp = nxt;
                }
                self.check_property_changes(Some(&tid))?;
            }
            return Ok(());
        }
        let is_refresh = map.get("IsRefresh").and_then(Value::as_bool).unwrap_or(false)
            || t == "RPG.GameCore.ModifyProperty"
            || ctx.stack_property_force_refresh;
        let is_convert = prop_name.ends_with("Convert");
        if let Some(uid) = ctx.modifier_uid {
            let is_deferred = self.deferred_hp_sync_uids.contains(&uid);
            let owner_opt = self
                .modifier_engine
                .get_modifier(uid)
                .map(|m| m.owner_id.clone());
            if t == "RPG.GameCore.StackProperty"
                && map.get("AliveOnly").and_then(Value::as_bool).unwrap_or(true)
            {
                if let Some(oid) = owner_opt.as_deref() {
                    if oid != "__LEVEL__"
                        && oid != "__LIGHT_TEAM__"
                        && self.get_entity(oid).is_some_and(|e| e.vm_limbo_pending)
                    {
                        return Ok(());
                    }
                }
            }
            let old_max = if !is_deferred && is_max_hp_affecting_prop(prop_name) {
                owner_opt
                    .as_deref()
                    .map(|oid| self.calculate_entity_stat(oid, StatType::MaxHpPercent, false, None))
            } else {
                None
            };
            self.modifier_engine
                .stack_property(uid, prop_name, val, is_convert, is_refresh);
            if !is_deferred {
                if let Some(oid) = owner_opt {
                    if prop_name == "DirtyHPRatio" {
                        self.recompute_dirty_hp_ratio(&oid)?;
                    } else if prop_name == "SpeedOverride" {
                        let cur_val = self
                            .modifier_engine
                            .get_modifier(uid)
                            .and_then(|m| m.properties.get("SpeedOverride").copied())
                            .unwrap_or(val);
                        self.apply_speed_override_side_effect(&oid, cur_val);
                    } else if prop_name == "BaseSpeed" {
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

    pub(crate) fn exec_arm_set_modifier_dynamic_value(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let kh = map
            .get("DynamicKey")
            .or_else(|| map.get("Key"))
            .and_then(parse_hash_from_value)
            .unwrap_or(0);
        let val = self.eval_dynamic_value(
            map.get("NewValue").or_else(|| map.get("Value")),
            ctx,
            0.0,
        );
        let mfunc = map
            .get("ModifyFunction")
            .and_then(Value::as_str)
            .unwrap_or("Set");
        let mod_name = resolve_custom_str(map.get("ModifierName"), ctx);
        let mut target_uids: Vec<u64> = Vec::new();
        if !mod_name.is_empty() {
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
                target_uids.extend(
                    self.modifier_engine
                        .get_owner_modifier_uids(&tid, Some(&mod_name)),
                );
            }
        } else if let Some(uid) = ctx.modifier_uid {
            target_uids.push(uid);
        }
        for uid in target_uids {
            let old_val = self
                .modifier_engine
                .get_modifier(uid)
                .and_then(|m| m.dynamic_values.get(&kh).copied())
                .unwrap_or(0.0);
            let new_val = match mfunc {
                "Add" => old_val + val,
                "Sub" | "Minus" => old_val - val,
                "Multiply" | "Mul" => old_val * val,
                "MaxSet" => old_val.max(val),
                "MinSet" => old_val.min(val),
                _ => val,
            };
            if let Some(m) = self.modifier_engine.get_modifier_mut_preserving_flags(uid) {
                m.dynamic_values.insert(kh, new_val);
            }
            if (new_val - old_val).abs() > 1e-12 {
                self.check_dynamic_value_changes(None, Some(uid), kh, old_val, new_val)?;
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_dispel_status(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let limit = self
            .eval_dynamic_value(map.get("Numbers"), ctx, 99.0)
            .round_ties_even()
            .max(0.0) as usize;
        let req_flags: FxHashSet<String> = map
            .get("BehaviorFlags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let last_added = map
            .get("Order")
            .and_then(Value::as_str)
            .unwrap_or("LastAdded")
            == "LastAdded";
        let only_alive = map
            .get("OnlyAlive")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        for tid in targets {
            if only_alive
                && tid != "__LEVEL__"
                && !self
                    .get_entity(&tid)
                    .is_some_and(|e| e.death_state() == crate::entity::DeathState::Alive)
            {
                continue;
            }
            let uids = self.modifier_engine.get_owner_modifier_uids(&tid, None);
            let mut cands: Vec<(bool, u64)> = Vec::new();
            for uid in uids {
                let Some(m) = self.modifier_engine.get_modifier(uid) else {
                    continue;
                };
                let def_opt = self.bundle.lookup_modifier_with_ref(
                    &m.name,
                    &m.reference_mod_name,
                    &m.ability_name,
                );
                let dispellable = self.bundle.can_dispel_modifier_for_name(
                    &m.name,
                    def_opt,
                    &m.behavior_flags,
                );
                if m.halo_parent_uid.is_some() || !dispellable {
                    continue;
                }
                let matched = if !req_flags.is_empty() {
                    m.behavior_flags.iter().any(|f| req_flags.contains(f))
                } else {
                    m.status_type == "Debuff"
                        || m.behavior_flags.contains("STAT_CTRL")
                        || m.behavior_flags.contains("DisableAction")
                        || m.properties
                            .get("AllDamageTypeTakenRatio")
                            .copied()
                            .unwrap_or(0.0)
                            > 0.0
                };
                if matched {
                    let hi = m.behavior_flags.contains("DispelPriorityHigh");
                    cands.push((hi, uid));
                }
            }
            if last_added {
                cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
            } else {
                cands.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            }
            for (_, uid) in cands.into_iter().take(limit) {
                let need_dispel_event = self
                    .modifier_engine
                    .has_event_listeners("OnModifierDispel", Some(&tid))
                    || self
                        .modifier_engine
                        .has_event_listeners("OnListenModifierDispel", None);
                let dispel_meta = if need_dispel_event {
                    self.modifier_engine.get_modifier(uid).map(|m| {
                        (
                            m.name.clone(),
                            m.behavior_flags.iter().cloned().collect::<Vec<_>>(),
                            m.status_type.clone(),
                        )
                    })
                } else {
                    None
                };
                self.destroy_modifier_with_lifecycle(uid)?;
                if let Some((mod_name, mod_flags, mod_status)) = dispel_meta {
                    let mut dispel_ctx = ExecutionContext::new(&ctx.caster_id, &ctx.ability_name);
                    dispel_ctx.param_entity_id = Some(tid.clone());
                    dispel_ctx.param_entity2_id = Some(ctx.caster_id.clone());
                    dispel_ctx.callback_modifier_name = mod_name;
                    dispel_ctx.callback_behavior_flags = mod_flags;
                    dispel_ctx.callback_status_type = mod_status;
                    dispel_ctx.callback_modifier_uid = Some(uid);
                    self.dispatch_event_ex("OnModifierDispel", Some(&tid), None, &mut dispel_ctx)?;
                    self.dispatch_event_ex("OnListenModifierDispel", None, None, &mut dispel_ctx)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_add_behavior_flag_for_modifier(
        &mut self,
        t: &str,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        self.sync_views_fast();
        let is_add = t == "RPG.GameCore.AddBehaviorFlagForModifier";
        let targets = resolve_target_type(self, map.get("TargetType"), ctx);
        let mname = str_val(map.get("ModifierName"));
        let raw_key = if is_add {
            "AddBehaviorFlags"
        } else {
            "RemoveBehaviorFlags"
        };
        let flags: Vec<String> = map
            .get(raw_key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if !flags.is_empty() {
            let caster_filter: Option<FxHashSet<String>> = map
                .get("CasterFilter")
                .map(|cf| resolve_target_type(self, Some(cf), ctx).into_iter().collect());
            for tid in targets {
                let uids = self.modifier_engine.get_owner_modifier_uids(
                    &tid,
                    if mname.is_empty() { None } else { Some(mname.as_str()) },
                );
                for uid in uids {
                    let mut tb_delta: isize = 0;
                    if let Some(m) = self.modifier_engine.get_modifier_mut(uid) {
                        if caster_filter
                            .as_ref()
                            .is_some_and(|cf| !cf.contains(&m.caster_id))
                        {
                            continue;
                        }
                        for fl in &flags {
                            if is_add {
                                if m.behavior_flags.insert(fl.clone()) && fl == "TeamBlock" {
                                    tb_delta += 1;
                                }
                            } else if m.behavior_flags.remove(fl) && fl == "TeamBlock" {
                                tb_delta -= 1;
                            }
                        }
                    }
                    if tb_delta > 0 {
                        self.modifier_engine.record_team_block_uid(uid);
                    } else if tb_delta < 0 {
                        self.modifier_engine.remove_team_block_uid(uid);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn exec_arm_set_modifier_value(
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
                .as_deref()
                .unwrap_or(&ctx.caster_id)
                .to_string()]
        };
        let mname = str_val(map.get("ModifierName"));
        let mfunc = map
            .get("ModifyFunction")
            .and_then(Value::as_str)
            .unwrap_or("Set");
        let vtype = map
            .get("ValueType")
            .and_then(Value::as_str)
            .unwrap_or("Layer");
        let def_val = if mfunc == "Add" { -1.0 } else { 0.0 };
        let val = self.eval_dynamic_value(map.get("Value"), ctx, def_val);
        let mut uids_to_modify: Vec<u64> = Vec::new();
        if mname == "ParamModifier" {
            if let Some(cb_uid) = ctx.callback_modifier_uid {
                uids_to_modify.push(cb_uid);
            }
        } else {
            for tid in &targets {
                if mname.is_empty() {
                    if let Some(u) = ctx.modifier_uid {
                        uids_to_modify.push(u);
                    }
                } else {
                    uids_to_modify.extend(
                        self.modifier_engine
                            .get_owner_modifier_uids(tid, Some(&mname)),
                    );
                }
            }
        }
        let mut to_destroy: Vec<u64> = Vec::new();
        for uid in uids_to_modify {
            if let Some(m) = self.modifier_engine.by_uid.get_mut(&uid) {
                if vtype == "LifeTime" {
                    match mfunc {
                        "Add" => m.life_time = Some(m.life_time.unwrap_or(0.0) + val),
                        "Sub" | "Minus" => {
                            m.life_time = Some((m.life_time.unwrap_or(0.0) - val).max(0.0))
                        }
                        _ => m.life_time = if val < 0.0 { None } else { Some(val) },
                    }
                } else if vtype == "Layer" {
                    let new_layer = match mfunc {
                        "Add" => (m.layer as f64 + val).round().max(0.0) as i32,
                        "Sub" | "Minus" => (m.layer as f64 - val).round().max(0.0) as i32,
                        _ => val.round().max(0.0) as i32,
                    };
                    m.layer = new_layer;
                    if mfunc != "Set"
                        && m.layer <= 0
                        && !m.behavior_flags.contains("RetainCountZero")
                    {
                        to_destroy.push(uid);
                    }
                }
            }
        }
        for uid in to_destroy {
            self.destroy_modifier_with_lifecycle(uid)?;
        }
        Ok(())
    }

    pub(crate) fn exec_arm_modify_add_modifier_bind_value(
        &mut self,
        map: &serde_json::Map<String, Value>,
        ctx: &mut ExecutionContext,
    ) -> Result<(), String> {
        let unique_key = str_val(map.get("UniqueKey"));
        let target_behavior_flags: Vec<String> = map
            .get("TargetBehaviorFlagList")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let life_time_delta = self.eval_dynamic_value(map.get("LifeTimeDelta"), ctx, 0.0);
        if target_behavior_flags.is_empty() || life_time_delta == 0.0 {
            return Ok(());
        }
        self.modifier_engine
            .set_bind_value_delta(crate::vm::modifier_engine::ModifierBindValueDelta {
                owner_id: ctx
                    .modifier_owner_id
                    .clone()
                    .unwrap_or_else(|| ctx.caster_id.clone()),
                unique_key,
                target_behavior_flags,
                life_time_delta,
                source_modifier_uid: ctx.modifier_uid,
            });
        Ok(())
    }

}
