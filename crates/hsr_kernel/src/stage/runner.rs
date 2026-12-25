//! Turn & skill frame execution runner for `TurnSimulator`.

use crate::simulator::{ActorSkillSet, BattleSummary, TurnEventRecord, TurnSimulator};
use crate::priority_table::ActionKind;
use crate::status::StatType;
use crate::vm::target_alias::ExecutionContext;
use rustc_hash::FxHashMap;

impl TurnSimulator {
    pub(crate) fn execute_insert_single_action(
        &mut self,
        actor_id: &str,
        eff_kind: ActionKind,
        explicit_targets: Option<Vec<String>>,
        is_enemy: bool,
    ) -> Result<bool, String> {
        let (is_memosprite, is_player_controlled, is_battle_event) = self
            .world
            .get_entity(actor_id)
            .map(|e| (e.is_memosprite, e.is_player_controlled, e.is_battle_event))
            .unwrap_or((false, false, false));
        if eff_kind == ActionKind::Ultimate && !is_battle_event {
            return self.execute_ultimate_now(actor_id, explicit_targets);
        }
        self.action_seq += 1;
        self.av_batch_seq += 1;
        let ss = self
            .skill_sets
            .get(actor_id)
            .cloned()
            .or_else(|| {
                if !is_memosprite {
                    return None;
                }
                let avatar_id = self
                    .world
                    .get_entity(actor_id)
                    .map(|e| e.avatar_id as i32)
                    .unwrap_or(0);
                self.world
                    .servant_blueprints
                    .get(&avatar_id)
                    .or_else(|| {
                        self.world
                            .servant_blueprints
                            .values()
                            .find(|bp| bp.name == actor_id)
                    })
                    .map(|bp| ActorSkillSet {
                        basic_ability: bp.basic_ability.clone(),
                        skill_ability: bp.skill_ability.clone(),
                        skill_abilities_by_key: bp.skill_abilities_by_key.clone(),
                        skill_sp_bases: bp.skill_sp_bases.clone(),
                        ..ActorSkillSet::default()
                    })
            })
            .unwrap_or_default();
        let use_skill = eff_kind == ActionKind::Skill;
        let mut be_attack_type_override: Option<String> = None;
        let (action_kind_str, ability_name, skill_type_str, cur_sk_key) = if is_battle_event {
            let (ab, stype, sk_key, atk_ov, _prefer_minion) =
                self.resolve_battle_event_skill(actor_id, Some(eff_kind));
            be_attack_type_override = atk_ov;
            ("BattleEvent".to_string(), ab, stype, sk_key)
        } else if is_memosprite
            || eff_kind == ActionKind::MemospriteSkill
        {
            let has_skill02 = !ss.skill_ability.is_empty()
                || ss.skill_abilities_by_key.contains_key("Skill02")
                || self
                    .world
                    .control_skill_mapping
                    .contains_key(&(actor_id.to_string(), "ControlSkill02".to_string()));
            let (sk_key, ab) = if is_player_controlled && use_skill && has_skill02 {
                let sk_key = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_id.to_string(), "ControlSkill02".to_string()))
                    .cloned()
                    .unwrap_or_else(|| "Skill02".to_string());
                let ab = ss
                    .skill_abilities_by_key
                    .get(&sk_key)
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or_else(|| {
                        if !ss.skill_ability.is_empty() {
                            ss.skill_ability.clone()
                        } else {
                            ss.basic_ability.clone()
                        }
                    });
                (sk_key, ab)
            } else {
                let mapped = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_id.to_string(), "ControlSkill01".to_string()))
                    .or_else(|| self.world.turn_control_skill_snapshot.get(actor_id))
                    .cloned();
                let ab = mapped
                    .as_deref()
                    .and_then(|k| ss.skill_abilities_by_key.get(k))
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or_else(|| {
                        if !ss.basic_ability.is_empty() {
                            ss.basic_ability.clone()
                        } else {
                            ss.skill_ability.clone()
                        }
                    });
                let sk_key = mapped
                    .or_else(|| {
                        ss.skill_abilities_by_key
                            .iter()
                            .find(|(_, v)| *v == &ab)
                            .map(|(k, _)| k.clone())
                    })
                    .unwrap_or_else(|| "Skill01".to_string());
                (sk_key, ab)
            };
            self.consume_non_persistent_skill_overrides(actor_id, &sk_key);
            ("Servant".to_string(), ab, "Servant".to_string(), sk_key)
        } else if use_skill {
            let mapped = self
                .world
                .control_skill_mapping
                .get(&(actor_id.to_string(), "ControlSkill02".to_string()))
                .cloned();
            let ab = mapped
                .as_deref()
                .and_then(|k| ss.skill_abilities_by_key.get(k))
                .filter(|a| !a.is_empty())
                .cloned()
                .unwrap_or_else(|| ss.skill_ability.clone());
            let sk_key = mapped.unwrap_or_else(|| "Skill02".to_string());
            let eff_sp = self.resolve_sp_delta(actor_id, &sk_key, ss.skill_sp_delta);
            if eff_sp < 0 {
                if self.world.consume_sp_with_boost(actor_id, -eff_sp, "Skill") {
                    let _ = self.world.dispatch_listen_bp_change(actor_id, eff_sp, eff_sp);
                }
            } else if eff_sp > 0 {
                let gained = self.world.sp.generate(eff_sp, actor_id, "Skill", self.world.current_av);
                let _ = self.world.dispatch_listen_bp_change(actor_id, gained, eff_sp);
            }
            self.consume_non_persistent_skill_overrides(actor_id, &sk_key);
            ("Skill".to_string(), ab, "BPSkill".to_string(), sk_key)
        } else {
            let mapped = self
                .world
                .control_skill_mapping
                .get(&(actor_id.to_string(), "ControlSkill01".to_string()))
                .or_else(|| self.world.turn_control_skill_snapshot.get(actor_id))
                .cloned();
            let ab = mapped
                .as_deref()
                .and_then(|k| ss.skill_abilities_by_key.get(k))
                .filter(|a| !a.is_empty())
                .cloned()
                .unwrap_or_else(|| ss.basic_ability.clone());
            let sk_key = mapped.unwrap_or_else(|| "Skill01".to_string());
            let eff_sp = self.resolve_sp_delta(actor_id, &sk_key, ss.basic_sp_delta);
            if eff_sp > 0 {
                let gained = self.world.sp.generate(eff_sp, actor_id, "Basic", self.world.current_av);
                let _ = self.world.dispatch_listen_bp_change(actor_id, gained, eff_sp);
            } else if eff_sp < 0 {
                if self.world.consume_sp_with_boost(actor_id, -eff_sp, "Basic") {
                    let _ = self.world.dispatch_listen_bp_change(actor_id, eff_sp, eff_sp);
                }
            }
            self.consume_non_persistent_skill_overrides(actor_id, &sk_key);
            ("Basic".to_string(), ab, "Normal".to_string(), sk_key)
        };
        if matches!(skill_type_str.as_str(), "BPSkill" | "Normal") {
            let hold_key = self
                .world
                .entity_hold_turn_skills
                .get(actor_id)
                .is_some_and(|keys| keys.contains(&cur_sk_key));
            if hold_key {
                self.world.scheduler.acquire_continuous_action_hold();
            } else {
                while self.world.scheduler.continuous_action_hold() {
                    self.world.scheduler.release_continuous_action_hold();
                }
            }
        }
        let targets = match explicit_targets {
            Some(mut exp) if exp.len() == 1 => {
                let default_tgts = self.resolve_skill_targets(
                    actor_id,
                    &cur_sk_key,
                    &ability_name,
                    is_enemy,
                    false,
                );
                if default_tgts.len() > 1 {
                    let primary = exp.remove(0);
                    let mut expanded = vec![primary.clone()];
                    for t in default_tgts {
                        if t != primary {
                            expanded.push(t);
                        }
                    }
                    expanded
                } else {
                    exp
                }
            }
            Some(exp) => exp,
            None => self.resolve_skill_targets(actor_id, &cur_sk_key, &ability_name, is_enemy, false),
        };
        let first_target = targets.first().cloned();
        let logged_targets = if self.world.score_only {
            Vec::new()
        } else {
            targets.clone()
        };
        let dmg_before = self.world.damage_log.len();
        if self.world.track_action_tags {
            self.world.action_template_tags.clear();
        }
        let eff_attack_type = be_attack_type_override.as_deref().unwrap_or(&skill_type_str);
        self.execute_skill_frame(
            actor_id,
            &ability_name,
            &cur_sk_key,
            targets,
            &skill_type_str,
            eff_attack_type,
            false,
        )?;
        let mut one_more_steps = 0usize;
        while self
            .world
            .pending_use_skill_one_more
            .get(actor_id)
            .is_some_and(|q| !q.is_empty())
        {
            let alive = self
                .world
                .get_entity(actor_id)
                .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
            if !alive || one_more_steps >= 16 {
                if let Some(q) = self.world.pending_use_skill_one_more.get_mut(actor_id) {
                    q.clear();
                }
                break;
            }
            one_more_steps += 1;
            let (ctrl_type, child_idx) = self
                .world
                .pending_use_skill_one_more
                .get_mut(actor_id)
                .map(|q| q.remove(0))
                .unwrap_or_else(|| ("ControlSkill01".to_string(), None));
            let mut sub_dec_tgts: Option<Vec<String>> = None;
            let mut sub_decided_by_plan = false;
            let (sub_sk_key, sub_ab, sub_sk_type_owned, sub_atk_type_owned) = if is_battle_event {
                let mut chosen_kind: Option<ActionKind> = match ctrl_type.as_str() {
                    "ControlSkill02" => Some(ActionKind::Skill),
                    "ControlSkill03" => Some(ActionKind::Ultimate),
                    _ => Some(ActionKind::Basic),
                };
                if !self.battle_event_action_plan.is_empty() {
                    if let Some((dec_kind, dec_tgts)) = self.pop_replay_battle_event_decision(actor_id) {
                        chosen_kind = Some(dec_kind);
                        sub_dec_tgts = dec_tgts;
                        sub_decided_by_plan = true;
                    } else {
                        if let Some(q) = self.world.pending_use_skill_one_more.get_mut(actor_id) {
                            q.clear();
                        }
                        break;
                    }
                }
                let (ab, stype, sk_key, atk_ov, _prefer_minion) =
                    self.resolve_battle_event_skill(actor_id, chosen_kind);
                let atk_t = atk_ov.unwrap_or_else(|| stype.clone());
                (sk_key, ab, stype, atk_t)
            } else {
                let (def_key, sub_sk_type) = match ctrl_type.as_str() {
                    "ControlSkill02" => ("Skill02", if is_memosprite { "Servant" } else { "BPSkill" }),
                    "ControlSkill03" => ("Skill03", if is_memosprite { "Servant" } else { "Ultra" }),
                    _ => ("Skill01", if is_memosprite { "Servant" } else { "Normal" }),
                };
                let base_sk_key = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_id.to_string(), ctrl_type.clone()))
                    .cloned()
                    .unwrap_or_else(|| def_key.to_string());
                let sub_sk_key = if let Some(ci) = child_idx {
                    ss.skill_child_lists
                        .get(&base_sk_key)
                        .and_then(|list| list.get(ci))
                        .cloned()
                        .unwrap_or(base_sk_key)
                } else {
                    base_sk_key
                };
                let sub_ab = ss
                    .skill_abilities_by_key
                    .get(&sub_sk_key)
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or_else(|| match ctrl_type.as_str() {
                        "ControlSkill02" => ss.skill_ability.clone(),
                        "ControlSkill03" => ss.ult_ability.clone(),
                        _ => ss.basic_ability.clone(),
                    });
                (sub_sk_key, sub_ab, sub_sk_type.to_string(), sub_sk_type.to_string())
            };
            if sub_ab.is_empty() {
                continue;
            }
            if self.replay_plan.is_some() && !sub_decided_by_plan {
                self.replay_on_auto_chained_skill(actor_id, 0);
            }
            let sub_targets = sub_dec_tgts.unwrap_or_else(|| {
                self.resolve_skill_targets(actor_id, &sub_sk_key, &sub_ab, is_enemy, false)
            });
            self.execute_skill_frame(
                actor_id,
                &sub_ab,
                &sub_sk_key,
                sub_targets,
                &sub_sk_type_owned,
                &sub_atk_type_owned,
                false,
            )?;
        }
        if one_more_steps > 0
            && !self
                .world
                .pending_use_skill_one_more
                .get(actor_id)
                .is_some_and(|q| !q.is_empty())
        {
            let was_held = self.world.scheduler.continuous_action_hold();
            while self.world.scheduler.continuous_action_hold() {
                self.world.scheduler.release_continuous_action_hold();
            }
            if was_held {
                let mut post_ctx = ExecutionContext::new(actor_id.to_string(), ability_name.clone());
                post_ctx.param_entity_id = Some(actor_id.to_string());
                post_ctx.current_skill_type = skill_type_str.clone();
                self.world
                    .dispatch_event("OnAfterSkillUse", Some(actor_id), &mut post_ctx)?;
                self.world
                    .dispatch_event("OnListenAfterSkillUse", None, &mut post_ctx)?;
            }
        }
        if self.world.merged_attack_scope_active && !self.world.scheduler.continuous_action_hold() {
            self.world.merged_attack_scope_active = false;
            self.world.settle_attack_boundary()?;
        }
        if self.world.score_only {
            self.record_turn_score(actor_id, &action_kind_str, first_target.as_deref());
        } else {
            let dmg_dealt: f64 = self.world.damage_log[dmg_before..]
                .iter()
                .map(|rec| rec.breakdown.final_damage)
                .sum();
            self.turn_log.push(TurnEventRecord {
                turn_id: self.world.current_turn_id,
                action_seq: self.action_seq,
                wave: self.world.current_wave,
                av: self.world.current_av,
                cycle: self.current_cycle(),
                actor_name: actor_id.to_string(),
                action_kind: action_kind_str,
                ability_name,
                sp_after: self.world.sp.current_sp,
                damage_dealt: dmg_dealt,
                targets: logged_targets,
                action_tags: if self.world.track_action_tags {
                    std::mem::take(&mut self.world.action_template_tags)
                } else {
                    Vec::new()
                },
                dmg_log_start: dmg_before,
                dmg_log_end: self.world.damage_log.len(),
            });
        }
        Ok(true)
    }

    /// Run a unified skill ability frame (1-to-1 with `lifecycle.py::run_ability_frame`).
    pub(crate) fn execute_skill_frame(
        &mut self,
        actor_name: &str,
        ability_name: &str,
        skill_key: &str,
        targets: Vec<String>,
        skill_type: &str,
        attack_type: &str,
        emit_ultra_prepare: bool,
    ) -> Result<(), String> {
        self.execute_skill_frame_with_ctx(
            actor_name,
            ability_name,
            skill_key,
            targets,
            skill_type,
            attack_type,
            emit_ultra_prepare,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_skill_frame_with_ctx(
        &mut self,
        actor_name: &str,
        ability_name: &str,
        skill_key: &str,
        targets: Vec<String>,
        skill_type: &str,
        attack_type: &str,
        emit_ultra_prepare: bool,
        local_dynamics: Option<FxHashMap<i32, f64>>,
        custom_strings: Option<FxHashMap<String, String>>,
    ) -> Result<(), String> {
        let prev_skill_name = std::mem::replace(
            &mut self.world.current_skill_name,
            if !skill_key.is_empty() {
                skill_key.to_string()
            } else {
                ability_name.to_string()
            },
        );
        let prev_skill_actor =
            std::mem::replace(&mut self.world.current_skill_actor, actor_name.to_string());
        let prev_sp_base = self.world.active_skill_sp_base;
        let prev_sp_ratio_granted = self.world.skill_sp_ratio_granted;
        let prev_sp_explicit = self.world.skill_sp_explicit_modify_granted;
        let sp_base_opt = if !skill_key.is_empty() {
            self.skill_sets
                .get(actor_name)
                .and_then(|s| s.skill_sp_bases.get(skill_key).copied())
        } else {
            None
        };
        if let Some(sb) = sp_base_opt {
            self.world.active_skill_sp_base = Some(sb);
            self.world.skill_sp_ratio_granted = false;
            self.world.skill_sp_explicit_modify_granted = false;
        }
        let targets = self.normalize_explicit_skill_targets(actor_name, skill_key, targets);
        let prev_turn_skill_targets =
            std::mem::replace(&mut self.world.current_turn_skill_targets, targets.clone());
        self.world.scheduler.action_frame_depth += 1;
        let res = (|| -> Result<(), String> {
            let mut frame_ctx =
                ExecutionContext::new(actor_name.to_string(), ability_name.to_string());
            frame_ctx.skill_target_ids = targets.clone();
            frame_ctx.ability_target_ids = targets.clone();
            frame_ctx.current_skill_type = skill_type.to_string();
            frame_ctx.current_attack_type = attack_type.to_string();
            frame_ctx.param_entity_id = Some(actor_name.to_string());

            if emit_ultra_prepare {
                self.world
                    .dispatch_event("OnUltraSkillPrepare", Some(actor_name), &mut frame_ctx)?;
                self.world
                    .dispatch_event("OnListenUltraSkillPrepare", None, &mut frame_ctx)?;
            }
            self.world
                .dispatch_event("OnBeforeAction", Some(actor_name), &mut frame_ctx)?;
            self.world
                .dispatch_event("OnBeforeSkillUse", Some(actor_name), &mut frame_ctx)?;
            self.world.dispatch_param_flag_callback(
                "CallBackBefore_OnListenBeforeSkillUse",
                &frame_ctx,
            )?;
            self.world
                .dispatch_event("OnListenBeforeSkillUse", None, &mut frame_ctx)?;

            if !ability_name.is_empty() {
                let mut ab_ctx =
                    ExecutionContext::new(actor_name.to_string(), ability_name.to_string());
                ab_ctx.skill_target_ids = targets.clone();
                ab_ctx.ability_target_ids = targets;
                ab_ctx.current_skill_type = skill_type.to_string();
                ab_ctx.current_attack_type = attack_type.to_string();
                if let Some(ld) = local_dynamics {
                    ab_ctx.local_dynamics = ld;
                }
                if let Some(cs) = custom_strings {
                    ab_ctx.custom_strings = cs;
                }
                self.world.execute_ability(ability_name, ab_ctx, "OnStart")?;
                self.sync_newly_summoned_enemies();
                self.sync_newly_summoned_servants();
            }

            let in_hold = self.world.scheduler.continuous_action_hold();
            if !in_hold {
                self.world
                    .dispatch_event("OnAfterSkillUse", Some(actor_name), &mut frame_ctx)?;
                self.world
                    .dispatch_event("OnActionEnd", Some(actor_name), &mut frame_ctx)?;
                self.world
                    .dispatch_event("OnListenAfterSkillUse", None, &mut frame_ctx)?;
                self.world
                    .dispatch_event("OnListenActionEnd", None, &mut frame_ctx)?;
                let mut settle_ctx = ExecutionContext::new(actor_name.to_string(), ability_name.to_string());
                settle_ctx.param_entity_id = Some(actor_name.to_string());
                settle_ctx.param_flags.push("CallBack_SettleSkillOrInsertAbility".to_string());
                self.world
                    .dispatch_event("CheckParamFlagCallBack", None, &mut settle_ctx)?;
                self.world
                    .dispatch_event("OnAfterAction", Some(actor_name), &mut frame_ctx)?;
                self.world
                    .dispatch_event("OnListenAfterAction", None, &mut frame_ctx)?;
            }
            self.sync_newly_summoned_enemies();
            self.sync_newly_summoned_servants();
            Ok(())
        })();
        self.world.scheduler.action_frame_depth =
            (self.world.scheduler.action_frame_depth - 1).max(0);
        self.world.current_turn_skill_targets = prev_turn_skill_targets;
        self.world.current_skill_name = prev_skill_name;
        self.world.current_skill_actor = prev_skill_actor;
        let mut sp_granted = false;
        if sp_base_opt.is_some() {
            sp_granted = self.world.skill_sp_ratio_granted;
            self.world.active_skill_sp_base = prev_sp_base;
            self.world.skill_sp_ratio_granted = prev_sp_ratio_granted;
            self.world.skill_sp_explicit_modify_granted = prev_sp_explicit;
        }
        if res.is_ok() {
            if let Some(sb) = sp_base_opt {
                if sb > 0.0 && !sp_granted && actor_name != "__LEVEL__" {
                    let ep_tid = self
                        .world
                        .get_entity(actor_name)
                        .and_then(|e| {
                            if e.is_memosprite {
                                e.master_name.clone()
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| actor_name.to_string());
                    let can_gain = self
                        .world
                        .get_entity(&ep_tid)
                        .is_some_and(|e| !e.uses_special_sp);
                    if can_gain {
                        let err = self
                            .world
                            .calculate_entity_stat(&ep_tid, StatType::Err, false, None);
                        let gain = sb * err;
                        let mut actual_gain = 0.0;
                        if let Some(e) = self.world.get_entity_mut(&ep_tid) {
                            let prev = e.energy;
                            e.energy = (e.energy + gain).clamp(0.0, e.max_energy);
                            actual_gain = e.energy - prev;
                        }
                        self.world
                            .notify_clamped_property_change(&ep_tid, "CurrentSP", gain)?;
                        if self
                            .world
                            .modifier_engine
                            .has_event_listeners("OnSPChange", Some(&ep_tid))
                        {
                            let mut sp_ctx =
                                ExecutionContext::new(actor_name.to_string(), String::new());
                            sp_ctx.param_entity_id = Some(ep_tid.clone());
                            sp_ctx.change_value = actual_gain;
                            sp_ctx.change_value2 = gain;
                            sp_ctx.change_raw_delta = gain;
                            sp_ctx.change_clamped_add = (gain - actual_gain).max(0.0);
                            self.world
                                .dispatch_event("OnSPChange", Some(&ep_tid), &mut sp_ctx)?;
                        }
                    }
                }
            }
        }
        res
    }

    pub(crate) fn execute_ultimate_now(
        &mut self,
        actor_name: &str,
        target_ids: Option<Vec<String>>,
    ) -> Result<bool, String> {
        if !self.can_cast_ultimate(actor_name) {
            return Ok(false);
        }
        let ult_ab = self
            .skill_sets
            .get(actor_name)
            .map(|s| {
                self.world
                    .control_skill_mapping
                    .get(&(actor_name.to_string(), "ControlSkill03".to_string()))
                    .and_then(|k| s.skill_abilities_by_key.get(k))
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or_else(|| s.ult_ability.clone())
            })
            .unwrap_or_default();
        if ult_ab.is_empty() {
            return Ok(false);
        }
        let ult_cost = self.ultimate_energy_cost(actor_name);
        let mut sp_changed = false;
        if let Some(e) = self.world.get_entity_mut(actor_name) {
            let max_ep = e.max_energy;
            let old_ep = e.energy;
            if ult_cost > 0.0 && ult_cost < max_ep - 1e-6 {
                e.energy = (old_ep - ult_cost).max(0.0);
            } else {
                e.energy = 0.0;
            }
            sp_changed = (e.energy - old_ep).abs() > 1e-9;
        }
        if sp_changed {
            self.world.check_property_changes(Some(actor_name))?;
        }
        self.action_seq += 1;
        self.av_batch_seq += 1;
        let ult_sk_key = self
            .world
            .control_skill_mapping
            .get(&(actor_name.to_string(), "ControlSkill03".to_string()))
            .cloned()
            .unwrap_or_else(|| "Skill03".to_string());
        let targets = target_ids.unwrap_or_else(|| {
            self.resolve_skill_targets(actor_name, &ult_sk_key, &ult_ab, false, false)
        });
        let first_target = targets.first().cloned();
        let logged_targets = if self.world.score_only {
            Vec::new()
        } else {
            targets.clone()
        };
        let dmg_before = self.world.damage_log.len();
        if self.world.track_action_tags {
            self.world.action_template_tags.clear();
        }
        self.execute_skill_frame(actor_name, &ult_ab, &ult_sk_key, targets, "Ultra", "Ultra", true)?;
        let mut one_more_steps = 0usize;
        while self
            .world
            .pending_use_skill_one_more
            .get(actor_name)
            .is_some_and(|q| !q.is_empty())
        {
            let alive = self
                .world
                .get_entity(actor_name)
                .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
            if !alive || one_more_steps >= 16 {
                if let Some(q) = self.world.pending_use_skill_one_more.get_mut(actor_name) {
                    q.clear();
                }
                break;
            }
            one_more_steps += 1;
            let (ctrl_type, child_idx) = self
                .world
                .pending_use_skill_one_more
                .get_mut(actor_name)
                .map(|q| q.remove(0))
                .unwrap_or_else(|| ("ControlSkill03".to_string(), None));
            let (def_key, sub_sk_type) = match ctrl_type.as_str() {
                "ControlSkill02" => ("Skill02", "BPSkill"),
                "ControlSkill03" => ("Skill03", "Ultra"),
                _ => ("Skill01", "Normal"),
            };
            let base_sk_key = self
                .world
                .control_skill_mapping
                .get(&(actor_name.to_string(), ctrl_type.clone()))
                .cloned()
                .unwrap_or_else(|| def_key.to_string());
            let sub_sk_key = if let Some(ci) = child_idx {
                let ss = self.skill_sets.get(actor_name);
                let replay_child = self.replay_plan.as_ref().and_then(|plan| {
                    let front = plan.ult_queue.front()?;
                    if front.actor == actor_name
                        && (front.av - self.world.current_av).abs() <= 0.25
                        && front.skill_id > 0
                    {
                        let list = ss?.skill_child_lists.get(&base_sk_key)?;
                        let ids = &ss?.skill_ids_by_key;
                        list.iter()
                            .find(|ck| ids.get(ck.as_str()).copied() == Some(front.skill_id))
                            .cloned()
                    } else {
                        None
                    }
                });
                replay_child
                    .or_else(|| {
                        ss.and_then(|s| s.skill_child_lists.get(&base_sk_key))
                            .and_then(|list| list.get(ci))
                            .cloned()
                    })
                    .unwrap_or(base_sk_key)
            } else {
                base_sk_key
            };
            let sub_ab = self
                .skill_sets
                .get(actor_name)
                .and_then(|ss| {
                    ss.skill_abilities_by_key
                        .get(&sub_sk_key)
                        .filter(|a| !a.is_empty())
                        .cloned()
                        .or_else(|| match ctrl_type.as_str() {
                            "ControlSkill02" => Some(ss.skill_ability.clone()),
                            "ControlSkill03" => Some(ss.ult_ability.clone()),
                            _ => Some(ss.basic_ability.clone()),
                        })
                })
                .unwrap_or_default();
            if sub_ab.is_empty() {
                continue;
            }
            if self.replay_plan.is_some() {
                self.replay_on_auto_chained_skill(actor_name, 0);
            }
            let sub_targets = self.resolve_skill_targets(
                actor_name,
                &sub_sk_key,
                &sub_ab,
                false,
                false,
            );
            self.execute_skill_frame(
                actor_name,
                &sub_ab,
                &sub_sk_key,
                sub_targets,
                sub_sk_type,
                sub_sk_type,
                false,
            )?;
        }
        if one_more_steps > 0
            && !self
                .world
                .pending_use_skill_one_more
                .get(actor_name)
                .is_some_and(|q| !q.is_empty())
        {
            let was_held = self.world.scheduler.continuous_action_hold();
            while self.world.scheduler.continuous_action_hold() {
                self.world.scheduler.release_continuous_action_hold();
            }
            if was_held {
                let mut post_ctx = ExecutionContext::new(actor_name.to_string(), ult_ab.clone());
                post_ctx.param_entity_id = Some(actor_name.to_string());
                post_ctx.current_skill_type = "Ultra".to_string();
                self.world
                    .dispatch_event("OnAfterSkillUse", Some(actor_name), &mut post_ctx)?;
                self.world
                    .dispatch_event("OnListenAfterSkillUse", None, &mut post_ctx)?;
            }
        }
        if self.world.merged_attack_scope_active && !self.world.scheduler.continuous_action_hold() {
            self.world.merged_attack_scope_active = false;
            self.world.settle_attack_boundary()?;
        }
        if self.world.score_only {
            self.record_turn_score(actor_name, "Ultimate", first_target.as_deref());
        } else {
            let dmg_dealt: f64 = self.world.damage_log[dmg_before..]
                .iter()
                .map(|r| r.breakdown.final_damage)
                .sum();
            self.turn_log.push(TurnEventRecord {
                turn_id: self.world.current_turn_id,
                action_seq: self.action_seq,
                wave: self.world.current_wave,
                av: self.world.current_av,
                cycle: self.current_cycle(),
                actor_name: actor_name.to_string(),
                action_kind: "Ultimate".to_string(),
                ability_name: ult_ab,
                sp_after: self.world.sp.current_sp,
                damage_dealt: dmg_dealt,
                targets: logged_targets,
                action_tags: if self.world.track_action_tags {
                    std::mem::take(&mut self.world.action_template_tags)
                } else {
                    Vec::new()
                },
                dmg_log_start: dmg_before,
                dmg_log_end: self.world.damage_log.len(),
            });
        }
        Ok(true)
    }

    pub fn cast_ultimate(
        &mut self,
        actor_name: &str,
        target_ids: Option<Vec<String>>,
    ) -> Result<bool, String> {
        if !self.request_ultimate(actor_name, target_ids) {
            return Ok(false);
        }
        self.drain_scheduler()?;
        Ok(true)
    }

    /// Execute a registered `ConfigCommonSkillPool` skill (1-to-1 with `runtime.py::cast_common_skill`).
    pub fn cast_common_skill(&mut self, actor_id: &str, skill_id: i32) -> Result<bool, String> {
        let alive = self
            .world
            .get_entity(actor_id)
            .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
        if !alive {
            return Ok(false);
        }
        let Some((sk_name, def)) = self.world.find_common_skill(actor_id, skill_id) else {
            return Ok(false);
        };
        if def.entry_ability.is_empty() {
            return Ok(false);
        }
        if !self.world.is_common_skill_usable(actor_id, &def) {
            return Ok(false);
        }
        let t_type = if def.target_type.is_empty() {
            "AllTeamMember"
        } else {
            def.target_type.as_str()
        };
        let eff_tgts: Vec<String> = match t_type {
            "AllTeamMember" => self
                .world
                .entities
                .iter()
                .filter(|e| {
                    !e.is_enemy
                        && !e.is_countdown
                        && !e.is_battle_event
                        && !e.is_unselectable
                        && e.current_hp > 0.0
                })
                .map(|e| e.name.clone())
                .collect(),
            "AllEnemy" => self
                .world
                .entities
                .iter()
                .filter(|e| {
                    e.is_enemy
                        && !e.is_countdown
                        && !e.is_unselectable
                        && e.current_hp > 0.0
                })
                .map(|e| e.name.clone())
                .collect(),
            _ => vec![actor_id.to_string()],
        };
        self.world.scheduler.action_frame_depth += 1;
        self.action_seq += 1;
        self.av_batch_seq += 1;
        let res = self.execute_skill_frame(
            actor_id,
            &def.entry_ability,
            &sk_name,
            eff_tgts,
            "Unknown",
            "Unknown",
            false,
        );
        self.world.scheduler.action_frame_depth = (self.world.scheduler.action_frame_depth - 1).max(0);
        res?;
        if self.world.scheduler.action_frame_depth == 0 {
            self.drain_scheduler()?;
        }
        Ok(true)
    }

    /// Execute the current turn's primary action, drain extra actions/ultimates, end turn, and check waves.
    pub fn execute_current_turn(
        &mut self,
        action_override: Option<ActionKind>,
        target_ids: Option<Vec<String>>,
    ) -> Result<Option<String>, String> {
        for _ in 0..16 {
            if self.world.current_turn_entity.is_some() {
                break;
            }
            if !self.has_living_side(true) || !self.has_living_side(false) {
                return Ok(None);
            }
            if self.advance_to_next_turn()?.is_none() {
                if self.alive_names().is_empty()
                    || !self.has_living_side(true)
                    || !self.has_living_side(false)
                {
                    return Ok(None);
                }
                // Self-destructing countdown / memosprite / battle-event cleared its own turn on TurnBegin;
                // continue advancing to the next living unit.
                continue;
            }
        }
        let Some(actor_name) = self.world.current_turn_entity.clone() else {
            return Ok(None);
        };

        let (is_enemy, is_memosprite, is_dummy, is_battle_event, is_countdown, is_dead, policy, policy_idx) = match self.world.get_entity(&actor_name) {
            Some(e) => (
                e.is_enemy,
                e.is_memosprite,
                e.is_dummy,
                e.is_battle_event,
                e.is_countdown,
                e.current_hp <= 0.0 && !e.is_infinite_hp,
                e.policy.clone(),
                e.policy_index,
            ),
            None => return Ok(None),
        };
        let disabled = self
            .world
            .modifier_engine
            .has_behavior_flag(&actor_name, "DisableAction", None);

        let no_living_enemies_for_ally = !is_enemy && !self.has_living_side(true);
        let skip_current_turn = self
            .world
            .get_entity_mut(&actor_name)
            .map(|e| std::mem::take(&mut e.skip_current_turn))
            .unwrap_or(false);

        let has_charm_flag = !is_enemy
            && !is_dummy
            && !is_battle_event
            && !is_countdown
            && self
                .world
                .modifier_engine
                .has_behavior_flag(&actor_name, "Charm", None);
        let target_is_ally = target_ids.as_ref().is_some_and(|ts| {
            !ts.is_empty()
                && ts
                    .iter()
                    .all(|t| self.world.get_entity(t).is_some_and(|e| !e.is_enemy))
        });
        let run_charm_action = has_charm_flag
            && if self.replay_plan.is_some() {
                matches!(action_override, Some(ActionKind::Basic) | None) && target_is_ally
            } else {
                true
            };

        if !skip_current_turn && !is_dead && !disabled && !no_living_enemies_for_ally {
            if is_enemy && self.enemy_ai_states.contains_key(&actor_name) {
                self.execute_enemy_ai_turn(&actor_name)?;
            } else if run_charm_action {
                fn count_damage_json(v: &serde_json::Value) -> usize {
                    use serde_json::Value;
                    match v {
                        Value::Array(arr) => arr.iter().map(count_damage_json).sum(),
                        Value::Object(m) => {
                            let t = m.get("$type").and_then(Value::as_str).unwrap_or("");
                            if t == "RPG.GameCore.DamageByAttackProperty" {
                                1
                            } else if t == "RPG.GameCore.LoopExecuteTaskListWithInterval"
                                || t == "RPG.GameCore.LoopExecuteTaskList"
                            {
                                let loops = m
                                    .get("MaxLoopCount")
                                    .and_then(|c| c.get("FixedValue").or(Some(c)))
                                    .and_then(|fv| fv.get("Value").or(Some(fv)))
                                    .and_then(Value::as_f64)
                                    .unwrap_or(1.0)
                                    .max(1.0) as usize;
                                let inner = m.get("TaskList").map(count_damage_json).unwrap_or(0);
                                loops.saturating_mul(inner)
                            } else if t == "RPG.GameCore.PredicateTaskList" {
                                let succ = m
                                    .get("SuccessTaskList")
                                    .map(count_damage_json)
                                    .unwrap_or(0);
                                let fail = m
                                    .get("FailedTaskList")
                                    .map(count_damage_json)
                                    .unwrap_or(0);
                                succ.max(fail)
                            } else if t == "RPG.GameCore.Retarget"
                                || t == "RPG.GameCore.RetargetList"
                            {
                                let inner = m.get("TaskList").map(count_damage_json).unwrap_or(0);
                                let fail = m
                                    .get("FailedTaskList")
                                    .map(count_damage_json)
                                    .unwrap_or(0);
                                inner.max(fail)
                            } else {
                                let mut total = 0;
                                for (k, val) in m {
                                    if matches!(
                                        k.as_str(),
                                        "TaskList" | "SuccessTaskList" | "FailedTaskList"
                                    ) {
                                        total += count_damage_json(val);
                                    }
                                }
                                total
                            }
                        }
                        _ => 0,
                    }
                }
                self.world.in_charm_action = true;
                self.world.charm_target_override =
                    target_ids.as_ref().and_then(|v| v.first().cloned());
                self.world.pending_charm_skill = None;
                let mut charm_ev_ctx = ExecutionContext::new(&actor_name, "");
                self.world
                    .dispatch_event("OnCharmAction", Some(&actor_name), &mut charm_ev_ctx)?;
                let pending_charm = self.world.pending_charm_skill.take();
                let charm_res = (|| -> Result<(), String> {
                    if let Some((charmed_actor, charm_targets)) = pending_charm {
                        let basic_sk_key = self
                            .world
                            .control_skill_mapping
                            .get(&(charmed_actor.clone(), "ControlSkill01".to_string()))
                            .or_else(|| self.world.turn_control_skill_snapshot.get(&charmed_actor))
                            .cloned()
                            .unwrap_or_else(|| "Skill01".to_string());
                        let basic_ab = self
                            .skill_sets
                            .get(&charmed_actor)
                            .and_then(|ss| {
                                ss.skill_abilities_by_key
                                    .get(&basic_sk_key)
                                    .filter(|a| !a.is_empty())
                                    .cloned()
                                    .or_else(|| {
                                        (!ss.basic_ability.is_empty())
                                            .then(|| ss.basic_ability.clone())
                                    })
                            })
                            .unwrap_or_default();
                        let hit_count = if !basic_ab.is_empty() {
                            self.world
                                .bundle
                                .abilities
                                .get(&basic_ab)
                                .map(|ab| {
                                    // Count hits targeting the primary AbilityTargetEntity
                                    // (adjacent/blast Retarget hits are separate targets).
                                    let mut cnt = 0usize;
                                    for raw in ab.on_start.iter() {
                                        if raw
                                            .get("$type")
                                            .and_then(serde_json::Value::as_str)
                                            == Some("RPG.GameCore.Retarget")
                                        {
                                            continue;
                                        }
                                        let is_adj = raw
                                            .get("TargetType")
                                            .and_then(|tt| tt.get("Alias"))
                                            .and_then(serde_json::Value::as_str)
                                            .is_some_and(|a| a.contains("Adjoin"));
                                        if is_adj {
                                            continue;
                                        }
                                        cnt += count_damage_json(raw);
                                    }
                                    cnt
                                })
                                .unwrap_or(1)
                        } else {
                            1
                        };
                        self.world.charm_skill_max_hit_count = hit_count.max(1) as f64;
                        self.world.charm_active_target = charm_targets.first().cloned();
                        if !basic_ab.is_empty() {
                            self.execute_skill_frame(
                                &charmed_actor,
                                &basic_ab,
                                &basic_sk_key,
                                charm_targets,
                                "Basic",
                                "Normal",
                                false,
                            )?;
                        }
                        let mut fin_ctx = ExecutionContext::new(&charmed_actor, &basic_ab);
                        fin_ctx.param_entity2_id = Some(charmed_actor.clone());
                        self.world.dispatch_event(
                            "OnListenCharmDamagePerformFinish",
                            None,
                            &mut fin_ctx,
                        )?;
                        let mut ae_ctx = ExecutionContext::new(&charmed_actor, &basic_ab);
                        self.world
                            .dispatch_event("OnActionEnd", Some(&charmed_actor), &mut ae_ctx)?;
                    }
                    Ok(())
                })();
                self.world.in_charm_action = false;
                self.world.charm_target_override = None;
                self.world.charm_active_target = None;
                self.world.charm_skill_max_hit_count = 1.0;
                charm_res?;
                self.drain_scheduler()?;
            } else {
            self.action_seq += 1;
            self.av_batch_seq += 1;

            let mut dummy_prefer_minion = false;
            let mut attack_type_override: Option<String> = None;
            let mut servant_sk_key_override: Option<String> = None;
            let mut assist_sk_key_override: Option<String> = None;
            let replay_assist_sid = self.pending_replay_assist_skill_id.take();
            let replay_assist_def = if let Some(sid) = replay_assist_sid {
                match self.world.find_common_skill(&actor_name, sid) {
                    Some(found) => Some(found),
                    None => {
                        return Err(format!(
                            "assist common skill {sid} is not bound on {actor_name}"
                        ));
                    }
                }
            } else {
                None
            };
            let (action_kind_str, ability_name, skill_type_str) = if let Some((sk_name, def)) = replay_assist_def {
                assist_sk_key_override = Some(sk_name);
                ("Assist".to_string(), def.entry_ability, "Assist".to_string())
            } else if is_enemy {
                let skills = self
                    .skill_sets
                    .get(&actor_name)
                    .map(|s| s.enemy_skills.clone())
                    .unwrap_or_default();
                let ab = if skills.is_empty() {
                    String::new()
                } else {
                    let cur = self.enemy_turn_cursor.entry(actor_name.clone()).or_insert(0);
                    let chosen = skills[*cur % skills.len()].clone();
                    *cur += 1;
                    chosen
                };
                ("EnemySkill".to_string(), ab, "Skill".to_string())
            } else if is_dummy {
                let (ab, stype, _mapped_key, atk_ov, prefer_minion) =
                    self.resolve_battle_event_skill(&actor_name, action_override);
                dummy_prefer_minion = prefer_minion;
                attack_type_override = atk_ov;
                ("BattleEvent".to_string(), ab, stype)
            } else if is_memosprite {
                let ss = self
                    .skill_sets
                    .get(&actor_name)
                    .cloned()
                    .or_else(|| {
                        let avatar_id = self
                            .world
                            .get_entity(&actor_name)
                            .map(|e| e.avatar_id as i32)
                            .unwrap_or(0);
                        self.world
                            .servant_blueprints
                            .get(&avatar_id)
                            .or_else(|| {
                                self.world
                                    .servant_blueprints
                                    .values()
                                    .find(|bp| bp.name == actor_name)
                            })
                            .map(|bp| ActorSkillSet {
                                basic_ability: bp.basic_ability.clone(),
                                skill_ability: bp.skill_ability.clone(),
                                skill_abilities_by_key: bp.skill_abilities_by_key.clone(),
                                skill_sp_bases: bp.skill_sp_bases.clone(),
                                ..ActorSkillSet::default()
                            })
                    })
                    .unwrap_or_default();
                let intent_char = if policy.is_empty() {
                    'E'
                } else {
                    policy
                        .as_bytes()
                        .get(policy_idx % policy.len())
                        .copied()
                        .unwrap_or(b'E') as char
                };
                let want_skill = match action_override {
                    Some(ActionKind::Skill) => true,
                    Some(ActionKind::Basic) | Some(ActionKind::MemospriteSkill) => false,
                    _ => intent_char == 'E' || intent_char == 'e',
                };
                let is_player_controlled = self
                    .world
                    .get_entity(&actor_name)
                    .is_some_and(|e| e.is_player_controlled);
                let has_skill02 = !ss.skill_ability.is_empty()
                    || ss.skill_abilities_by_key.contains_key("Skill02")
                    || self
                        .world
                        .control_skill_mapping
                        .contains_key(&(actor_name.clone(), "ControlSkill02".to_string()));
                let (eff_sk_key_owned, ab) = if is_player_controlled && want_skill && has_skill02 {
                    let sk_key = self
                        .world
                        .control_skill_mapping
                        .get(&(actor_name.clone(), "ControlSkill02".to_string()))
                        .cloned()
                        .unwrap_or_else(|| "Skill02".to_string());
                    let mapped_ab = ss
                        .skill_abilities_by_key
                        .get(&sk_key)
                        .cloned()
                        .unwrap_or_default();
                    let ab = if !mapped_ab.is_empty() {
                        mapped_ab
                    } else if !ss.skill_ability.is_empty() {
                        ss.skill_ability
                    } else {
                        ss.basic_ability
                    };
                    (sk_key, ab)
                } else {
                    let sk_key = self
                        .world
                        .control_skill_mapping
                        .get(&(actor_name.clone(), "ControlSkill01".to_string()))
                        .or_else(|| self.world.turn_control_skill_snapshot.get(&actor_name))
                        .cloned()
                        .unwrap_or_else(|| "Skill01".to_string());
                    let mapped_ab = ss
                        .skill_abilities_by_key
                        .get(&sk_key)
                        .cloned()
                        .unwrap_or_default();
                    let ab = if !mapped_ab.is_empty() {
                        mapped_ab
                    } else if !ss.basic_ability.is_empty() {
                        ss.basic_ability
                    } else {
                        ss.skill_ability
                    };
                    (sk_key, ab)
                };
                servant_sk_key_override = Some(eff_sk_key_owned);
                ("Servant".to_string(), ab, "Servant".to_string())
            } else if is_countdown {
                ("Countdown".to_string(), String::new(), "Skill".to_string())
            } else {
                let in_hold_now = self.world.scheduler.continuous_action_hold();
                if !in_hold_now {
                    self.world.continuous_skill_uses = 0;
                    self.world.continuous_skill_count_baseline = None;
                }
                let mut want_skill = match action_override {
                    Some(ActionKind::Skill) => true,
                    Some(ActionKind::Basic) | Some(ActionKind::MemospriteSkill) => false,
                    _ => self.eval_policy_want_skill(&actor_name, &policy, policy_idx),
                };
                if in_hold_now && want_skill && self.world.should_stop_continuous_skill(&actor_name) {
                    want_skill = false;
                }
                let ss = self
                    .skill_sets
                    .get(&actor_name)
                    .cloned()
                    .or_else(|| {
                        let avatar_id = self
                            .world
                            .get_entity(&actor_name)
                            .filter(|e| e.is_avatar_change_target)
                            .map(|e| e.avatar_id as i32)?;
                        self.world
                            .avatar_change_blueprints
                            .get(&avatar_id)
                            .map(|bp| ActorSkillSet {
                                basic_ability: bp.skill01_ability.clone(),
                                basic_sp_delta: -bp.skill01_sp_cost,
                                ..ActorSkillSet::default()
                            })
                    })
                    .unwrap_or_default();
                let resolved_skill_ab = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.clone(), "ControlSkill02".to_string()))
                    .and_then(|k| ss.skill_abilities_by_key.get(k))
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or_else(|| ss.skill_ability.clone());
                let resolved_basic_ab = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.clone(), "ControlSkill01".to_string()))
                    .or_else(|| self.world.turn_control_skill_snapshot.get(&actor_name))
                    .and_then(|k| ss.skill_abilities_by_key.get(k))
                    .filter(|a| !a.is_empty())
                    .cloned()
                    .unwrap_or_else(|| ss.basic_ability.clone());
                let skill_sk_key = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.clone(), "ControlSkill02".to_string()))
                    .cloned()
                    .unwrap_or_else(|| "Skill02".to_string());
                let basic_sk_key = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.clone(), "ControlSkill01".to_string()))
                    .or_else(|| self.world.turn_control_skill_snapshot.get(&actor_name))
                    .cloned()
                    .unwrap_or_else(|| "Skill01".to_string());
                let eff_skill_sp = self.resolve_sp_delta(&actor_name, &skill_sk_key, ss.skill_sp_delta);
                let eff_basic_sp = self.resolve_sp_delta(&actor_name, &basic_sk_key, ss.basic_sp_delta);
                let cost = (-eff_skill_sp).max(0);
                let skill_usable = self.replay_plan.is_some()
                    || (self.is_skill_usable(&actor_name, &skill_sk_key)
                        && !self.has_disabled_skill_type(&actor_name, "Skill")
                        && !self.has_disabled_skill_type(&actor_name, "BPSkill")
                        && !self.has_disabled_skill_type(&actor_name, "ControlSkill02"));
                let use_skill = want_skill
                    && skill_usable
                    && !resolved_skill_ab.is_empty()
                    && (cost == 0 || self.world.can_consume_sp_with_boost(&actor_name, cost));

                if let Some(e) = self.world.get_entity_mut(&actor_name) {
                    e.policy_index += 1;
                }

                if use_skill {
                    if self.world.continuous_skill_count_baseline.is_none()
                        && self.world.continuous_skill_caps.contains_key(&actor_name)
                    {
                        self.world.continuous_skill_count_baseline =
                            Some(self.world.skill_count_layers(&actor_name));
                    }
                    self.world.continuous_skill_uses += 1;
                    if eff_skill_sp < 0 {
                        if self.world.consume_sp_with_boost(
                            &actor_name,
                            -eff_skill_sp,
                            "Skill",
                        ) {
                            let _ = self.world.dispatch_listen_bp_change(&actor_name, eff_skill_sp, eff_skill_sp);
                        }
                    } else if eff_skill_sp > 0 {
                        let gained = self.world.sp.generate(
                            eff_skill_sp,
                            &actor_name,
                            "Skill",
                            self.world.current_av,
                        );
                        let _ = self.world.dispatch_listen_bp_change(&actor_name, gained, eff_skill_sp);
                    }
                    self.consume_non_persistent_skill_overrides(&actor_name, &skill_sk_key);
                    ("Skill".to_string(), resolved_skill_ab, "BPSkill".to_string())
                } else {
                    if eff_basic_sp > 0 {
                        let gained = self.world.sp.generate(
                            eff_basic_sp,
                            &actor_name,
                            "Basic",
                            self.world.current_av,
                        );
                        let _ = self.world.dispatch_listen_bp_change(&actor_name, gained, eff_basic_sp);
                    } else if eff_basic_sp < 0 {
                        if self.world.consume_sp_with_boost(
                            &actor_name,
                            -eff_basic_sp,
                            "Basic",
                        ) {
                            let _ = self.world.dispatch_listen_bp_change(&actor_name, eff_basic_sp, eff_basic_sp);
                        }
                    }
                    self.consume_non_persistent_skill_overrides(&actor_name, &basic_sk_key);
                    ("Basic".to_string(), resolved_basic_ab, "Normal".to_string())
                }
            };

            let cur_sk_key_owned: String = match skill_type_str.as_str() {
                "Normal" => self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.clone(), "ControlSkill01".to_string()))
                    .or_else(|| self.world.turn_control_skill_snapshot.get(&actor_name))
                    .cloned()
                    .unwrap_or_else(|| "Skill01".to_string()),
                "BPSkill" => self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.clone(), "ControlSkill02".to_string()))
                    .cloned()
                    .unwrap_or_else(|| "Skill02".to_string()),
                "Servant" => servant_sk_key_override
                    .or_else(|| {
                        self.world
                            .control_skill_mapping
                            .get(&(actor_name.clone(), "ControlSkill01".to_string()))
                            .cloned()
                    })
                    .or_else(|| {
                        self.world
                            .control_skill_mapping
                            .get(&(actor_name.clone(), "ControlSkill02".to_string()))
                            .cloned()
                    })
                    .or_else(|| self.world.turn_control_skill_snapshot.get(&actor_name).cloned())
                    .or_else(|| {
                        self.skill_sets.get(&actor_name).and_then(|ss| {
                            ss.skill_abilities_by_key
                                .iter()
                                .find(|(_, v)| *v == &ability_name)
                                .map(|(k, _)| k.clone())
                        })
                    })
                    .unwrap_or_else(|| "Skill01".to_string()),
                _ => assist_sk_key_override.unwrap_or_else(|| ability_name.clone()),
            };
            let cur_sk_key = cur_sk_key_owned.as_str();
            // Python `ConfigAbilityKitAdapter.execute`：角色 BASIC/SKILL 时按技能键是否含
            // FakeSkillConfig **置位** `continuous_action_hold`（非 hold 技会释放旧锁定），
            // 挂起/恢复自然回合结束。
            if matches!(skill_type_str.as_str(), "BPSkill" | "Normal") {
                let hold_key = self
                    .world
                    .entity_hold_turn_skills
                    .get(&actor_name)
                    .is_some_and(|keys| keys.contains(cur_sk_key));
                if hold_key {
                    self.world.scheduler.acquire_continuous_action_hold();
                } else {
                    while self.world.scheduler.continuous_action_hold() {
                        self.world.scheduler.release_continuous_action_hold();
                    }
                }
            }
            let targets = target_ids.unwrap_or_else(|| {
                self.resolve_skill_targets(
                    &actor_name,
                    cur_sk_key,
                    &ability_name,
                    is_enemy,
                    dummy_prefer_minion,
                )
            });
            let attack_type_str = attack_type_override.as_deref().unwrap_or(&skill_type_str);
            let first_target = targets.first().cloned();
            let logged_targets = if self.world.score_only {
                Vec::new()
            } else {
                targets.clone()
            };
            let dmg_before = self.world.damage_log.len();
            if self.world.track_action_tags {
                self.world.action_template_tags.clear();
            }
            self.execute_skill_frame(
                &actor_name,
                &ability_name,
                cur_sk_key,
                targets,
                &skill_type_str,
                attack_type_str,
                false,
            )?;
            // Drain UseSkillOneMore chained sub-actions (e.g. Pollux multi-breath / Archer chain)
            let mut one_more_steps = 0usize;
            while self
                .world
                .pending_use_skill_one_more
                .get(&actor_name)
                .is_some_and(|q| !q.is_empty())
            {
                let alive = self
                    .world
                    .get_entity(&actor_name)
                    .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                if !alive || one_more_steps >= 16 {
                    if let Some(q) = self.world.pending_use_skill_one_more.get_mut(&actor_name) {
                        q.clear();
                    }
                    break;
                }
                one_more_steps += 1;
                let (mut ctrl_type, child_idx) = self
                    .world
                    .pending_use_skill_one_more
                    .get_mut(&actor_name)
                    .map(|q| q.remove(0))
                    .unwrap_or_else(|| ("ControlSkill01".to_string(), None));
                let mut sub_dec_tgts: Option<Vec<String>> = None;
                let mut sub_decided_by_plan = false;
                let is_controlled_servant = is_memosprite
                    && self
                        .world
                        .get_entity(&actor_name)
                        .is_some_and(|e| e.is_player_controlled);
                if !is_battle_event && is_controlled_servant && self.replay_plan.is_some() {
                    if let Some((dec_kind, dec_tgts)) = self.pop_replay_actor_decision(&actor_name, false) {
                        ctrl_type = match dec_kind {
                            ActionKind::Skill => "ControlSkill02".to_string(),
                            ActionKind::Ultimate => "ControlSkill03".to_string(),
                            _ => "ControlSkill01".to_string(),
                        };
                        sub_dec_tgts = dec_tgts;
                        sub_decided_by_plan = true;
                    } else {
                        if let Some(q) = self.world.pending_use_skill_one_more.get_mut(&actor_name) {
                            q.clear();
                        }
                        break;
                    }
                }
                let (sub_sk_key, sub_ab, sub_sk_type_owned, sub_atk_type_owned) = if is_battle_event {
                    let mut chosen_kind: Option<ActionKind> = match ctrl_type.as_str() {
                        "ControlSkill02" => Some(ActionKind::Skill),
                        "ControlSkill03" => Some(ActionKind::Ultimate),
                        _ => Some(ActionKind::Basic),
                    };
                    if !self.battle_event_action_plan.is_empty() {
                        if let Some((dec_kind, dec_tgts)) =
                            self.pop_replay_battle_event_decision(&actor_name)
                        {
                            chosen_kind = Some(dec_kind);
                            sub_dec_tgts = dec_tgts;
                            sub_decided_by_plan = true;
                        } else {
                            if let Some(q) = self.world.pending_use_skill_one_more.get_mut(&actor_name) {
                                q.clear();
                            }
                            break;
                        }
                    }
                    let (ab, stype, sk_key, atk_ov, _prefer_minion) =
                        self.resolve_battle_event_skill(&actor_name, chosen_kind);
                    let atk_t = atk_ov.unwrap_or_else(|| stype.clone());
                    (sk_key, ab, stype, atk_t)
                } else {
                    let (def_key, sub_sk_type) = match ctrl_type.as_str() {
                        "ControlSkill02" => ("Skill02", if is_memosprite { "Servant" } else { "BPSkill" }),
                        "ControlSkill03" => ("Skill03", if is_memosprite { "Servant" } else { "Ultra" }),
                        _ => ("Skill01", if is_memosprite { "Servant" } else { "Normal" }),
                    };
                    let base_sk_key = self
                        .world
                        .control_skill_mapping
                        .get(&(actor_name.clone(), ctrl_type.clone()))
                        .cloned()
                        .unwrap_or_else(|| def_key.to_string());
                    let sub_sk_key = if let Some(ci) = child_idx {
                        self.skill_sets
                            .get(&actor_name)
                            .and_then(|ss| ss.skill_child_lists.get(&base_sk_key))
                            .and_then(|list| list.get(ci))
                            .cloned()
                            .unwrap_or(base_sk_key)
                    } else {
                        base_sk_key
                    };
                    let sub_ss = self
                        .skill_sets
                        .get(&actor_name)
                        .cloned()
                        .or_else(|| {
                            if !is_memosprite {
                                return None;
                            }
                            let avatar_id = self
                                .world
                                .get_entity(&actor_name)
                                .map(|e| e.avatar_id as i32)
                                .unwrap_or(0);
                            self.world
                                .servant_blueprints
                                .get(&avatar_id)
                                .or_else(|| {
                                    self.world
                                        .servant_blueprints
                                        .values()
                                        .find(|bp| bp.name == actor_name)
                                })
                                .map(|bp| ActorSkillSet {
                                    basic_ability: bp.basic_ability.clone(),
                                    skill_ability: bp.skill_ability.clone(),
                                    skill_abilities_by_key: bp.skill_abilities_by_key.clone(),
                                    skill_sp_bases: bp.skill_sp_bases.clone(),
                                    ..ActorSkillSet::default()
                                })
                        })
                        .unwrap_or_default();
                    let sub_ab = sub_ss
                        .skill_abilities_by_key
                        .get(&sub_sk_key)
                        .filter(|a| !a.is_empty())
                        .cloned()
                        .unwrap_or_else(|| match ctrl_type.as_str() {
                            "ControlSkill02" => sub_ss.skill_ability.clone(),
                            "ControlSkill03" => sub_ss.ult_ability.clone(),
                            _ => sub_ss.basic_ability.clone(),
                        });
                    (sub_sk_key, sub_ab, sub_sk_type.to_string(), sub_sk_type.to_string())
                };
                if sub_ab.is_empty() {
                    continue;
                }
                if self.replay_plan.is_some() && !sub_decided_by_plan {
                    self.replay_on_auto_chained_skill(&actor_name, 0);
                }
                let sub_targets = sub_dec_tgts.unwrap_or_else(|| {
                    self.resolve_skill_targets(
                        &actor_name,
                        &sub_sk_key,
                        &sub_ab,
                        is_enemy,
                        false,
                    )
                });
                self.execute_skill_frame(
                    &actor_name,
                    &sub_ab,
                    &sub_sk_key,
                    sub_targets,
                    &sub_sk_type_owned,
                    &sub_atk_type_owned,
                    false,
                )?;
            }
            if one_more_steps > 0
                && !self
                    .world
                    .pending_use_skill_one_more
                    .get(&actor_name)
                    .is_some_and(|q| !q.is_empty())
            {
                let was_held = self.world.scheduler.continuous_action_hold();
                while self.world.scheduler.continuous_action_hold() {
                    self.world.scheduler.release_continuous_action_hold();
                }
                if was_held {
                    let mut post_ctx =
                        ExecutionContext::new(actor_name.clone(), ability_name.clone());
                    post_ctx.param_entity_id = Some(actor_name.clone());
                    post_ctx.current_skill_type = skill_type_str.clone();
                    self.world
                        .dispatch_event("OnAfterSkillUse", Some(&actor_name), &mut post_ctx)?;
                    self.world
                        .dispatch_event("OnListenAfterSkillUse", None, &mut post_ctx)?;
                }
            }
            if self.world.merged_attack_scope_active && !self.world.scheduler.continuous_action_hold() {
                self.world.merged_attack_scope_active = false;
                self.world.settle_attack_boundary()?;
            }
            if self.world.score_only {
                self.record_turn_score(&actor_name, &action_kind_str, first_target.as_deref());
            } else {
                let dmg_dealt: f64 = self.world.damage_log[dmg_before..]
                    .iter()
                    .map(|r| r.breakdown.final_damage)
                    .sum();
                self.turn_log.push(TurnEventRecord {
                    turn_id: self.world.current_turn_id,
                    action_seq: self.action_seq,
                    wave: self.world.current_wave,
                    av: self.world.current_av,
                    cycle: self.current_cycle(),
                    actor_name: actor_name.clone(),
                    action_kind: action_kind_str,
                    ability_name,
                    sp_after: self.world.sp.current_sp,
                    damage_dealt: dmg_dealt,
                    targets: logged_targets,
                    action_tags: if self.world.track_action_tags {
                        std::mem::take(&mut self.world.action_template_tags)
                    } else {
                        Vec::new()
                    },
                    dmg_log_start: dmg_before,
                    dmg_log_end: self.world.damage_log.len(),
                });
            }
            }
        }
        self.turn_primary_action_done = true;
        self.world.turn_primary_action_done = true;

        // Enqueue auto-ultimates & drain scheduler
        if self.auto_ult {
            self.enqueue_ready_ultimates();
        }
        if self.world.scheduler.has_pending() {
            let mut sub_ctx = ExecutionContext::new(actor_name.clone(), "");
            sub_ctx.param_entity_id = Some(actor_name.clone());
            self.world
                .dispatch_event("OnListenBeforeTurnPhase1End", None, &mut sub_ctx)?;
        }
        self.drain_scheduler()?;

        // Natural turn end
        if !self.world.scheduler.continuous_action_hold() {
            if self.replay_plan.is_some() {
                self.replay_on_pre_turn_end(&actor_name)?;
                self.drain_scheduler()?;
            }
            self.end_current_turn(&actor_name)?;
            if self.replay_plan.is_some() {
                self.replay_on_turn_action_completed(&actor_name, false)?;
                self.drain_scheduler()?;
            }
            if !self.world.scheduler.continuous_action_hold() {
                self.trigger_auto_use_ultra_skills()?;
                if self.auto_ult {
                    self.enqueue_ready_ultimates();
                }
                self.drain_scheduler()?;
            }
        } else if self.replay_plan.is_some() {
            self.replay_on_turn_action_completed(&actor_name, false)?;
            self.drain_scheduler()?;
        }

        // Wave transition if all enemies defeated and next wave pending
        if self.can_transition_wave() {
            self.transition_to_next_wave()?;
        }

        Ok(Some(actor_name))
    }

    /// Trigger automatic Ultra skills registered via `RPG.GameCore.AutoUseUltraSkill`
    /// for non-player entities (e.g., BattleEvent 60044) when energy reaches `max_energy`
    /// (1-to-1 with `simulator/vm/runtime.py::VMRuntime::trigger_auto_use_ultra_skills`).
    pub(crate) fn trigger_auto_use_ultra_skills(&mut self) -> Result<(), String> {
        if self.world.auto_use_entity_ultra_skills.is_empty() {
            return Ok(());
        }
        let entries: Vec<(String, Option<serde_json::Value>)> = self
            .world
            .auto_use_entity_ultra_skills
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (tid, tgt_spec) in entries {
            if self.world.in_auto_ultra.contains(&tid) {
                continue;
            }
            let eligible = self.world.get_entity(&tid).is_some_and(|e| {
                let is_non_player_avatar = e.is_enemy
                    || e.is_battle_event
                    || e.is_countdown
                    || e.is_dummy
                    || e.is_memosprite;
                let alive = e.is_countdown || e.current_hp > 0.0 || e.is_infinite_hp;
                is_non_player_avatar
                    && alive
                    && e.max_energy > 0.0
                    && e.energy >= e.max_energy - 1e-6
            });
            if !eligible {
                continue;
            }
            let dis_ultra = self
                .world
                .direct_skill_type_disables
                .get(&tid)
                .is_some_and(|s| s.contains("Ultra"))
                || self
                    .world
                    .modifier_engine
                    .get_owner_modifier_uids(&tid, None)
                    .into_iter()
                    .any(|u| {
                        self.world
                            .modifier_engine
                            .get_modifier(u)
                            .is_some_and(|m| !m.destroyed && m.disabled_skill_types.contains("Ultra"))
                    });
            if dis_ultra
                || self
                    .world
                    .modifier_engine
                    .has_behavior_flag(&tid, "STAT_CTRL", None)
            {
                continue;
            }
            let ultra_skill = self.world.battle_event_skills.get(&tid).and_then(|smap| {
                smap.iter()
                    .find(|(_, meta)| meta.skill_type == "Ultra" && !meta.entry_ability.is_empty())
                    .or_else(|| {
                        smap.iter().find(|(_, meta)| {
                            meta.attack_type == "Ultra" && !meta.entry_ability.is_empty()
                        })
                    })
                    .or_else(|| {
                        smap.get_key_value("Skill03")
                            .filter(|(_, meta)| !meta.entry_ability.is_empty())
                    })
                    .map(|(k, meta)| (k.clone(), meta.entry_ability.clone()))
            });
            let Some((sk_name, entry_ab)) = ultra_skill else {
                continue;
            };
            self.world.in_auto_ultra.insert(tid.clone());
            let run_res = (|| -> Result<(), String> {
                if let Some(e) = self.world.get_entity_mut(&tid) {
                    e.energy = 0.0;
                }
                let mut prep_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                prep_ctx.param_entity_id = Some(tid.clone());
                self.world
                    .dispatch_event("OnUltraSkillPrepare", Some(&tid), &mut prep_ctx)?;

                self.world.sync_views();
                let mut resolve_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                resolve_ctx.modifier_owner_id = Some(tid.clone());
                let mut eff_tgts = if let Some(ref spec) = tgt_spec {
                    crate::vm::target_alias::resolve_target_type(
                        &self.world,
                        Some(spec),
                        &resolve_ctx,
                    )
                } else {
                    Vec::new()
                };
                if eff_tgts.is_empty() {
                    eff_tgts = self
                        .world
                        .entities
                        .iter()
                        .filter(|e| {
                            e.is_enemy
                                && !e.is_countdown
                                && !e.is_unselectable
                                && (e.current_hp > 0.0 || e.is_infinite_hp)
                        })
                        .map(|e| e.name.clone())
                        .collect();
                }

                let prev_skill_name =
                    std::mem::replace(&mut self.world.current_skill_name, sk_name.clone());
                let prev_skill_actor =
                    std::mem::replace(&mut self.world.current_skill_actor, tid.clone());
                let prev_turn_skill_targets = std::mem::replace(
                    &mut self.world.current_turn_skill_targets,
                    eff_tgts.clone(),
                );
                let prev_sp_base = self.world.active_skill_sp_base.replace(0.0);
                let prev_sp_ratio = std::mem::replace(&mut self.world.skill_sp_ratio_granted, false);
                let prev_sp_explicit =
                    std::mem::replace(&mut self.world.skill_sp_explicit_modify_granted, false);

                let frame_res = (|| -> Result<(), String> {
                    let mut pre_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    pre_ctx.skill_target_ids = eff_tgts.clone();
                    pre_ctx.param_skill_targets = eff_tgts.clone();
                    pre_ctx.current_skill_type = "Ultra".to_string();
                    self.world
                        .dispatch_event("OnBeforeSkillUse", Some(&tid), &mut pre_ctx)?;
                    let mut lpre_ctx = pre_ctx.clone();
                    lpre_ctx.param_entity_id = Some(tid.clone());
                    self.world.dispatch_param_flag_callback(
                        "CallBackBefore_OnListenBeforeSkillUse",
                        &lpre_ctx,
                    )?;
                    self.world
                        .dispatch_event("OnListenBeforeSkillUse", None, &mut lpre_ctx)?;

                    let mut exec_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    exec_ctx.ability_target_ids = eff_tgts.clone();
                    exec_ctx.skill_target_ids = eff_tgts.clone();
                    exec_ctx.param_skill_targets = eff_tgts.clone();
                    exec_ctx.current_skill_type = "Ultra".to_string();
                    exec_ctx.current_attack_type = "Ultra".to_string();
                    self.world.execute_ability(&entry_ab, exec_ctx, "OnStart")?;

                    let mut post_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    post_ctx.skill_target_ids = eff_tgts.clone();
                    post_ctx.param_skill_targets = eff_tgts.clone();
                    post_ctx.current_skill_type = "Ultra".to_string();
                    self.world
                        .dispatch_event("OnAfterSkillUse", Some(&tid), &mut post_ctx)?;
                    let mut lpost_ctx = post_ctx.clone();
                    lpost_ctx.param_entity_id = Some(tid.clone());
                    self.world
                        .dispatch_event("OnListenAfterSkillUse", None, &mut lpost_ctx)?;

                    let mut ae_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    self.world
                        .dispatch_event("OnActionEnd", Some(&tid), &mut ae_ctx)?;
                    let mut lae_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    lae_ctx.param_entity_id = Some(tid.clone());
                    self.world
                        .dispatch_event("OnListenActionEnd", None, &mut lae_ctx)?;

                    let mut settle_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    settle_ctx.param_entity_id = Some(tid.clone());
                    settle_ctx.param_flags =
                        vec!["CallBack_SettleSkillOrInsertAbility".to_string()];
                    self.world
                        .dispatch_event("CheckParamFlagCallBack", None, &mut settle_ctx)?;

                    let mut aa_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    self.world
                        .dispatch_event("OnAfterAction", Some(&tid), &mut aa_ctx)?;
                    let mut laa_ctx = ExecutionContext::new(tid.clone(), entry_ab.clone());
                    laa_ctx.param_entity_id = Some(tid.clone());
                    self.world
                        .dispatch_event("OnListenAfterAction", None, &mut laa_ctx)?;
                    Ok(())
                })();

                self.world.current_turn_skill_targets = prev_turn_skill_targets;
                self.world.current_skill_name = prev_skill_name;
        self.world.current_skill_actor = prev_skill_actor;
                self.world.active_skill_sp_base = prev_sp_base;
                self.world.skill_sp_ratio_granted = prev_sp_ratio;
                self.world.skill_sp_explicit_modify_granted = prev_sp_explicit;
                frame_res
            })();
            self.world.in_auto_ultra.remove(&tid);
            run_res?;
        }
        Ok(())
    }

    pub(crate) fn end_current_turn(&mut self, actor_name: &str) -> Result<(), String> {
        self.world.status_mgr.tick_on_turn_end(actor_name);
        let mut te_ctx = ExecutionContext::new(actor_name.to_string(), "");
        te_ctx.param_entity_id = Some(actor_name.to_string());

        self.world.in_turn_phase1_end = true;
        self.world
            .dispatch_event("OnListenBeforeTurnPhase1End", None, &mut te_ctx)?;
        self.world
            .dispatch_event("OnListenTurnEnd", None, &mut te_ctx)?;
        self.world
            .tick_life_step_with_lifecycle("TurnEnd", actor_name)?;
        self.world.in_turn_phase1_end = false;
        self.world
            .dispatch_event("OnTurnEnd", Some(actor_name), &mut te_ctx)?;

        let run_phase2 = self.world.get_entity(actor_name).is_some_and(|e| {
            (!e.is_countdown || e.is_battle_event) && (e.current_hp > 0.0 || e.is_infinite_hp)
        });
        if run_phase2 {
            self.world
                .dispatch_event("OnListenTurnPhase2Begin", None, &mut te_ctx)?;
            self.world
                .dispatch_event("OnPhase2", Some(actor_name), &mut te_ctx)?;
            self.drain_scheduler()?;
        }

        let mut reset_dist = self.world.pending_turn_reset_distance.take().unwrap_or(10000.0);
        if let Some(set_delay) = self.world.pending_turn_set_delay_dist.take() {
            reset_dist = (reset_dist + set_delay).max(0.0);
        }
        let immediate_jump = std::mem::take(&mut self.world.pending_turn_immediate_jump);
        let skip_reset = self
            .world
            .get_entity(actor_name)
            .is_some_and(|e| e.skip_reset_dist_on_turn_end);
        if skip_reset {
            // Python `core._end_current_turn`：`_vm_skip_reset_dist_on_turn_end` 生效时
            // 不重置跑道，距离仍为 0 则该单位在同 AV 再次就绪。
            self.world.pending_turn_reset_distance = None;
            self.world.pending_turn_set_delay_dist = None;
            let action_state_locked = self
                .world
                .get_entity(actor_name)
                .is_some_and(|e| !e.action_state_false_keys.is_empty());
            if let Some(e) = self.world.get_entity_mut(actor_name) {
                e.skip_reset_dist_on_turn_end = false;
                if action_state_locked {
                    e.distance_remaining = 1e12;
                    if e.saved_distance_before_action_state_false.is_none() {
                        e.saved_distance_before_action_state_false = Some(10000.0);
                    }
                }
            }
            if !action_state_locked
                && self
                    .world
                    .get_entity(actor_name)
                    .is_some_and(|e| e.distance_remaining <= 1e-6)
            {
                self.notify_entity_ready(actor_name, immediate_jump);
            }
        } else {
            if let Some(e) = self.world.get_entity_mut(actor_name) {
                e.reset_distance(reset_dist);
            }
            if self
                .world
                .get_entity(actor_name)
                .is_some_and(|e| e.distance_remaining <= 1e-6)
            {
                self.notify_entity_ready(actor_name, immediate_jump);
            }
        }

        self.world.turn_control_skill_snapshot.remove(actor_name);
        self.world.current_turn_entity = None;
        self.turn_began_broken = false;
        self.turn_primary_action_done = false;
        self.world.turn_primary_action_done = false;
        self.world.sync_views();
        Ok(())
    }

    /// Execute one complete turn step (returns `None` if battle ended).
    pub fn step(
        &mut self,
        action_override: Option<ActionKind>,
        target_ids: Option<Vec<String>>,
    ) -> Result<Option<String>, String> {
        if !self.battle_started {
            self.start_battle(false)?;
        }
        if !self.has_living_side(true) || !self.has_living_side(false) {
            return Ok(None);
        }
        for _ in 0..16 {
            if self.world.current_turn_entity.is_some() {
                break;
            }
            if !self.has_living_side(true) || !self.has_living_side(false) {
                return Ok(None);
            }
            if self.advance_to_next_turn()?.is_none() {
                if self.alive_names().is_empty()
                    || !self.has_living_side(true)
                    || !self.has_living_side(false)
                {
                    return Ok(None);
                }
                continue;
            }
        }
        if self.world.current_turn_entity.is_none() {
            return Ok(None);
        }
        self.execute_current_turn(action_override, target_ids)
    }

    /// Run battle until `max_av`, `max_turns`, victory, or defeat.
    pub fn run_until_av(&mut self, max_av: f64, max_turns: usize) -> Result<BattleSummary, String> {
        if !self.battle_started {
            self.start_battle(false)?;
        }
        let mut turns = 0usize;
        while turns < max_turns {
            if !self.has_living_side(true) || !self.has_living_side(false) {
                break;
            }
            let next_av = self.peek_landing_av();
            if next_av > max_av + 1e-6 {
                break;
            }
            if self.step(None, None)?.is_none() {
                break;
            }
            turns += 1;
        }
        let (total_damage, total_hits) = if self.world.score_only {
            (self.world.score_total_damage, self.world.score_total_hits)
        } else {
            (
                self.world
                    .damage_log
                    .iter()
                    .map(|r| r.breakdown.final_damage)
                    .sum(),
                self.world.damage_log.len(),
            )
        };
        Ok(BattleSummary {
            total_turns: self.world.current_turn_id,
            total_actions: self.action_seq,
            final_av: self.world.current_av,
            final_cycle: self.current_cycle(),
            final_wave: self.world.current_wave,
            total_damage,
            total_hits,
            victory: !self.has_living_side(true) && self.pending_waves.is_empty(),
            defeat: !self.has_living_side(false),
        })
    }
}
