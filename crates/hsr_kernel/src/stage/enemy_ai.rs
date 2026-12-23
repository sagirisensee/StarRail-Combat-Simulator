//! Enemy AI specification, state tracking, target selection, and turn execution.

use crate::entity::Entity;
use crate::expr::dotnet_hash;
use crate::simulator::{TurnEventRecord, TurnSimulator};
use crate::vm::predicates::eval_predicate;
use crate::vm::target_alias::{resolve_target_type, ExecutionContext};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EnemySkillMeta {
    #[serde(default)]
    pub trigger_key: String,
    #[serde(default)]
    pub skill_id: i32,
    #[serde(default)]
    pub entry_ability: String,
    #[serde(default = "default_one_f64")]
    pub delay_ratio: f64,
    #[serde(default)]
    pub target_type: String,
    #[serde(default)]
    pub skill_target_type: String,
    #[serde(default)]
    pub is_passive: bool,
    #[serde(default)]
    pub has_damage: bool,
    #[serde(default)]
    pub sp_hit_base: f64,
}

fn default_one_f64() -> f64 {
    1.0
}

fn default_equal_str() -> String {
    "Equal".to_string()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EnemyUsabilityAxis {
    #[serde(default)]
    pub skill_name: String,
    #[serde(default)]
    pub initial_cd: i32,
    #[serde(default)]
    pub cd: i32,
    #[serde(default)]
    pub check_score: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EnemyAIDecision {
    #[serde(default)]
    pub decision_name: String,
    #[serde(default)]
    pub phase_condition: Option<i32>,
    #[serde(default = "default_equal_str")]
    pub phase_compare_type: String,
    #[serde(default)]
    pub ai_flag_condition: Option<i32>,
    #[serde(default)]
    pub next_ai_flag: Option<i32>,
    #[serde(default)]
    pub use_skills: Vec<String>,
    #[serde(default)]
    pub condition_predicates: Vec<Value>,
    #[serde(default)]
    pub root_task: Value,
    #[serde(default = "default_one_f64")]
    pub success_score: f64,
    #[serde(default)]
    pub usability_axes: Vec<EnemyUsabilityAxis>,
}

impl EnemyAIDecision {
    fn matches_phase(&self, phase: i32) -> bool {
        let Some(cond) = self.phase_condition else {
            return true;
        };
        match self.phase_compare_type.as_str() {
            "Equal" => phase == cond,
            "GreaterEqual" => phase >= cond,
            "Greater" => phase > cond,
            "LessEqual" => phase <= cond,
            "Less" => phase < cond,
            _ => phase == cond,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EnemyAISpec {
    #[serde(default = "default_one_i32")]
    pub initial_ai_flag: i32,
    #[serde(default)]
    pub has_one_more: bool,
    #[serde(default)]
    pub decisions: Vec<EnemyAIDecision>,
    #[serde(default)]
    pub skills_by_key: FxHashMap<String, EnemySkillMeta>,
    #[serde(default)]
    pub override_ai_skill_sequence: Vec<i32>,
}

fn default_one_i32() -> i32 {
    1
}

#[derive(Debug, Clone)]
pub struct EnemyAIState {
    pub spec: EnemyAISpec,
    pub phase: i32,
    pub ai_flag: i32,
    pub turn_count: i32,
    pub skill_last_used_turn: FxHashMap<String, i32>,
    pub has_one_more: bool,
    pub vm_manages_one_more: bool,
    pub ai_selected_targets: FxHashMap<String, Vec<String>>,
    pub fast_action_provider_synced: bool,
}

impl EnemyAIState {
    pub fn from_spec(spec: EnemyAISpec) -> Self {
        let ai_flag = spec.initial_ai_flag;
        let has_one_more = spec.has_one_more;
        Self {
            spec,
            phase: 1,
            ai_flag,
            turn_count: 0,
            skill_last_used_turn: FxHashMap::default(),
            has_one_more,
            vm_manages_one_more: false,
            ai_selected_targets: FxHashMap::default(),
            fast_action_provider_synced: false,
        }
    }

    fn passes_usability(&self, dec: &EnemyAIDecision) -> bool {
        for ax in &dec.usability_axes {
            match self.skill_last_used_turn.get(&ax.skill_name) {
                None => {
                    if self.turn_count < ax.initial_cd {
                        return false;
                    }
                }
                Some(&last) => {
                    if (self.turn_count - last) < ax.cd.max(1) {
                        return false;
                    }
                }
            }
        }
        true
    }
}


impl TurnSimulator {
    pub fn set_enemy_ai_json(&mut self, entity_name: &str, ai_json: &str) -> Result<(), String> {
        let spec: EnemyAISpec = serde_json::from_str(ai_json)
            .map_err(|e| format!("invalid EnemyAISpec json for {entity_name}: {e}"))?;
        let mut state = EnemyAIState::from_spec(spec);
        let tpl_id = if let Some(ent) = self.world.get_entity(entity_name) {
            state.phase = ent.monster_phase.max(1);
            ent.monster_template_id
        } else {
            0
        };
        let mut sp_bases: Vec<(String, f64)> = Vec::new();
        for (sk_key, sk_meta) in &state.spec.skills_by_key {
            self.world.skill_meta_for_cooldown.insert(
                (entity_name.to_string(), sk_key.clone()),
                (sk_meta.skill_id, tpl_id),
            );
            if sk_meta.sp_hit_base > 0.0 {
                sp_bases.push((sk_key.clone(), sk_meta.sp_hit_base));
            }
        }
        self.world
            .enemy_skill_sp_hit_bases
            .insert(entity_name.to_string(), sp_bases);
        self.enemy_ai_states.insert(entity_name.to_string(), state);
        Ok(())
    }

    pub(crate) fn living_allies_ordered(&self) -> Vec<String> {
        let mut avatars: Vec<&Entity> = Vec::new();
        let mut memos: Vec<&Entity> = Vec::new();
        for e in &self.world.entities {
            if !e.is_enemy
                && !e.is_countdown
                && !e.is_unselectable
                && (e.current_hp > 0.0 || e.is_infinite_hp)
            {
                if e.is_memosprite {
                    memos.push(e);
                } else {
                    avatars.push(e);
                }
            }
        }
        let avatar_rank: FxHashMap<&str, usize> = avatars
            .iter()
            .enumerate()
            .map(|(i, e)| (e.name.as_str(), i))
            .collect();
        memos.sort_by_key(|m| {
            m.master_name
                .as_deref()
                .and_then(|mn| avatar_rank.get(mn).copied())
                .unwrap_or(99)
        });
        let mut out = Vec::with_capacity(avatars.len() + memos.len());
        for a in avatars {
            out.push(a.name.clone());
        }
        for m in memos {
            out.push(m.name.clone());
        }
        out
    }

    pub(crate) fn resolve_enemy_skill_targets(
        &self,
        actor_name: &str,
        sk: &EnemySkillMeta,
        ai_picked: &[String],
        sub_idx: usize,
        plan_idx: Option<usize>,
    ) -> Vec<String> {
        let living_allies = self.living_allies_ordered();
        let ai_picked_alive: Vec<String> = ai_picked
            .iter()
            .filter(|tid| {
                self.world
                    .get_entity(tid)
                    .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp)
            })
            .cloned()
            .collect();
        let plan_pick = |pool: &[String]| -> Option<String> {
            if self.enemy_target_plan.is_empty() || pool.is_empty() {
                return None;
            }
            if let Some(pidx) = plan_idx {
                if let Some((_, _, subs)) = self.enemy_target_plan.get(pidx) {
                    let tlist = subs.get(sub_idx).or_else(|| subs.first());
                    if let Some(ts) = tlist {
                        for t in ts {
                            if pool.iter().any(|c| c == t) {
                                return Some(t.clone());
                            }
                        }
                    }
                }
            }
            let now_av = self.world.current_av;
            for (p_av, p_enemy, subs) in &self.enemy_target_plan {
                if (p_av - now_av).abs() < 1.0 && (p_enemy.is_empty() || p_enemy == actor_name) {
                    let tlist = subs.get(sub_idx).or_else(|| subs.first());
                    if let Some(ts) = tlist {
                        for t in ts {
                            if pool.iter().any(|c| c == t) {
                                return Some(t.clone());
                            }
                        }
                    }
                }
            }
            None
        };
        let pick_freerun_ally = |pool: &[String]| -> String {
            if pool.len() <= 1 || !self.enemy_target_plan.is_empty() || self.replay_plan.is_some() {
                return pool[0].clone();
            }
            let mut weights: Vec<f64> = Vec::with_capacity(pool.len());
            let mut total = 0.0;
            for name in pool {
                let w = self
                    .world
                    .get_entity(name)
                    .map(|e| e.base_aggro.max(1.0))
                    .unwrap_or(100.0);
                weights.push(w);
                total += w;
            }
            if total <= 0.0 {
                return pool[0].clone();
            }
            // Deterministic golden-ratio low-discrepancy sampling proportional to official aggro
            // (prevents unrealistic 100% Slot-0 tunnel-vision on sustainless teams while keeping
            // TurnSimulator::clone() bit-identical).
            let u = ((self.action_seq as f64 + 1.0 + sub_idx as f64 * 0.37) * 0.6180339887498949)
                .fract();
            let mut acc = 0.0;
            let threshold = u * total;
            for (idx, &w) in weights.iter().enumerate() {
                acc += w;
                if threshold < acc {
                    return pool[idx].clone();
                }
            }
            pool[pool.len() - 1].clone()
        };
        match sk.target_type.as_str() {
            "Caster" | "Self" => vec![actor_name.to_string()],
            "AllEnemy" => {
                if living_allies.is_empty() {
                    vec![actor_name.to_string()]
                } else {
                    living_allies
                }
            }
            "FriendSelect" => {
                if !ai_picked_alive.is_empty() {
                    if let Some(picked) = plan_pick(&ai_picked_alive) {
                        return vec![picked];
                    }
                    return vec![ai_picked_alive[0].clone()];
                }
                let other_enemies: Vec<String> = self
                    .world
                    .entities
                    .iter()
                    .filter(|e| {
                        e.is_enemy
                            && !e.is_countdown
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                            && e.name != actor_name
                    })
                    .map(|e| e.name.clone())
                    .collect();
                if let Some(picked) = plan_pick(&other_enemies) {
                    return vec![picked];
                }
                if let Some(first) = other_enemies.into_iter().next() {
                    return vec![first];
                }
                vec![actor_name.to_string()]
            }
            "SkillPointEntity" => {
                let mut others: Vec<&Entity> = self
                    .world
                    .entities
                    .iter()
                    .filter(|e| {
                        e.is_enemy
                            && !e.is_countdown
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                            && e.name != actor_name
                    })
                    .collect();
                others.sort_by(|a, b| {
                    b.is_boss
                        .cmp(&a.is_boss)
                        .then_with(|| b.base_max_hp.total_cmp(&a.base_max_hp))
                });
                others
                    .first()
                    .map(|e| vec![e.name.clone()])
                    .unwrap_or_else(|| vec![actor_name.to_string()])
            }
            _ => {
                let cand_allies: Vec<String> = if ai_picked_alive.is_empty() {
                    Vec::new()
                } else {
                    living_allies
                        .iter()
                        .filter(|a| ai_picked_alive.contains(a))
                        .cloned()
                        .collect()
                };
                if !sk.has_damage && !ai_picked_alive.is_empty() && cand_allies.is_empty() {
                    if let Some(picked) = plan_pick(&ai_picked_alive) {
                        return vec![picked];
                    }
                    return vec![ai_picked_alive[0].clone()];
                }
                if !cand_allies.is_empty() {
                    if let Some(picked) = plan_pick(&cand_allies) {
                        return vec![picked];
                    }
                    return vec![pick_freerun_ally(&cand_allies)];
                }
                if (sk.has_damage || sk.target_type == "EnemySelect") && !living_allies.is_empty() {
                    if let Some(picked) = plan_pick(&living_allies) {
                        return vec![picked];
                    }
                    return vec![pick_freerun_ally(&living_allies)];
                }
                vec![actor_name.to_string()]
            }
        }
    }

    pub(crate) fn apply_ai_skill_selector(
        &self,
        pool: &[String],
        sel: &Value,
        ai_ctx: &ExecutionContext,
    ) -> Vec<String> {
        if pool.is_empty() {
            return Vec::new();
        }
        let Some(obj) = sel.as_object() else {
            return pool.to_vec();
        };
        let st = obj.get("$type").and_then(Value::as_str).unwrap_or("");
        let inv = obj
            .get("InverseResultFlag")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match st {
            "RPG.GameCore.AIComposeSelector" => {
                let mut cur = pool.to_vec();
                if let Some(list) = obj.get("SelectorList").and_then(Value::as_array) {
                    for sub in list {
                        cur = self.apply_ai_skill_selector(&cur, sub, ai_ctx);
                    }
                }
                if inv {
                    let cur_set: FxHashSet<String> = cur.into_iter().collect();
                    pool.iter()
                        .filter(|cid| !cur_set.contains(cid.as_str()))
                        .cloned()
                        .collect()
                } else {
                    cur
                }
            }
            "RPG.GameCore.AITaskTargetTypeSelector" => {
                let t_ids: FxHashSet<String> =
                    resolve_target_type(&self.world, obj.get("TargetType"), ai_ctx)
                        .into_iter()
                        .collect();
                pool.iter()
                    .filter(|cid| {
                        let has = t_ids.contains(cid.as_str());
                        if inv { !has } else { has }
                    })
                    .cloned()
                    .collect()
            }
            "RPG.GameCore.AIModifierNameSelector" => {
                let mname = obj
                    .get("ModifierName")
                    .and_then(|v| v.get("Value").and_then(Value::as_str).or_else(|| v.as_str()))
                    .unwrap_or("");
                if mname.is_empty() {
                    return pool.to_vec();
                }
                pool.iter()
                    .filter(|cid| {
                        let has = self.world.modifier_engine.has_modifier(cid, mname, None);
                        if inv { !has } else { has }
                    })
                    .cloned()
                    .collect()
            }
            "RPG.GameCore.AIMonsterRankSelector" => {
                let strat = obj
                    .get("PropertyStrategy")
                    .and_then(Value::as_str)
                    .unwrap_or("Max");
                let rank_of = |cid: &str| -> i32 {
                    if let Some(e) = self.world.get_entity(cid) {
                        match e.monster_rank.as_str() {
                            "Minion" => 1,
                            "MinionLv2" => 2,
                            "Elite" => 3,
                            "LittleBoss" => 4,
                            "BigBoss" | "Boss" => 5,
                            "" => {
                                if e.is_boss {
                                    4
                                } else {
                                    2
                                }
                            }
                            _ => 0,
                        }
                    } else {
                        2
                    }
                };
                let ranks: Vec<(String, i32)> =
                    pool.iter().map(|cid| (cid.clone(), rank_of(cid))).collect();
                let target_rank = if strat == "Min" {
                    ranks.iter().map(|(_, r)| *r).min().unwrap_or(0)
                } else {
                    ranks.iter().map(|(_, r)| *r).max().unwrap_or(0)
                };
                ranks
                    .into_iter()
                    .filter(|(_, r)| if inv { *r != target_rank } else { *r == target_rank })
                    .map(|(cid, _)| cid)
                    .collect()
            }
            _ => pool.to_vec(),
        }
    }

    pub(crate) fn eval_ai_root_task(
        &mut self,
        actor_name: &str,
        node: &Value,
        skills_by_key: &FxHashMap<String, EnemySkillMeta>,
        ai_ctx: &mut ExecutionContext,
        out_skills: &mut Vec<String>,
        can_one_more: &mut bool,
        next_turn_one_more: &mut bool,
        ai_flag_out: &mut i32,
        selected_targets: &mut FxHashMap<String, Vec<String>>,
    ) -> Result<(), String> {
        if let Some(arr) = node.as_array() {
            for item in arr {
                self.eval_ai_root_task(
                    actor_name,
                    item,
                    skills_by_key,
                    ai_ctx,
                    out_skills,
                    can_one_more,
                    next_turn_one_more,
                    ai_flag_out,
                    selected_targets,
                )?;
            }
            return Ok(());
        }
        let Some(obj) = node.as_object() else {
            return Ok(());
        };
        let nt = obj.get("$type").and_then(Value::as_str).unwrap_or("");
        match nt {
            "RPG.GameCore.UseSkill" => {
                if let Some(sk) = obj.get("SkillName").and_then(Value::as_str) {
                    if !sk.is_empty() {
                        out_skills.push(sk.to_string());
                    }
                }
            }
            "RPG.GameCore.SequenceConfig" => {
                if let Some(tl) = obj.get("TaskList") {
                    self.eval_ai_root_task(
                        actor_name,
                        tl,
                        skills_by_key,
                        ai_ctx,
                        out_skills,
                        can_one_more,
                        next_turn_one_more,
                        ai_flag_out,
                        selected_targets,
                    )?;
                }
            }
            "RPG.GameCore.PredicateTaskList" => {
                let ok = match obj.get("Predicate") {
                    Some(pred) => eval_predicate(&self.world, Some(pred), ai_ctx).unwrap_or(false),
                    None => true,
                };
                let branch = if ok {
                    obj.get("SuccessTaskList")
                } else {
                    obj.get("FailedTaskList")
                };
                if let Some(b) = branch {
                    self.eval_ai_root_task(
                        actor_name,
                        b,
                        skills_by_key,
                        ai_ctx,
                        out_skills,
                        can_one_more,
                        next_turn_one_more,
                        ai_flag_out,
                        selected_targets,
                    )?;
                }
            }
            "RPG.GameCore.Retarget" => {
                let cands = resolve_target_type(&self.world, obj.get("TargetType"), ai_ctx);
                let pred = obj.get("Predicate");
                let mut matched = false;
                for tid in cands {
                    if let Some(p) = pred {
                        let t_ctx = ai_ctx.clone_with_param(Some(tid));
                        if !eval_predicate(&self.world, Some(p), &t_ctx).unwrap_or(false) {
                            continue;
                        }
                    }
                    matched = true;
                    break;
                }
                let branch = if matched {
                    obj.get("TaskList")
                } else {
                    obj.get("FailedTaskList")
                };
                if let Some(b) = branch {
                    self.eval_ai_root_task(
                        actor_name,
                        b,
                        skills_by_key,
                        ai_ctx,
                        out_skills,
                        can_one_more,
                        next_turn_one_more,
                        ai_flag_out,
                        selected_targets,
                    )?;
                }
            }
            "RPG.GameCore.AddModifier" | "RPG.GameCore.RemoveModifier" => {
                self.world.execute_task(node, ai_ctx)?;
                let mval = obj
                    .get("ModifierName")
                    .and_then(|v| v.get("Value").and_then(Value::as_str).or_else(|| v.as_str()))
                    .unwrap_or("");
                if mval == "OneMorePerTurn" {
                    if nt == "RPG.GameCore.RemoveModifier" {
                        *can_one_more = false;
                        *next_turn_one_more = false;
                    } else {
                        *next_turn_one_more = true;
                    }
                }
            }
            "RPG.GameCore.DefineDynamicValue"
            | "RPG.GameCore.SetDynamicValue"
            | "RPG.GameCore.SetDynamicValueByAddValue" => {
                self.world.execute_task(node, ai_ctx)?;
                let dk = obj
                    .get("DynamicKey")
                    .or_else(|| obj.get("Key"))
                    .and_then(|v| v.get("Value").and_then(Value::as_str).or_else(|| v.as_str()))
                    .unwrap_or("");
                if dk == "AIFlag" {
                    let h = dotnet_hash("AIFlag");
                    let nf = self
                        .world
                        .entity_dynamics
                        .get(&(actor_name.to_string(), h))
                        .copied()
                        .unwrap_or(0.0);
                    if nf > 0.0 {
                        *ai_flag_out = nf.round() as i32;
                    }
                }
            }
            "RPG.GameCore.SelectAISkillTarget" => {
                if let Some(sk_name) = obj.get("SkillName").and_then(Value::as_str) {
                    if !sk_name.is_empty() {
                        let is_friend = skills_by_key.get(sk_name).is_some_and(|m| {
                            m.skill_target_type.contains("Friend")
                                || m.target_type.contains("Friend")
                        });
                        let cands: Vec<String> = if is_friend {
                            self.world
                                .entities
                                .iter()
                                .filter(|e| {
                                    e.is_enemy
                                        && !e.is_countdown
                                        && !e.is_unselectable
                                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                                })
                                .map(|e| e.name.clone())
                                .collect()
                        } else {
                            self.living_allies_ordered()
                        };
                        let filtered = if let Some(sel) = obj.get("Selector") {
                            self.apply_ai_skill_selector(&cands, sel, ai_ctx)
                        } else {
                            cands
                        };
                        if !filtered.is_empty() {
                            selected_targets.insert(sk_name.to_string(), filtered);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn execute_enemy_ai_turn(&mut self, actor_name: &str) -> Result<(), String> {
        let Some(mut state) = self.enemy_ai_states.remove(actor_name) else {
            return Ok(());
        };
        let turn_plan_idx: Option<usize> = {
            let now_av = self.world.current_av;
            let mut chosen: Option<usize> = None;
            for (idx, (p_av, p_enemy, _)) in self.enemy_target_plan.iter().enumerate() {
                if self.enemy_target_plan_used.contains(&idx) {
                    continue;
                }
                if (p_av - now_av).abs() < 1.0 && p_enemy == actor_name {
                    chosen = Some(idx);
                    break;
                }
            }
            if chosen.is_none() {
                for (idx, (p_av, p_enemy, _)) in self.enemy_target_plan.iter().enumerate() {
                    if self.enemy_target_plan_used.contains(&idx) {
                        continue;
                    }
                    if (p_av - now_av).abs() < 1.0 && p_enemy.is_empty() {
                        chosen = Some(idx);
                        break;
                    }
                }
            }
            if let Some(idx) = chosen {
                self.enemy_target_plan_used.insert(idx);
            }
            chosen
        };
        if !state.fast_action_provider_synced {
            state.fast_action_provider_synced = true;
            if (!self.enemy_windwalk_names.is_empty() || self.has_windwalk_events)
                && self.check_enemy_windwalk(actor_name)
            {
                self.grant_fast_action(actor_name, actor_name)?;
            }
        }
        if !self.enemy_attack_skip_plan.is_empty() {
            let has_dynamic_ai_flag = state.spec.decisions.iter().any(|d| {
                d.next_ai_flag.is_some()
                    || d.root_task
                        .get("TaskList")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter().any(|t| {
                                t.get("$type").and_then(Value::as_str)
                                    == Some("RPG.GameCore.SetDynamicValueByAddValue")
                            })
                        })
                        .unwrap_or(false)
            });
            let has_any_damage_skill = state
                .spec
                .skills_by_key
                .values()
                .any(|sk| !sk.is_passive && sk.has_damage);
            if has_any_damage_skill
                && !has_dynamic_ai_flag
                && self.should_skip_enemy_attack(actor_name, self.world.current_av)
            {
                state.turn_count += 1;
                if !self.enemy_windwalk_names.is_empty() || self.has_windwalk_events {
                    let alive_enemies: Vec<String> = self
                        .world
                        .entities
                        .iter()
                        .filter(|e| {
                            e.is_enemy
                                && e.current_hp > 0.0
                                && (e.name == actor_name
                                    || self.enemy_ai_states.contains_key(&e.name))
                        })
                        .map(|e| e.name.clone())
                        .collect();
                    for ally_name in alive_enemies {
                        if self.check_enemy_windwalk(&ally_name) {
                            self.grant_fast_action(&ally_name, actor_name)?;
                        }
                    }
                }
                let tpl_id = self
                    .world
                    .get_entity(actor_name)
                    .map(|e| e.monster_template_id)
                    .unwrap_or(0);
                let sup_skills: Vec<(String, i32)> = state
                    .spec
                    .skills_by_key
                    .iter()
                    .filter(|(_, sk)| !sk.is_passive && !sk.has_damage && !sk.trigger_key.is_empty())
                    .map(|(k, sk)| (k.clone(), sk.skill_id))
                    .collect();
                for (sk_key, sk_id) in sup_skills {
                    state
                        .skill_last_used_turn
                        .insert(sk_key.clone(), state.turn_count);
                    self.world.skill_usage_turn.insert(
                        (actor_name.to_string(), sk_key.clone()),
                        self.world.current_turn_id,
                    );
                    let gkey = if sk_id > 0 {
                        (sk_id, String::new())
                    } else {
                        (-tpl_id, sk_key)
                    };
                    self.world
                        .global_skill_usage_turn
                        .insert(gkey, self.world.current_turn_id);
                }
                self.enemy_ai_states.insert(actor_name.to_string(), state);
                return Ok(());
            }
        }
        let cur_phase = self
            .world
            .get_entity(actor_name)
            .map(|e| e.monster_phase.max(1))
            .unwrap_or(1);
        if state.phase != cur_phase {
            state.phase = cur_phase;
            state.ai_flag = 1;
        }
        let h_aiflag = dotnet_hash("AIFlag");
        let vm_flag = self
            .world
            .entity_dynamics
            .get(&(actor_name.to_string(), h_aiflag))
            .copied()
            .unwrap_or(0.0);
        if vm_flag > 0.0 {
            state.ai_flag = vm_flag.round() as i32;
        }
        let has_vm_om = self
            .world
            .modifier_engine
            .has_modifier(actor_name, "OneMorePerTurn", None);
        if has_vm_om
            || state.vm_manages_one_more
            || self
                .world
                .modifier_engine
                .one_more_per_turn_owners
                .contains(actor_name)
        {
            state.vm_manages_one_more = true;
            state.has_one_more = has_vm_om;
        }

        let mut can_one_more = state.has_one_more;
        let mut next_turn_one_more = state.has_one_more;
        let mut pending_skills: Vec<String> = Vec::new();
        let mut action_idx: usize = 0;
        let mut sub_idx: usize = 0;

        loop {
            let alive = self
                .world
                .get_entity(actor_name)
                .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
            if !alive {
                break;
            }
            if pending_skills.is_empty() {
                if action_idx >= 8 {
                    break;
                }
                let has_rt_om = self
                    .world
                    .modifier_engine
                    .has_modifier(actor_name, "OneMore", None);
                if action_idx == 1 && !can_one_more && !has_rt_om {
                    break;
                }
                if action_idx >= 2 && !has_rt_om {
                    break;
                }
                action_idx += 1;
                if action_idx >= 2 && has_rt_om {
                    let uids = self
                        .world
                        .modifier_engine
                        .get_owner_modifier_uids(actor_name, Some("OneMore"));
                    let mut decremented = false;
                    if action_idx == 2 {
                        if let Some(&uid) = uids.first() {
                            if let Some(m) = self.world.modifier_engine.get_modifier_mut(uid) {
                                if let Some(lt) = m.life_time {
                                    if lt >= 2.0 {
                                        m.life_time = Some(lt - 1.0);
                                        decremented = true;
                                    }
                                }
                            }
                        }
                    }
                    if !decremented {
                        let bundle = self.world.bundle.clone();
                        for uid in uids {
                            self.world.modifier_engine.destroy_modifier(&bundle, uid);
                        }
                    }
                }

                let vm_flag2 = self
                    .world
                    .entity_dynamics
                    .get(&(actor_name.to_string(), h_aiflag))
                    .copied()
                    .unwrap_or(0.0);
                if vm_flag2 > 0.0 {
                    state.ai_flag = vm_flag2.round() as i32;
                } else {
                    self.world
                        .entity_dynamics
                        .insert((actor_name.to_string(), h_aiflag), state.ai_flag as f64);
                }
                let prev_ai_flag = state.ai_flag;
                state.turn_count += 1;

                self.world.sync_views();
                let eval_ctx = ExecutionContext::new(actor_name.to_string(), "");
                let mut matched_idx: Option<usize> = None;
                let mut best_score = -1.0_f64;
                for (idx, dec) in state.spec.decisions.iter().enumerate() {
                    if !dec.matches_phase(state.phase) {
                        continue;
                    }
                    if let Some(fc) = dec.ai_flag_condition {
                        if fc != state.ai_flag {
                            continue;
                        }
                    }
                    if !state.passes_usability(dec) {
                        continue;
                    }
                    if !dec.condition_predicates.is_empty() {
                        let mut ok = true;
                        for pred in &dec.condition_predicates {
                            if !eval_predicate(&self.world, Some(pred), &eval_ctx).unwrap_or(false)
                            {
                                ok = false;
                                break;
                            }
                        }
                        if !ok {
                            continue;
                        }
                    } else if dec.ai_flag_condition.is_none() && dec.usability_axes.is_empty() {
                        continue;
                    }
                    if dec.success_score > best_score {
                        best_score = dec.success_score;
                        matched_idx = Some(idx);
                    }
                }
                if matched_idx.is_none() {
                    for (idx, dec) in state.spec.decisions.iter().enumerate() {
                        if dec.matches_phase(state.phase)
                            && dec.ai_flag_condition == Some(state.ai_flag)
                            && state.passes_usability(dec)
                        {
                            matched_idx = Some(idx);
                            break;
                        }
                    }
                }
                if matched_idx.is_none() {
                    for (idx, dec) in state.spec.decisions.iter().enumerate() {
                        if dec.matches_phase(state.phase)
                            && dec.ai_flag_condition == Some(state.ai_flag)
                        {
                            matched_idx = Some(idx);
                            break;
                        }
                    }
                }
                if matched_idx.is_none() {
                    for (idx, dec) in state.spec.decisions.iter().enumerate() {
                        if dec.matches_phase(state.phase) && state.passes_usability(dec) {
                            matched_idx = Some(idx);
                            break;
                        }
                    }
                }
                if matched_idx.is_none() {
                    for (idx, dec) in state.spec.decisions.iter().enumerate() {
                        if dec.matches_phase(state.phase) {
                            matched_idx = Some(idx);
                            break;
                        }
                    }
                }
                let Some(d_idx) = matched_idx else {
                    break;
                };
                let dec = state.spec.decisions[d_idx].clone();
                if let Some(nf) = dec.next_ai_flag {
                    state.ai_flag = nf;
                }
                for sk_nm in &dec.use_skills {
                    state
                        .skill_last_used_turn
                        .insert(sk_nm.clone(), state.turn_count);
                }
                let mut chosen_keys: Vec<String> = dec.use_skills.clone();
                if chosen_keys.is_empty() && !state.spec.override_ai_skill_sequence.is_empty() {
                    let seq = &state.spec.override_ai_skill_sequence;
                    let sid = seq[(state.turn_count.max(1) as usize - 1) % seq.len()];
                    if let Some((k, _)) = state
                        .spec
                        .skills_by_key
                        .iter()
                        .find(|(_, v)| v.skill_id == sid)
                    {
                        chosen_keys.push(k.clone());
                    }
                }
                if !dec.root_task.is_null() {
                    let root_type = dec
                        .root_task
                        .get("$type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let root_tasks_val = if !root_type.is_empty()
                        && root_type != "RPG.GameCore.SequenceConfig"
                    {
                        Value::Array(vec![dec.root_task.clone()])
                    } else {
                        dec.root_task
                            .get("TaskList")
                            .cloned()
                            .unwrap_or(Value::Array(Vec::new()))
                    };
                    let has_dynamic_root = root_tasks_val
                        .as_array()
                        .map(|arr| {
                            arr.iter().any(|t| {
                                matches!(
                                    t.get("$type").and_then(Value::as_str),
                                    Some(
                                        "RPG.GameCore.PredicateTaskList"
                                            | "RPG.GameCore.Retarget"
                                            | "RPG.GameCore.SetDynamicValueByAddValue"
                                            | "RPG.GameCore.SequenceConfig"
                                    )
                                )
                            })
                        })
                        .unwrap_or(false);
                    let mut ai_ctx = ExecutionContext::new(actor_name.to_string(), "");
                    ai_ctx.ability_target_ids = vec![actor_name.to_string()];
                    ai_ctx.modifier_owner_id = Some(actor_name.to_string());
                    if has_dynamic_root {
                        state.ai_flag = prev_ai_flag;
                        self.world
                            .entity_dynamics
                            .insert((actor_name.to_string(), h_aiflag), prev_ai_flag as f64);
                        let mut dyn_skills = Vec::new();
                        self.eval_ai_root_task(
                            actor_name,
                            &root_tasks_val,
                            &state.spec.skills_by_key,
                            &mut ai_ctx,
                            &mut dyn_skills,
                            &mut can_one_more,
                            &mut next_turn_one_more,
                            &mut state.ai_flag,
                            &mut state.ai_selected_targets,
                        )?;
                        if !dyn_skills.is_empty() {
                            chosen_keys = dyn_skills;
                        }
                    } else {
                        self.world
                            .entity_dynamics
                            .insert((actor_name.to_string(), h_aiflag), state.ai_flag as f64);
                        if let Some(arr) = root_tasks_val.as_array() {
                            for t in arr {
                                let tt = t.get("$type").and_then(Value::as_str).unwrap_or("");
                                if matches!(
                                    tt,
                                    "RPG.GameCore.AddModifier" | "RPG.GameCore.RemoveModifier"
                                ) {
                                    let mut dummy = Vec::new();
                                    self.eval_ai_root_task(
                                        actor_name,
                                        t,
                                        &state.spec.skills_by_key,
                                        &mut ai_ctx,
                                        &mut dummy,
                                        &mut can_one_more,
                                        &mut next_turn_one_more,
                                        &mut state.ai_flag,
                                        &mut state.ai_selected_targets,
                                    )?;
                                } else if matches!(
                                    tt,
                                    "RPG.GameCore.DefineDynamicValue"
                                        | "RPG.GameCore.SetDynamicValue"
                                ) {
                                    let dk = t
                                        .get("DynamicKey")
                                        .and_then(|v| v.get("Value").and_then(Value::as_str))
                                        .unwrap_or("");
                                    if dk != "AIFlag" {
                                        self.world.execute_task(t, &mut ai_ctx)?;
                                    }
                                } else if tt == "RPG.GameCore.SelectAISkillTarget" {
                                    let mut dummy = Vec::new();
                                    self.eval_ai_root_task(
                                        actor_name,
                                        t,
                                        &state.spec.skills_by_key,
                                        &mut ai_ctx,
                                        &mut dummy,
                                        &mut can_one_more,
                                        &mut next_turn_one_more,
                                        &mut state.ai_flag,
                                        &mut state.ai_selected_targets,
                                    )?;
                                }
                            }
                        }
                    }
                }
                if chosen_keys.is_empty() {
                    break;
                }
                pending_skills.extend(chosen_keys);
            }
            if pending_skills.is_empty() {
                break;
            }
            let sk_key = pending_skills.remove(0);
            let Some(sk_meta) = state.spec.skills_by_key.get(&sk_key).cloned() else {
                continue;
            };
            if sk_meta.is_passive {
                continue;
            }
            sub_idx += 1;
            self.action_seq += 1;
            self.av_batch_seq += 1;
            self.world.pending_turn_reset_distance = Some(10000.0 * sk_meta.delay_ratio);
            let ai_picked = state
                .ai_selected_targets
                .remove(&sk_key)
                .unwrap_or_default();
            let targets = self.resolve_enemy_skill_targets(
                actor_name,
                &sk_meta,
                &ai_picked,
                sub_idx.saturating_sub(1),
                turn_plan_idx,
            );
            self.world.skill_usage_turn.insert(
                (actor_name.to_string(), sk_key.clone()),
                self.world.current_turn_id,
            );
            let tpl_id = self
                .world
                .get_entity(actor_name)
                .map(|e| e.monster_template_id)
                .unwrap_or(0);
            let gkey = if sk_meta.skill_id > 0 {
                (sk_meta.skill_id, String::new())
            } else {
                (-tpl_id, sk_key.clone())
            };
            self.world
                .global_skill_usage_turn
                .insert(gkey, self.world.current_turn_id);
            self.world
                .skill_meta_for_cooldown
                .entry((actor_name.to_string(), sk_key.clone()))
                .or_insert((sk_meta.skill_id, tpl_id));
            let dmg_before = self.world.damage_log.len();
            if self.world.track_action_tags {
                self.world.action_template_tags.clear();
            }
            let prev_enemy_sp_hit_base = self.world.current_enemy_sp_hit_base;
            let prev_enemy_has_damage = self.world.oracle.current_enemy_skill_has_damage;
            let prev_enemy_plan_idx = self.world.oracle.current_enemy_plan_idx;
            self.world.current_enemy_sp_hit_base = sk_meta.sp_hit_base;
            self.world.oracle.current_enemy_skill_has_damage = sk_meta.has_damage;
            self.world.oracle.current_enemy_sub_idx = sub_idx.saturating_sub(1);
            self.world.oracle.current_enemy_plan_idx = turn_plan_idx;
            let frame_res = self.execute_skill_frame(
                actor_name,
                &sk_meta.entry_ability,
                &sk_key,
                targets,
                "Skill",
                "Skill",
                false,
            );
            self.world.current_enemy_sp_hit_base = prev_enemy_sp_hit_base;
            self.world.oracle.current_enemy_skill_has_damage = prev_enemy_has_damage;
            self.world.oracle.current_enemy_plan_idx = prev_enemy_plan_idx;
            frame_res?;
            if self.world.score_only {
                self.record_turn_score(actor_name, "EnemySkill", None);
            } else {
                let dmg_dealt: f64 = self.world.damage_log[dmg_before..]
                    .iter()
                    .map(|r| r.breakdown.final_damage)
                    .sum();
                let mut logged_targets: Vec<String> = Vec::new();
                for r in &self.world.damage_log[dmg_before..] {
                    if !logged_targets.contains(&r.target_id) {
                        logged_targets.push(r.target_id.clone());
                    }
                }
                self.turn_log.push(TurnEventRecord {
                    turn_id: self.world.current_turn_id,
                    action_seq: self.action_seq,
                    wave: self.world.current_wave,
                    av: self.world.current_av,
                    cycle: self.current_cycle(),
                    actor_name: actor_name.to_string(),
                    action_kind: "EnemySkill".to_string(),
                    ability_name: sk_meta.entry_ability,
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

            if state.vm_manages_one_more
                || self
                    .world
                    .modifier_engine
                    .one_more_per_turn_owners
                    .contains(actor_name)
            {
                state.vm_manages_one_more = true;
                if !self
                    .world
                    .modifier_engine
                    .has_modifier(actor_name, "OneMorePerTurn", None)
                {
                    can_one_more = false;
                    next_turn_one_more = false;
                } else {
                    next_turn_one_more = true;
                }
            }
            let has_rt_om_next = self
                .world
                .modifier_engine
                .has_modifier(actor_name, "OneMore", None);
            let has_next_sub_action = !pending_skills.is_empty()
                || (action_idx == 1 && (can_one_more || has_rt_om_next))
                || (action_idx >= 2 && action_idx < 8 && has_rt_om_next);
            if has_next_sub_action || self.world.scheduler.has_pending() {
                let mut sub_ctx = ExecutionContext::new(actor_name.to_string(), "");
                sub_ctx.param_entity_id = Some(actor_name.to_string());
                self.world
                    .dispatch_event("OnListenBeforeTurnPhase1End", None, &mut sub_ctx)?;
            }
            self.drain_scheduler()?;
            if self.auto_ult {
                self.enqueue_ready_ultimates();
            }
            if self.replay_plan.is_some() {
                self.replay_on_sub_action_end(actor_name, has_next_sub_action)?;
            }
            self.drain_scheduler()?;
            if sub_idx >= 32 {
                break;
            }
        }

        if state.vm_manages_one_more
            || self
                .world
                .modifier_engine
                .one_more_per_turn_owners
                .contains(actor_name)
        {
            state.vm_manages_one_more = true;
            state.has_one_more = self
                .world
                .modifier_engine
                .has_modifier(actor_name, "OneMorePerTurn", None);
        } else {
            state.has_one_more = next_turn_one_more;
        }
        if self
            .world
            .modifier_engine
            .has_modifier(actor_name, "MCommon_FastAction", None)
        {
            let uids = self
                .world
                .modifier_engine
                .get_owner_modifier_uids(actor_name, Some("MCommon_FastAction"));
            let bundle = self.world.bundle.clone();
            for uid in uids {
                self.world.modifier_engine.destroy_modifier(&bundle, uid);
            }
            self.world.pending_turn_reset_distance = Some(0.0);
        }
        self.enemy_ai_states.insert(actor_name.to_string(), state);
        Ok(())
    }

}
