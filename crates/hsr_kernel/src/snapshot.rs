//! Deterministic Kernel Input Snapshot (`export_kernel_snapshot_json`).
//!
//! Exports the full `TurnSimulator` state (entities, panels, active modifiers,
//! dynamic variables, blueprints, stage config, replay plans, and oracles) into
//! a deterministic JSON document for Python-bridge vs Pure-Rust structural diffing.

use crate::simulator::TurnSimulator;
use crate::status::StatType;
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn round6(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1_000_000.0).round() / 1_000_000.0
    } else {
        0.0
    }
}

impl TurnSimulator {
    /// Export deterministic JSON snapshot of all `TurnSimulator` inputs & bootstrap state.
    pub fn export_kernel_snapshot_json(&mut self) -> String {
        let ent_names: Vec<String> = self.world.entities.iter().map(|e| e.name.clone()).collect();
        let mut calc_stats: BTreeMap<String, (f64, f64, f64, f64)> = BTreeMap::new();
        for ename in &ent_names {
            let speed = self.world.calculate_entity_stat(ename, StatType::Speed, false, None);
            let max_hp = self.world.calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
            let atk = self.world.calculate_entity_stat(ename, StatType::AtkPercent, false, None);
            let def_val = self.world.calculate_entity_stat(ename, StatType::DefPercent, false, None);
            calc_stats.insert(ename.clone(), (speed, max_hp, atk, def_val));
        }

        let mut hard_ratios: BTreeMap<String, f64> = BTreeMap::new();
        for (k, &v) in &self.world.hard_level_ratios {
            hard_ratios.insert(k.clone(), round6(v));
        }

        let meta = json!({
            "stage_id": self.world.stage_id,
            "stage_type": self.world.stage_type,
            "current_wave": self.world.current_wave,
            "current_av": round6(self.world.current_av),
            "auto_ult": self.auto_ult,
            "world_auto_ult": self.world.auto_ult,
            "battle_started": self.battle_started,
            "sp_current": self.world.sp.current_sp,
            "sp_max": self.world.sp.max_sp,
            "active_wave_ability": self.active_wave_ability,
            "pending_waves_count": self.pending_waves.len(),
            "hard_level_ratios": hard_ratios,
            "has_cycle_aha_extra_turn": self.world.has_cycle_aha_extra_turn,
        });

        let export_mods = |owner: &str| -> Vec<Value> {
            let mut mods: Vec<_> = self
                .world
                .modifier_engine
                .get_owner_modifier_uids(owner, None)
                .into_iter()
                .filter_map(|uid| self.world.modifier_engine.get_modifier(uid))
                .map(|m| {
                    let mut flags: Vec<String> = m.behavior_flags.iter().cloned().collect();
                    flags.sort();
                    let mut dyns: BTreeMap<String, f64> = BTreeMap::new();
                    for (&k, &v) in &m.dynamic_values {
                        dyns.insert(k.to_string(), round6(v));
                    }
                    let mut props: BTreeMap<String, f64> = BTreeMap::new();
                    for (k, &v) in &m.properties {
                        props.insert(k.clone(), round6(v));
                    }
                    json!({
                        "name": m.name,
                        "ability_name": m.ability_name,
                        "caster_id": m.caster_id,
                        "layer": m.layer,
                        "max_layer": m.max_layer,
                        "life_time": m.life_time.map(round6),
                        "behavior_flags": flags,
                        "dynamic_values": dyns,
                        "properties": props,
                    })
                })
                .collect();
            mods.sort_by(|a, b| {
                let ka = (
                    a["name"].as_str().unwrap_or(""),
                    a["ability_name"].as_str().unwrap_or(""),
                    a["caster_id"].as_str().unwrap_or(""),
                );
                let kb = (
                    b["name"].as_str().unwrap_or(""),
                    b["ability_name"].as_str().unwrap_or(""),
                    b["caster_id"].as_str().unwrap_or(""),
                );
                ka.cmp(&kb)
            });
            mods
        };

        let export_entity_dyns = |owner: &str| -> BTreeMap<String, f64> {
            let mut m = BTreeMap::new();
            for (en, h, v) in self.world.entity_dynamics.entries_iter() {
                if en == owner {
                    m.insert(h.to_string(), round6(v));
                }
            }
            m
        };

        let export_equip_dyns = |owner: &str| -> BTreeMap<String, f64> {
            let mut m = BTreeMap::new();
            for (&h, entries) in &self.world.equip_dynamics {
                for (en, ab, v) in entries {
                    if en == owner {
                        m.insert(format!("{ab}:{h}"), round6(*v));
                    }
                }
            }
            m
        };

        let mut entities_out = Vec::with_capacity(self.world.entities.len());
        for ent in &self.world.entities {
            let (speed, max_hp, atk, def_val) = calc_stats.get(&ent.name).copied().unwrap_or((0.0, 0.0, 0.0, 0.0));
            let init_av = if speed > 0.0 {
                ent.distance_remaining / speed
            } else {
                0.0
            };

            let mut dmg_res: BTreeMap<String, f64> = BTreeMap::new();
            for (k, &v) in &ent.damage_res {
                dmg_res.insert(k.clone(), round6(v));
            }

            let mut ranks: Vec<i32> = self
                .world
                .rank_activated
                .iter()
                .filter_map(|(en, rk)| if en == &ent.name { Some(*rk) } else { None })
                .collect();
            ranks.sort();

            let skill_set_json = self.skill_sets.get(&ent.name).map(|ss| {
                let mut by_key: BTreeMap<String, String> = BTreeMap::new();
                for (k, v) in &ss.skill_abilities_by_key {
                    by_key.insert(k.clone(), v.clone());
                }
                json!({
                    "basic_ability": ss.basic_ability,
                    "skill_ability": ss.skill_ability,
                    "ult_ability": ss.ult_ability,
                    "technique_ability": ss.technique_ability,
                    "basic_sp_delta": ss.basic_sp_delta,
                    "skill_sp_delta": ss.skill_sp_delta,
                    "skill_abilities_by_key": by_key,
                })
            });

            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), json!(ent.name));
            obj.insert("id".into(), json!(ent.id.0));
            obj.insert("avatar_id".into(), json!(ent.avatar_id));
            obj.insert("monster_id".into(), json!(ent.monster_id));
            obj.insert("level".into(), json!(ent.level));
            obj.insert("eidolon".into(), json!(ent.eidolon));
            obj.insert("element".into(), json!(ent.element));
            obj.insert("path".into(), json!(ent.path));
            obj.insert("avatar_base_type".into(), json!(ent.avatar_base_type));
            obj.insert("is_enemy".into(), json!(ent.is_enemy));
            obj.insert("is_memosprite".into(), json!(ent.is_memosprite));
            obj.insert("is_countdown".into(), json!(ent.is_countdown));
            obj.insert("is_battle_event".into(), json!(ent.is_battle_event));
            obj.insert("is_dummy".into(), json!(ent.is_dummy));
            obj.insert("is_unselectable".into(), json!(ent.is_unselectable));
            obj.insert("battle_event_sub_type".into(), json!(ent.battle_event_sub_type));
            obj.insert("base_max_hp".into(), json!(round6(ent.base_max_hp)));
            obj.insert("current_hp".into(), json!(round6(ent.current_hp)));
            obj.insert("base_atk".into(), json!(round6(ent.base_atk)));
            obj.insert("base_def".into(), json!(round6(ent.base_def)));
            obj.insert("base_speed".into(), json!(round6(ent.base_speed)));
            obj.insert("max_hp".into(), json!(round6(max_hp)));
            obj.insert("atk".into(), json!(round6(atk)));
            obj.insert("def".into(), json!(round6(def_val)));
            obj.insert("speed".into(), json!(round6(speed)));
            obj.insert("energy".into(), json!(round6(ent.energy)));
            obj.insert("max_energy".into(), json!(round6(ent.max_energy)));
            obj.insert("uses_special_sp".into(), json!(ent.uses_special_sp));
            obj.insert("max_toughness".into(), json!(round6(ent.max_toughness)));
            obj.insert("current_toughness".into(), json!(round6(ent.current_toughness)));
            obj.insert("current_stance_count".into(), json!(ent.current_stance_count));
            obj.insert("distance_remaining".into(), json!(round6(ent.distance_remaining)));
            obj.insert("initial_av".into(), json!(round6(init_av)));
            obj.insert("weaknesses".into(), json!(ent.weaknesses));
            obj.insert("damage_res".into(), json!(dmg_res));
            obj.insert("policy".into(), json!(ent.policy));
            obj.insert("master_name".into(), json!(ent.master_name));
            obj.insert("skill_set".into(), json!(skill_set_json));
            obj.insert("active_modifiers".into(), json!(export_mods(&ent.name)));
            obj.insert("entity_dynamics".into(), json!(export_entity_dyns(&ent.name)));
            obj.insert("equip_dynamics".into(), json!(export_equip_dyns(&ent.name)));
            obj.insert("rank_activated_count".into(), json!(ranks.len()));
            entities_out.push(Value::Object(obj));
        }

        let mut named_targets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (k, v) in &self.world.named_targets_map {
            named_targets.insert(k.clone(), v.clone());
        }
        let mut active_be_ids: Vec<i32> = self.world.active_battle_event_ids.iter().copied().collect();
        active_be_ids.sort();
        let mut appended_global_ids: Vec<u32> =
            self.world.appended_global_avatar_ids.iter().copied().collect();
        appended_global_ids.sort();

        let level_state = json!({
            "active_modifiers": export_mods("__LEVEL__"),
            "entity_dynamics": export_entity_dyns("__LEVEL__"),
            "equip_dynamics": export_equip_dyns("__LEVEL__"),
            "named_targets_map": named_targets,
            "active_battle_event_ids": active_be_ids,
            "appended_global_avatar_ids": appended_global_ids,
        });

        let mut be_bps: BTreeMap<i32, Value> = BTreeMap::new();
        for (&eid, bp) in &self.world.battle_event_blueprints {
            let mut idyn: BTreeMap<String, f64> = BTreeMap::new();
            for (&h, &v) in &bp.initial_dynamics {
                idyn.insert(h.to_string(), round6(v));
            }
            be_bps.insert(
                eid,
                json!({
                    "event_id": bp.event_id,
                    "event_sub_type": bp.event_sub_type,
                    "base_speed": round6(bp.base_speed),
                    "max_hp": round6(bp.max_hp),
                    "have_action_delay": bp.have_action_delay,
                    "ability_list": bp.ability_list,
                    "passive_start_abilities": bp.passive_start_abilities,
                    "initial_dynamics": idyn,
                }),
            );
        }

        let mut summon_bps: BTreeMap<i32, Value> = BTreeMap::new();
        for (&mid, bp) in &self.world.summon_blueprints {
            let mut idyn: BTreeMap<String, f64> = BTreeMap::new();
            for (&h, &v) in &bp.initial_dynamics {
                idyn.insert(h.to_string(), round6(v));
            }
            summon_bps.insert(
                mid,
                json!({
                    "monster_id": bp.monster_id,
                    "name": bp.name,
                    "max_hp": round6(bp.max_hp),
                    "base_speed": round6(bp.base_speed),
                    "ability_list": bp.ability_list,
                    "passive_start_abilities": bp.passive_start_abilities,
                    "initial_dynamics": idyn,
                }),
            );
        }

        let mut servant_bps: BTreeMap<i32, Value> = BTreeMap::new();
        for (&sid, bp) in &self.world.servant_blueprints {
            servant_bps.insert(
                sid,
                json!({
                    "servant_id": bp.servant_id,
                    "name": bp.name,
                    "hp_base": round6(bp.hp_base),
                    "hp_inherit": round6(bp.hp_inherit),
                    "speed_base": round6(bp.speed_base),
                    "speed_inherit": round6(bp.speed_inherit),
                    "ability_list": bp.ability_list,
                    "passive_start_abilities": bp.passive_start_abilities,
                }),
            );
        }

        let mut bundle_ab_names: Vec<String> = self.world.bundle.abilities.keys().cloned().collect();
        bundle_ab_names.sort();

        let blueprints = json!({
            "battle_event_blueprints": be_bps,
            "summon_blueprints": summon_bps,
            "servant_blueprints": servant_bps,
            "bundle_abilities_count": bundle_ab_names.len(),
        });

        let pending_waves_out: Vec<Value> = self
            .pending_waves
            .iter()
            .map(|w| {
                let mut sum_ids: Vec<i32> = w.summon_blueprints.iter().map(|(id, _)| *id).collect();
                sum_ids.sort();
                let mons: Vec<Value> = w
                    .enemy_blueprints
                    .iter()
                    .map(|(bp, eg)| {
                        json!({
                            "monster_id": bp.monster_id,
                            "elite_group": eg,
                            "max_hp": round6(bp.max_hp),
                            "base_speed": round6(bp.base_speed),
                            "ability_list": bp.ability_list,
                            "passive_start_abilities": bp.passive_start_abilities,
                        })
                    })
                    .collect();
                json!({
                    "wave_index": w.wave_index,
                    "is_moc": w.is_moc,
                    "is_infinite_wave": w.is_infinite_wave,
                    "infinite_wave_max_count": w.infinite_wave_max_count,
                    "infinite_wave_max_field": w.infinite_wave_max_field,
                    "wave_ability": w.wave_ability,
                    "wave_ability_params": w.wave_ability_params.iter().map(|&x| round6(x)).collect::<Vec<_>>(),
                    "clear_previous_ability": w.clear_previous_ability,
                    "enemies": mons,
                    "summon_ids": sum_ids,
                })
            })
            .collect();

        let replay_plan_json = self.replay_plan.as_ref().map(|rp| {
            let ults: Vec<Value> = rp
                .ult_queue
                .iter()
                .map(|u| {
                    json!({
                        "master_idx": u.master_idx,
                        "av": round6(u.av),
                        "actor": u.actor,
                        "kind": u.kind,
                        "skill_id": u.skill_id,
                        "target_ids": u.target_ids,
                    })
                })
                .collect();
            let mut actor_qs: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for (act, q) in &rp.actor_queues {
                actor_qs.insert(
                    act.clone(),
                    q.iter()
                        .map(|a| {
                            json!({
                                "master_idx": a.master_idx,
                                "av": round6(a.av),
                                "kind": a.kind,
                                "skill_id": a.skill_id,
                                "target_ids": a.target_ids,
                            })
                        })
                        .collect(),
                );
            }
            let mut servant_qs: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for (act, q) in &rp.servant_insert_queues {
                servant_qs.insert(
                    act.clone(),
                    q.iter()
                        .map(|a| {
                            json!({
                                "master_idx": a.master_idx,
                                "av": round6(a.av),
                                "kind": a.kind,
                                "skill_id": a.skill_id,
                                "target_ids": a.target_ids,
                            })
                        })
                        .collect(),
                );
            }
            let turns: Vec<Value> = rp
                .turn_meta
                .iter()
                .map(|t| {
                    json!({
                        "master_idx": t.master_idx,
                        "av": round6(t.av),
                        "actor": t.actor,
                        "turn_seq": t.turn_seq,
                    })
                })
                .collect();
            json!({
                "ult_queue": ults,
                "actor_queues": actor_qs,
                "servant_insert_queues": servant_qs,
                "turn_meta": turns,
                "timeline_turn_seqs_len": rp.timeline_turn_seqs.len(),
            })
        });

        let oracle = &self.world.oracle;
        let crit_total: usize = oracle.crit_oracle_queues.values().map(|v| v.len()).sum();
        let mut enemy_uids: BTreeMap<String, i32> = BTreeMap::new();
        for (k, &v) in &oracle.enemy_uid_by_name {
            enemy_uids.insert(k.clone(), v);
        }

        let replay_and_oracle = json!({
            "replay_plan": replay_plan_json,
            "enemy_target_plan": self.enemy_target_plan.iter().map(|(av, en, tgts)| json!({
                "av": round6(*av),
                "enemy": en,
                "sub_targets": tgts,
            })).collect::<Vec<_>>(),
            "enemy_attack_skip_plan": self.enemy_attack_skip_plan.iter().map(|(av, en)| json!({
                "av": round6(*av),
                "enemy": en,
            })).collect::<Vec<_>>(),
            "battle_event_action_plan": self.battle_event_action_plan.iter().map(|b| json!({
                "av": round6(b.av),
                "battle_event_id": b.battle_event_id,
                "skill_id": b.skill_id,
                "target_name": b.target_name,
            })).collect::<Vec<_>>(),
            "replay_aha_plan_len": self.replay_aha_plan.len(),
            "oracle": {
                "crit_oracle_keys": oracle.crit_oracle_queues.len(),
                "crit_oracle_total": crit_total,
                "enemy_retarget_count": oracle.enemy_retarget_oracle.borrow().len(),
                "battle_event_retarget_count": oracle.battle_event_retarget_oracle.borrow().len(),
                "mod_add_retarget_count": oracle.mod_add_retarget_oracle.borrow().len(),
                "ally_retarget_count": oracle.ally_retarget_oracle.borrow().len(),
                "random_config_count": oracle.random_config_oracle.borrow().len(),
                "random_chance_count": oracle.random_chance_oracle.borrow().len(),
                "v2_modifier_oracle_enabled": oracle.v2_modifier_oracle_enabled,
                "v2_modifier_timeline_count": oracle.v2_modifier_timeline.borrow().iter().filter(|e| !e.7).count(),
                "enemy_uid_by_name": enemy_uids,
                "v2_enemy_spawns_count": oracle.v2_enemy_spawns.len(),
                "enemy_action_delay_deltas_count": oracle.enemy_action_delay_deltas.len(),
            }
        });

        let mut enemy_ai_out: BTreeMap<String, Value> = BTreeMap::new();
        for (ename, st) in &self.enemy_ai_states {
            let mut sks: BTreeMap<String, Value> = BTreeMap::new();
            for (sk_k, meta) in &st.spec.skills_by_key {
                sks.insert(
                    sk_k.clone(),
                    json!({
                        "skill_id": meta.skill_id,
                        "entry_ability": meta.entry_ability,
                        "in_bundle": self.world.bundle.abilities.contains_key(&meta.entry_ability),
                        "delay_ratio": round6(meta.delay_ratio),
                        "target_type": meta.target_type,
                        "skill_target_type": meta.skill_target_type,
                        "is_passive": meta.is_passive,
                        "has_damage": meta.has_damage,
                        "sp_hit_base": round6(meta.sp_hit_base),
                    }),
                );
            }
            let decs: Vec<Value> = st
                .spec
                .decisions
                .iter()
                .map(|d| {
                    json!({
                        "decision_name": d.decision_name,
                        "phase_condition": d.phase_condition,
                        "phase_compare_type": d.phase_compare_type,
                        "ai_flag_condition": d.ai_flag_condition,
                        "next_ai_flag": d.next_ai_flag,
                        "use_skills": d.use_skills,
                        "has_root_task": !d.root_task.is_null() && d.root_task.as_object().is_some_and(|m| !m.is_empty()),
                    })
                })
                .collect();
            enemy_ai_out.insert(
                ename.clone(),
                json!({
                    "phase": st.phase,
                    "ai_flag": st.ai_flag,
                    "initial_ai_flag": st.spec.initial_ai_flag,
                    "has_one_more": st.has_one_more,
                    "override_ai_skill_sequence": st.spec.override_ai_skill_sequence,
                    "skills_by_key": sks,
                    "decisions": decs,
                }),
            );
        }

        let root = json!({
            "meta": meta,
            "entities": entities_out,
            "level_state": level_state,
            "blueprints": blueprints,
            "enemy_ai_states": enemy_ai_out,
            "pending_waves": pending_waves_out,
            "replay_and_oracle": replay_and_oracle,
        });

        serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_string())
    }
}
