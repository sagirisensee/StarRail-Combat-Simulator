//! V2 Ground-Truth Replay & Intervention Driver for `TurnSimulator`.
//!
//! Handles deterministic V2 replay queues (player turns, ultimates, Aha Skill41 turns,
//! BattleEvent decisions, and enemy attack-skip / windwalk plans).

use crate::priority_table::ActionKind;
use crate::simulator::TurnSimulator;
use crate::vm::target_alias::ExecutionContext;
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone)]
pub struct ReplayUltEntry {
    pub master_idx: usize,
    pub av: f64,
    pub actor: String,
    pub kind: String,
    pub skill_id: i32,
    pub turn_owner: String,
    pub turn_seq: i32,
    pub between_enemy_sub_actions: bool,
    pub after_elation_skill: bool,
    pub target_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct ReplayTurnMeta {
    pub master_idx: usize,
    pub av: f64,
    pub actor: String,
    pub turn_seq: i32,
}

#[derive(Debug, Clone)]
pub struct ReplayActionEntry {
    pub master_idx: usize,
    pub av: f64,
    pub actor: String,
    pub kind: String,
    pub skill_id: i32,
    pub target_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct ReplayPlan {
    pub ult_queue: std::collections::VecDeque<ReplayUltEntry>,
    pub turn_meta: Vec<ReplayTurnMeta>,
    pub fired_master: FxHashSet<usize>,
    pub player_actors: FxHashSet<String>,
    pub enemy_names: FxHashSet<String>,
    pub actor_queues: FxHashMap<String, std::collections::VecDeque<ReplayActionEntry>>,
    pub servant_insert_queues: FxHashMap<String, std::collections::VecDeque<ReplayActionEntry>>,
    pub servant_skill02_ids: FxHashMap<String, i32>,
    pub timeline_turn_seqs: Vec<i32>,
    pub ults_matched: usize,
    pub turns_matched: usize,
    pub sp_granted: i32,
    pub ult_energy_granted: f64,
    pub popped_turns: Vec<(String, String, usize, f64, f64)>,
}

#[derive(Debug, Clone)]
pub struct ReplayBattleEventAction {
    pub av: f64,
    pub battle_event_id: i32,
    pub skill_id: i32,
    pub target_name: String,
    pub used: bool,
}

#[derive(Debug, Clone)]
pub struct ReplayAhaTurn {
    pub av: f64,
    pub fixed_laugh_points: f64,
    pub bounces: Vec<(String, String, bool)>,
    pub triggered: bool,
    pub checked: bool,
}


impl TurnSimulator {
    pub fn set_enemy_attack_skip_plan(&mut self, entries: Vec<(f64, String)>) {
        self.enemy_attack_skip_plan = entries;
    }

    pub fn set_enemy_windwalk_plan(
        &mut self,
        windwalk_names: Vec<String>,
        windwalk_events: Vec<(f64, String)>,
    ) {
        self.enemy_windwalk_names = windwalk_names.into_iter().collect();
        self.has_windwalk_events = !windwalk_events.is_empty();
        self.enemy_windwalk_events = windwalk_events;
    }

    pub(crate) fn check_enemy_windwalk(&mut self, eagle_name: &str) -> bool {
        if !self.has_windwalk_events {
            return self.enemy_windwalk_names.contains(eagle_name);
        }
        let cur_av = self.world.current_av;
        let next_av = if self.world.get_entity(eagle_name).is_some() {
            cur_av + self.entity_remaining_av(eagle_name)
        } else {
            cur_av
        };
        let mut matched_idx: Option<usize> = None;
        for (i, (ww_av, ww_name)) in self.enemy_windwalk_events.iter().enumerate() {
            if ww_name != eagle_name {
                continue;
            }
            if *ww_av < cur_av - 0.15 {
                continue;
            }
            if (next_av - *ww_av).abs() <= 5.0 || (cur_av - *ww_av).abs() <= 0.15 {
                matched_idx = Some(i);
                break;
            }
        }
        if let Some(i) = matched_idx {
            self.enemy_windwalk_events.remove(i);
            return true;
        }
        false
    }

    pub(crate) fn should_skip_enemy_attack(&self, actor_name: &str, av: f64) -> bool {
        self.enemy_attack_skip_plan.iter().any(|(s_av, s_name)| {
            (av - *s_av).abs() < 0.05 && (s_name.is_empty() || s_name == actor_name)
        })
    }

    pub(crate) fn grant_fast_action(&mut self, target_name: &str, caster_name: &str) -> Result<(), String> {
        if !target_name.is_empty()
            && !self
                .world
                .modifier_engine
                .has_modifier(target_name, "MCommon_FastAction", None)
        {
            self.world
                .grant_modifier_simple(target_name, caster_name, "MCommon_FastAction")?;
        }
        Ok(())
    }

    pub fn set_battle_event_action_plan(&mut self, entries: Vec<(f64, i32, i32, String)>) {
        self.battle_event_action_plan = entries
            .into_iter()
            .map(|(av, battle_event_id, skill_id, target_name)| ReplayBattleEventAction {
                av,
                battle_event_id,
                skill_id,
                target_name,
                used: false,
            })
            .collect();
    }

    pub fn set_replay_aha_plan(
        &mut self,
        entries: Vec<(f64, f64, Vec<(String, String, bool)>)>,
    ) {
        self.replay_aha_plan = entries
            .into_iter()
            .map(|(av, fixed_laugh_points, bounces)| ReplayAhaTurn {
                av,
                fixed_laugh_points,
                bounces,
                triggered: false,
                checked: false,
            })
            .collect();
    }

    pub fn peek_next_aha_av(&self, now0: f64, landing_av: f64) -> Option<f64> {
        let mut best: Option<f64> = None;
        for rec in &self.replay_aha_plan {
            if rec.triggered || rec.checked {
                continue;
            }
            if now0 + 1e-6 < rec.av && rec.av < landing_av - 1e-6 {
                if best.is_none() || rec.av < best.unwrap() {
                    best = Some(rec.av);
                }
            }
        }
        best
    }

    pub(crate) fn ensure_aha_battle_event(&mut self) -> Result<Option<String>, String> {
        const AHA_EVENT_ID: i32 = 70001;
        if let Some(e) = self
            .world
            .entities
            .iter()
            .find(|e| e.is_battle_event && e.avatar_id as i32 == AHA_EVENT_ID)
        {
            return Ok(Some(e.name.clone()));
        }
        let create_task = serde_json::json!({
            "$type": "RPG.GameCore.CreateBattleEvent",
            "EventID": {"IsDynamic": false, "FixedValue": {"Value": AHA_EVENT_ID}}
        });
        let mut ctx = ExecutionContext::new("__LEVEL__".to_string(), "__aha_driver__".to_string());
        self.world.execute_tasks(&[create_task], &mut ctx)?;
        let found = self
            .world
            .entities
            .iter()
            .find(|e| e.is_battle_event && e.avatar_id as i32 == AHA_EVENT_ID)
            .map(|e| e.name.clone());
        if let Some(ref be_name) = found {
            if let Some(e) = self.world.get_entity_mut(be_name) {
                e.have_action_delay = false;
                e.distance_remaining = 1e12;
                e.action_state_false_keys
                    .insert("__aha_driver_parked__".to_string());
            }
            self.world.ready_queue.retain(|n| n != be_name);
            self.world.natural_due_names.remove(be_name);
        }
        Ok(found)
    }

    pub(crate) fn run_single_aha_turn(
        &mut self,
        fixed_laugh_points: f64,
        bounces: Vec<(String, String, bool)>,
    ) -> Result<(), String> {
        let Some(be_name) = self.ensure_aha_battle_event()? else {
            return Ok(());
        };
        self.action_seq += 1;
        let mut aha_tb_ctx = ExecutionContext::new("阿哈".to_string(), "".to_string());
        aha_tb_ctx.param_entity_id = Some("阿哈".to_string());
        self.world
            .dispatch_event("OnListenTurnBegin", None, &mut aha_tb_ctx)?;
        let prev_in_elation = self.world.in_elation_time;
        let prev_override = self.world.elation_time_override_points;
        let h_no_consume = crate::expr::dotnet_hash("ElationTime_IsNoConsume");
        let prev_no_consume = self
            .world
            .entity_dynamics
            .get(&(be_name.clone(), h_no_consume))
            .copied()
            .unwrap_or(0.0);
        if fixed_laugh_points > 0.0 {
            self.world.in_elation_time = true;
            self.world.elation_time_override_points = fixed_laugh_points;
            self.world
                .entity_dynamics
                .insert((be_name.clone(), h_no_consume), 1.0);
        }
        self.world.oracle.aha_active = true;
        self.world.oracle.aha_be_name = be_name.clone();
        self.world.oracle.aha_bounces = bounces;
        self.world.oracle.aha_bounce_cursor = 0;
        *self.world.oracle.aha_current_bounce.borrow_mut() = None;

        let res = (|| -> Result<(), String> {
            self.execute_skill_frame(
                &be_name,
                "BattleEventAbility_Elation_00_Skill41_Phase1",
                "Skill41",
                vec![be_name.clone()],
                "Elation",
                "ElationDamage",
                false,
            )?;
            let mut p1_ctx = ExecutionContext::new("__LEVEL__".to_string(), "".to_string());
            p1_ctx.param_entity_id = Some("__LEVEL__".to_string());
            self.world
                .dispatch_event("OnListenBeforeTurnPhase1End", None, &mut p1_ctx)?;
            Ok(())
        })();

        self.world.oracle.aha_active = false;
        *self.world.oracle.aha_current_bounce.borrow_mut() = None;
        self.world.in_elation_time = prev_in_elation;
        self.world.elation_time_override_points = prev_override;
        if fixed_laugh_points > 0.0 {
            self.world
                .entity_dynamics
                .insert((be_name.clone(), h_no_consume), prev_no_consume);
        }
        self.world.settle_attack_boundary()?;
        self.drain_scheduler()?;
        let mut te_ctx = ExecutionContext::new("阿哈".to_string(), "".to_string());
        te_ctx.param_entity_id = Some("阿哈".to_string());
        self.world
            .dispatch_event("OnListenTurnEnd", None, &mut te_ctx)?;
        if let Some(cur_ent) = self.world.current_turn_entity.clone() {
            let mut tb_ctx = ExecutionContext::new(cur_ent.clone(), "".to_string());
            tb_ctx.param_entity_id = Some(cur_ent);
            self.world
                .dispatch_event("OnListenTurnBegin", None, &mut tb_ctx)?;
        }
        self.drain_scheduler()?;
        if self.can_transition_wave() {
            self.transition_to_next_wave()?;
        }
        res
    }

    pub fn fire_due_aha_turns(&mut self) -> Result<usize, String> {
        let cur_av = self.world.current_av;
        for rec in &mut self.replay_aha_plan {
            if (rec.av - cur_av).abs() <= 1e-5 {
                rec.checked = true;
            }
        }
        if self.in_aha_dispatch {
            return Ok(0);
        }
        self.in_aha_dispatch = true;
        let mut fired = 0usize;
        let mut err: Option<String> = None;
        let n = self.replay_aha_plan.len();
        for i in 0..n {
            if self.replay_aha_plan[i].triggered {
                continue;
            }
            if cur_av >= self.replay_aha_plan[i].av - 1e-6 {
                self.replay_aha_plan[i].triggered = true;
                let flp = self.replay_aha_plan[i].fixed_laugh_points;
                let bounces = self.replay_aha_plan[i].bounces.clone();
                if let Err(e) = self.run_single_aha_turn(flp, bounces) {
                    err = Some(e);
                    break;
                }
                fired += 1;
            }
        }
        self.in_aha_dispatch = false;
        if let Some(e) = err {
            return Err(e);
        }
        Ok(fired)
    }

    pub fn pop_replay_battle_event_decision(
        &mut self,
        actor_name: &str,
    ) -> Option<(ActionKind, Option<Vec<String>>)> {
        let ent = self.world.get_entity(actor_name)?;
        if !ent.is_battle_event {
            return None;
        }
        let be_aid = ent.avatar_id as i32;
        let now_av = self.world.current_av;
        for entry in &mut self.battle_event_action_plan {
            if entry.used {
                continue;
            }
            if entry.battle_event_id == be_aid && (now_av - entry.av).abs() <= 0.25 {
                entry.used = true;
                let kind = match entry.skill_id % 100 {
                    2 => ActionKind::Skill,
                    3 => ActionKind::Ultimate,
                    _ => ActionKind::Basic,
                };
                let tgts = if entry.target_name.is_empty() {
                    None
                } else {
                    Some(vec![entry.target_name.clone()])
                };
                return Some((kind, tgts));
            }
        }
        None
    }

    pub fn set_replay_plan(&mut self, plan: ReplayPlan) {
        self.replay_plan = Some(plan);
    }

    pub fn mark_replay_master_fired(&mut self, master_idx: usize) {
        if let Some(plan) = self.replay_plan.as_mut() {
            plan.fired_master.insert(master_idx);
        }
    }

    pub fn replay_ults_matched(&self) -> usize {
        self.replay_plan.as_ref().map_or(0, |p| p.ults_matched)
    }

    pub fn replay_turns_matched(&self) -> usize {
        self.replay_plan.as_ref().map_or(0, |p| p.turns_matched)
    }

    pub fn drain_replay_popped_turns(&mut self) -> Vec<(String, String, usize, f64, f64)> {
        self.replay_plan
            .as_mut()
            .map(|p| std::mem::take(&mut p.popped_turns))
            .unwrap_or_default()
    }

    pub fn pop_replay_actor_decision(
        &mut self,
        actor_name: &str,
        require_due: bool,
    ) -> Option<(ActionKind, Option<Vec<String>>)> {
        if self
            .world
            .get_entity(actor_name)
            .is_some_and(|e| e.is_battle_event)
        {
            return self.pop_replay_battle_event_decision(actor_name);
        }
        if self
            .world
            .modifier_engine
            .has_behavior_flag(actor_name, "DisableAction", None)
            || self.world.get_entity(actor_name).is_some_and(|e| {
                e.skip_current_turn || (e.current_hp <= 0.0 && !e.is_infinite_hp)
            })
        {
            return None;
        }
        let now_av = self.world.current_av;
        let plan = self.replay_plan.as_mut()?;
        let has_actor_q = plan
            .actor_queues
            .get(actor_name)
            .is_some_and(|q| !q.is_empty());
        if !has_actor_q {
            let sq = plan.servant_insert_queues.get_mut(actor_name)?;
            let front = sq.front()?;
            if require_due && (front.av - now_av).abs() > 0.25 {
                return None;
            }
            let head = sq.pop_front()?;
            let static_s2_id = plan.servant_skill02_ids.get(actor_name).copied().unwrap_or(0);
            plan.fired_master.insert(head.master_idx);
            plan.popped_turns.push((
                actor_name.to_string(),
                head.kind.clone(),
                plan.turns_matched,
                head.av,
                now_av,
            ));
            let cur_s2_key = self
                .world
                .control_skill_mapping
                .get(&(actor_name.to_string(), "ControlSkill02".to_string()))
                .cloned()
                .unwrap_or_else(|| "Skill02".to_string());
            let sv_avatar_id = self
                .world
                .get_entity(actor_name)
                .map(|e| e.avatar_id as i32)
                .unwrap_or(0);
            let dyn_s2_id = self
                .world
                .servant_blueprints
                .get(&sv_avatar_id)
                .or_else(|| {
                    self.world
                        .servant_blueprints
                        .values()
                        .find(|bp| bp.name == actor_name)
                })
                .and_then(|bp| bp.skill_ids_by_key.get(&cur_s2_key).copied())
                .unwrap_or(0);
            let s2_id = if dyn_s2_id > 0 { dyn_s2_id } else { static_s2_id };
            let dec_kind = if s2_id > 0 && head.skill_id == s2_id {
                ActionKind::Skill
            } else {
                ActionKind::MemospriteSkill
            };
            return Some((dec_kind, head.target_ids));
        }
        let q = plan.actor_queues.get_mut(actor_name)?;
        let front = q.front()?;
        if require_due && (front.av - now_av).abs() > 0.25 {
            return None;
        }
        let head = q.pop_front()?;
        plan.fired_master.insert(head.master_idx);
        plan.turns_matched += 1;
        plan.popped_turns.push((
            actor_name.to_string(),
            head.kind.clone(),
            plan.turns_matched,
            head.av,
            now_av,
        ));
        let is_skill = head.kind == "skill";
        let is_assist = head.kind == "assist";
        let tgts = head.target_ids;
        if is_assist {
            self.pending_replay_assist_skill_id = Some(head.skill_id);
            return Some((ActionKind::Skill, tgts));
        }
        if is_skill {
            let ss_sp_delta = self
                .skill_sets
                .get(actor_name)
                .map(|ss| ss.skill_sp_delta)
                .unwrap_or(-1);
            let sp_cost = if ss_sp_delta < 0 { -ss_sp_delta } else { 0 };
            let extra_bp = self
                .world
                .entity_boost_points
                .get(actor_name)
                .copied()
                .unwrap_or(0.0)
                .max(0.0) as i32;
            if sp_cost > 0 && (self.world.sp.current_sp + extra_bp) < sp_cost {
                let deficit = sp_cost - (self.world.sp.current_sp + extra_bp);
                if deficit > 0 {
                    self.world.sp.generate(deficit, actor_name, "轨迹回放强制补足", now_av);
                    if let Some(plan) = self.replay_plan.as_mut() {
                        plan.sp_granted += deficit;
                    }
                }
            }
        }
        let dec_kind = if is_skill {
            ActionKind::Skill
        } else {
            ActionKind::Basic
        };
        Some((dec_kind, tgts))
    }

    pub fn replay_on_auto_chained_skill(&mut self, actor_name: &str, skill_id: i32) {
        let now_av = self.world.current_av;
        let Some(plan) = self.replay_plan.as_mut() else {
            return;
        };
        if let Some(q) = plan.actor_queues.get_mut(actor_name) {
            if let Some(front) = q.front() {
                if (front.av - now_av).abs() <= 0.25 && (front.skill_id == skill_id || skill_id == 0) {
                    if let Some(head) = q.pop_front() {
                        plan.fired_master.insert(head.master_idx);
                        plan.turns_matched += 1;
                    }
                    return;
                }
            }
        }
        if let Some(sq) = plan.servant_insert_queues.get_mut(actor_name) {
            if let Some(front) = sq.front() {
                if (front.av - now_av).abs() <= 0.25 && (front.skill_id == skill_id || skill_id == 0) {
                    if let Some(head) = sq.pop_front() {
                        plan.fired_master.insert(head.master_idx);
                    }
                    return;
                }
            }
        }
        if let Some(front) = plan.ult_queue.front() {
            if front.actor == actor_name
                && (front.av - now_av).abs() <= 0.25
                && (front.skill_id == skill_id || skill_id == 0)
            {
                if let Some(head) = plan.ult_queue.pop_front() {
                    plan.fired_master.insert(head.master_idx);
                    plan.ults_matched += 1;
                }
            }
        }
    }

    pub fn peek_replay_ult(&mut self, check_av: Option<f64>) -> Option<(usize, f64, String, String, bool)> {
        let head = self.replay_plan.as_ref()?.ult_queue.front()?.clone();
        let av = check_av.unwrap_or(self.world.current_av);
        let blocked = self.replay_ult_blocked(&head, av, false);
        Some((
            head.master_idx,
            head.av,
            head.actor,
            head.turn_owner,
            blocked,
        ))
    }

    pub(crate) fn enemy_name_matches_owner(entity_name: &str, u_owner: &str) -> bool {
        if u_owner.is_empty() {
            return false;
        }
        if u_owner.chars().last().is_some_and(|c| c.is_ascii_digit()) {
            entity_name.replace('_', "") == u_owner.replace('_', "")
        } else {
            entity_name.starts_with(u_owner)
        }
    }

    pub(crate) fn replay_spirit_due(&mut self, actor: &str, skill_id: i32) -> bool {
        let (is_memo, alive, dist, avatar_id) = match self.world.get_entity(actor) {
            Some(e) => (e.is_memosprite, e.current_hp > 0.0, e.distance_remaining, e.avatar_id as i32),
            None => return false,
        };
        if !is_memo || !alive {
            return false;
        }
        if skill_id > 0 {
            let cur_s1_key = self
                .world
                .control_skill_mapping
                .get(&(actor.to_string(), "ControlSkill01".to_string()))
                .cloned()
                .unwrap_or_else(|| "Skill01".to_string());
            let dyn_s1_id = self
                .world
                .servant_blueprints
                .get(&avatar_id)
                .or_else(|| {
                    self.world
                        .servant_blueprints
                        .values()
                        .find(|bp| bp.name == actor)
                })
                .and_then(|bp| bp.skill_ids_by_key.get(&cur_s1_key).copied())
                .unwrap_or(0);
            if dyn_s1_id > 0 && dyn_s1_id != skill_id {
                return false;
            }
        }
        if self.world.ready_queue.iter().any(|n| n == actor) {
            return true;
        }
        if dist <= 5.0 {
            return true;
        }
        self.peek_next_actor().as_deref() == Some(actor)
    }

    pub fn should_fire_pre_turn_ults(&self, actor_name: &str) -> bool {
        if self.world.current_av < 1e-4 {
            return true;
        }
        let Some(plan) = self.replay_plan.as_ref() else {
            return false;
        };
        let Some(head) = plan.ult_queue.front() else {
            return false;
        };
        let (is_enemy, is_memosprite) = self
            .world
            .get_entity(actor_name)
            .map(|e| (e.is_enemy, e.is_memosprite))
            .unwrap_or((false, false));
        if is_enemy {
            return false;
        }
        if head.turn_owner == actor_name {
            return true;
        }
        if is_memosprite && head.turn_owner == "环境/插队" {
            for sq in plan.servant_insert_queues.values() {
                if let Some(sp) = sq.front() {
                    if sp.actor == actor_name && (sp.av - head.av).abs() <= 0.5 {
                        let sp_ts = plan
                            .timeline_turn_seqs
                            .get(sp.master_idx)
                            .copied()
                            .unwrap_or(-1);
                        if sp_ts >= head.turn_seq {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    pub(crate) fn replay_ult_blocked(&mut self, entry: &ReplayUltEntry, now_av: f64, allow_cur_enemy: bool) -> bool {
        if self.replay_plan.is_none() {
            return false;
        }
        if now_av > entry.av + 15.0 {
            return false;
        }
        let cur_turn = self.world.current_turn_entity.clone();
        let cur_turn_is_enemy = cur_turn
            .as_deref()
            .and_then(|c| self.world.get_entity(c))
            .is_some_and(|e| e.is_enemy);
        let cur_turn_is_countdown = cur_turn
            .as_deref()
            .and_then(|c| self.world.get_entity(c))
            .is_some_and(|e| e.is_countdown);
        let u_owner = &entry.turn_owner;
        let owner_is_player = self
            .replay_plan
            .as_ref()
            .is_some_and(|p| p.player_actors.contains(u_owner));
        if cur_turn_is_enemy && owner_is_player && (now_av - entry.av).abs() <= 0.5 {
            return true;
        }
        if !allow_cur_enemy
            && cur_turn_is_enemy
            && !u_owner.is_empty()
            && !owner_is_player
            && (now_av - entry.av).abs() <= 0.5
            && now_av <= entry.av + 1e-4
            && cur_turn
                .as_deref()
                .is_some_and(|c| Self::enemy_name_matches_owner(c, u_owner))
        {
            return true;
        }
        let cur_matches_owner = allow_cur_enemy
            && cur_turn_is_enemy
            && !u_owner.is_empty()
            && cur_turn
                .as_deref()
                .is_some_and(|c| Self::enemy_name_matches_owner(c, u_owner));
        let u_actor_full = if entry.kind == "common_ult" {
            let ok = self.world.can_cast_common_skill(&entry.actor, entry.skill_id);
            if (now_av - entry.av).abs() <= 0.5 && !ok {
                return true;
            }
            ok
        } else {
            let req = self.ultimate_energy_required(&entry.actor);
            req > 0.0
                && self
                    .world
                    .get_entity(&entry.actor)
                    .is_some_and(|e| e.energy >= req - 1e-6)
        };
        if !u_owner.is_empty()
            && !owner_is_player
            && (now_av - entry.av).abs() <= 0.5
            && !(cur_matches_owner && u_actor_full)
        {
            let candidate_enemies: Vec<(String, f64)> = self
                .world
                .entities
                .iter()
                .filter(|e| {
                    cur_turn.as_deref() != Some(e.name.as_str())
                        && e.is_enemy
                        && e.current_hp > 0.0
                        && Self::enemy_name_matches_owner(&e.name, u_owner)
                })
                .map(|e| (e.name.clone(), e.distance_remaining))
                .collect();
            for (ename, dist) in candidate_enemies {
                let spd = self.entity_speed(&ename);
                if spd > 0.0 && now_av + dist / spd <= entry.av + 1e-4 {
                    return true;
                }
            }
        }
        if u_owner.starts_with("UID_") && now_av < entry.av - 1e-4 {
            return true;
        }
        if self
            .world
            .get_entity(&entry.actor)
            .is_some_and(|e| e.avatar_change_target_id.is_some())
        {
            return true;
        }
        if owner_is_player && (now_av - entry.av).abs() <= 0.5 {
            if self
                .world
                .modifier_engine
                .has_behavior_flag(u_owner, "DisableAction", None)
            {
                return true;
            }
        }
        if let Some(plan) = self.replay_plan.as_ref() {
            if owner_is_player
                && (now_av - entry.av).abs() <= 0.5
                && cur_turn.as_deref() != Some(u_owner.as_str())
            {
                let owner_already_fired = plan.turn_meta.iter().any(|tm| {
                    tm.turn_seq == entry.turn_seq
                        && tm.actor == *u_owner
                        && plan.fired_master.contains(&tm.master_idx)
                });
                if plan.turn_meta.iter().any(|tm| {
                    (tm.master_idx < entry.master_idx
                        || (!owner_already_fired && tm.actor == *u_owner))
                        && !plan.fired_master.contains(&tm.master_idx)
                        && tm.turn_seq == entry.turn_seq
                }) {
                    return true;
                }
            }
            for tm in &plan.turn_meta {
                if tm.master_idx >= entry.master_idx {
                    break;
                }
                if !plan.fired_master.contains(&tm.master_idx) && (tm.av - entry.av).abs() <= 0.5 {
                    return true;
                }
            }
        }
        let spirit_heads: Vec<(usize, f64, String, i32)> = self
            .replay_plan
            .as_ref()
            .map(|p| {
                p.servant_insert_queues
                    .values()
                    .filter_map(|sq| {
                        sq.front()
                            .map(|h| (h.master_idx, h.av, h.actor.clone(), h.skill_id))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (sp_order, sp_av, sp_actor, sp_sid) in spirit_heads {
            if sp_order < entry.master_idx
                && (sp_av - entry.av).abs() <= 0.5
                && self.replay_spirit_due(&sp_actor, sp_sid)
            {
                return true;
            }
            let (sp_turn_seq, no_earlier_same_ts) = self
                .replay_plan
                .as_ref()
                .map(|p| {
                    let sts = p.timeline_turn_seqs.get(sp_order).copied().unwrap_or(-1);
                    let no_early = !(0..entry.master_idx).any(|k| {
                        p.timeline_turn_seqs.get(k).copied().unwrap_or(-1) == entry.turn_seq
                    });
                    (sts, no_early)
                })
                .unwrap_or((-1, false));
            if u_owner == "环境/插队"
                && entry.av > 1e-4
                && (sp_turn_seq == entry.turn_seq
                    || (sp_turn_seq > entry.turn_seq && no_earlier_same_ts))
                && (sp_av - entry.av).abs() <= 0.5
                && cur_turn.as_deref() != Some(sp_actor.as_str())
                && self.replay_spirit_due(&sp_actor, sp_sid)
            {
                return true;
            }
        }
        if u_owner == "环境/插队"
            && entry.av > 1e-4
            && (now_av - entry.av).abs() <= 0.5
            && !cur_turn_is_countdown
        {
            let player_cd_names: Vec<String> = self
                .world
                .entities
                .iter()
                .filter(|e| {
                    e.is_countdown
                        && !e.is_enemy
                        && e.current_hp > 0.0
                        && e.master_name.as_deref().is_some_and(|m| {
                            self.replay_plan
                                .as_ref()
                                .is_some_and(|p| p.player_actors.contains(m))
                        })
                })
                .map(|e| e.name.clone())
                .collect();
            for cd_name in player_cd_names {
                if self.world.ready_queue.iter().any(|n| n == &cd_name)
                    || self.entity_remaining_av(&cd_name) <= 1e-3
                {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn replay_has_living_non_controller_enemy(&self) -> bool {
        self.world.entities.iter().any(|e| {
            e.is_enemy
                && !e.is_stage_controller
                && (e.current_hp > 0.0 || e.is_infinite_hp)
        })
    }

    pub(crate) fn replay_dispatch_ult_item(&mut self, item: ReplayUltEntry) -> Result<bool, String> {
        if self.can_transition_wave() {
            self.transition_to_next_wave()?;
        }
        if item.kind == "common_ult" {
            let ok = self.cast_common_skill(&item.actor, item.skill_id)?;
            if self.can_transition_wave() {
                self.transition_to_next_wave()?;
            }
            if ok {
                if let Some(plan) = self.replay_plan.as_mut() {
                    plan.ults_matched += 1;
                }
            }
            return Ok(ok);
        }
        let req = self.ultimate_energy_required(&item.actor);
        if req > 0.0 {
            if let Some(ent) = self.world.get_entity_mut(&item.actor) {
                let deficit = req - ent.energy;
                if deficit > 1e-4 {
                    ent.energy = req;
                    if let Some(plan) = self.replay_plan.as_mut() {
                        plan.ult_energy_granted += deficit;
                    }
                }
            }
        }
        let ok = self.cast_ultimate(&item.actor, item.target_ids)?;
        if self.can_transition_wave() {
            self.transition_to_next_wave()?;
        }
        if ok {
            if let Some(plan) = self.replay_plan.as_mut() {
                plan.ults_matched += 1;
            }
        }
        Ok(ok)
    }

    pub fn replay_fire_due_ults(&mut self, allow_cur_enemy: bool) -> Result<(), String> {
        loop {
            let now_av = self.world.current_av;
            let Some(head) = self
                .replay_plan
                .as_ref()
                .and_then(|p| p.ult_queue.front())
                .cloned()
            else {
                return Ok(());
            };
            if head.av > now_av + 1e-4
                || self.replay_ult_blocked(&head, now_av, allow_cur_enemy)
                || (head.after_elation_skill
                    && self.world.scheduler.has_pending_non_immediate())
            {
                break;
            }
            if self.world.current_turn_entity.is_none() {
                let next_actor = self.peek_next_actor();
                let peek_av = self.peek_landing_av();
                if next_actor.as_deref() == Some(head.turn_owner.as_str())
                    && !head.turn_owner.is_empty()
                    && (head.av - now_av).abs() <= 0.25
                    && peek_av <= now_av + 1e-4
                {
                    break;
                }
            }
            let next_ok = if allow_cur_enemy && !head.between_enemy_sub_actions {
                if head.kind == "common_ult" {
                    self.world.can_cast_common_skill(&head.actor, head.skill_id)
                } else {
                    self.can_cast_ultimate(&head.actor)
                }
            } else {
                true
            };
            if !next_ok {
                break;
            }
            let item = match self.replay_plan.as_mut().and_then(|p| p.ult_queue.pop_front()) {
                Some(it) => it,
                None => break,
            };
            if let Some(plan) = self.replay_plan.as_mut() {
                plan.fired_master.insert(item.master_idx);
            }
            self.replay_dispatch_ult_item(item)?;
        }
        Ok(())
    }

    pub fn replay_drain_remaining_ults(&mut self, av_budget: f64) -> Result<(), String> {
        loop {
            let should_pop = self
                .replay_plan
                .as_ref()
                .and_then(|p| p.ult_queue.front())
                .is_some_and(|head| head.av <= av_budget + 1e-4);
            if !should_pop {
                break;
            }
            let item = match self.replay_plan.as_mut().and_then(|p| p.ult_queue.pop_front()) {
                Some(it) => it,
                None => break,
            };
            if let Some(plan) = self.replay_plan.as_mut() {
                plan.fired_master.insert(item.master_idx);
            }
            self.replay_dispatch_ult_item(item)?;
        }
        Ok(())
    }

    pub(crate) fn replay_on_drain_boundary(&mut self) {
        if self.replay_plan.is_none() {
            return;
        }
        if self.world.scheduler.continuous_action_hold() {
            return;
        }
        if !self.replay_has_living_non_controller_enemy() {
            return;
        }
        if let Some(cur_t) = self.world.current_turn_entity.as_deref() {
            if let Some(e) = self.world.get_entity(cur_t) {
                if e.is_enemy {
                    return;
                }
                if self.world.pending_turn_reset_distance.is_some_and(|d| d <= 1e-6)
                    || (e.distance_remaining <= 1e-6
                        && !self.world.scheduler.has_pending())
                {
                    return;
                }
            }
        }
        let now_av = self.world.current_av;
        loop {
            let Some(head) = self
                .replay_plan
                .as_ref()
                .and_then(|p| p.ult_queue.front())
                .cloned()
            else {
                return;
            };
            let can_req = if head.av > now_av + 1e-4 {
                false
            } else if head.kind == "common_ult" {
                false
            } else if head.turn_owner == "环境/插队"
                && self.world.scheduler.has_pending_ahead_of_staging_ult()
            {
                false
            } else if head.after_elation_skill
                && self.world.scheduler.has_pending_non_immediate()
            {
                false
            } else if self.replay_ult_blocked(&head, now_av, false) {
                false
            } else if !self.can_cast_ultimate(&head.actor) {
                false
            } else if self.pending_ult_actors.contains(&head.actor) {
                false
            } else {
                true
            };
            if !can_req {
                break;
            }
            let item = match self.replay_plan.as_mut().and_then(|p| p.ult_queue.pop_front()) {
                Some(it) => it,
                None => break,
            };
            if !self.request_ultimate(&item.actor, item.target_ids.clone()) {
                if let Some(plan) = self.replay_plan.as_mut() {
                    plan.ult_queue.push_front(item);
                }
                break;
            }
            let cur_name = self.world.current_turn_entity.clone().unwrap_or_default();
            let cur_dist = self
                .world
                .current_turn_entity
                .as_deref()
                .and_then(|n| self.world.get_entity(n))
                .map_or(-1.0, |e| e.distance_remaining);
            if self.world.diag.trace_enabled {
                self.world.diag.delay_diag.push((
                    self.world.current_av,
                    item.actor.clone(),
                    cur_dist,
                    self.world.pending_turn_reset_distance.unwrap_or(-1.0),
                    format!(
                        "drain_ult(d={:.1},pr={:.1},hn={},hp={})",
                        cur_dist,
                        self.world.pending_turn_reset_distance.unwrap_or(-1.0),
                        self.world.scheduler.has_pending_non_immediate(),
                        self.world.scheduler.has_pending(),
                    ),
                    cur_name,
                    self.world.ready_queue.clone(),
                ));
            }
            if let Some(plan) = self.replay_plan.as_mut() {
                plan.fired_master.insert(item.master_idx);
                plan.ults_matched += 1;
            }
        }
    }

    pub(crate) fn replay_on_sub_action_end(
        &mut self,
        actor_name: &str,
        has_next_sub_action: bool,
    ) -> Result<(), String> {
        if self.replay_plan.is_none() || !has_next_sub_action {
            return Ok(());
        }
        let is_enemy = self
            .world
            .get_entity(actor_name)
            .is_some_and(|e| e.is_enemy);
        if !is_enemy {
            return Ok(());
        }
        let now_av = self.world.current_av;
        let head_info = self
            .replay_plan
            .as_ref()
            .and_then(|p| p.ult_queue.front())
            .map(|h| {
                (
                    h.actor.clone(),
                    h.av,
                    h.between_enemy_sub_actions,
                    h.turn_owner.clone(),
                    h.kind.clone(),
                )
            });
        let Some((h_actor, h_av, h_betw, h_ow, h_kind)) = head_info else {
            return Ok(());
        };
        let can_cast = self.can_cast_ultimate(&h_actor);
        if self.world.diag.trace_enabled {
            let cur_e = self
                .world
                .get_entity(&h_actor)
                .map(|e| e.energy)
                .unwrap_or(-1.0);
            let req_e = self.ultimate_energy_required(&h_actor);
            self.world.diag.delay_diag.push((
                now_av,
                actor_name.to_string(),
                cur_e,
                req_e,
                format!(
                    "sub_end(head={}@{:.4},betw={},ow={},can={})",
                    h_actor, h_av, h_betw, h_ow, can_cast
                ),
                h_actor.clone(),
                vec![format!("E={:.2}/{:.2}", cur_e, req_e)],
            ));
        }
        let ready = h_betw && h_av <= now_av + 1e-4 && h_kind != "common_ult" && can_cast;
        if ready {
            self.replay_fire_due_ults(true)?;
        }
        Ok(())
    }

    pub(crate) fn replay_on_turn_action_completed(
        &mut self,
        actor_name: &str,
        pre_turn_end: bool,
    ) -> Result<(), String> {
        if self.replay_plan.is_none() {
            return Ok(());
        }
        if pre_turn_end && !self.replay_has_living_non_controller_enemy() {
            return Ok(());
        }
        let is_enemy = self
            .world
            .get_entity(actor_name)
            .is_some_and(|e| e.is_enemy);
        let act_clean = actor_name.replace('_', "");
        loop {
            let now_av = self.world.current_av;
            let Some(head) = self
                .replay_plan
                .as_ref()
                .and_then(|p| p.ult_queue.front())
                .cloned()
            else {
                return Ok(());
            };
            let matches = if head.av > now_av + 1e-4 || (pre_turn_end && head.kind == "common_ult") {
                false
            } else {
                let owner_match = (pre_turn_end && !is_enemy && head.turn_owner == actor_name)
                    || (!pre_turn_end
                        && (head.actor == actor_name || head.kind == "common_ult")
                        && head.turn_owner == actor_name)
                    || (is_enemy
                        && !head.turn_owner.is_empty()
                        && if head
                            .turn_owner
                            .chars()
                            .last()
                            .is_some_and(|c| c.is_ascii_digit())
                        {
                            act_clean == head.turn_owner.replace('_', "")
                        } else {
                            actor_name.starts_with(&head.turn_owner)
                        });
                owner_match && !self.replay_ult_blocked(&head, now_av, pre_turn_end)
            };
            if !matches {
                break;
            }
            let item = match self.replay_plan.as_mut().and_then(|p| p.ult_queue.pop_front()) {
                Some(it) => it,
                None => break,
            };
            if let Some(plan) = self.replay_plan.as_mut() {
                plan.fired_master.insert(item.master_idx);
            }
            self.replay_dispatch_ult_item(item)?;
        }
        Ok(())
    }

    pub(crate) fn replay_on_pre_turn_end(&mut self, actor_name: &str) -> Result<(), String> {
        if self.replay_plan.is_none() {
            return Ok(());
        }
        let (alive, skip_reset, suppressed, saved_pre) = match self.world.get_entity(actor_name) {
            Some(e) => (
                e.current_hp > 0.0,
                e.skip_reset_dist_on_turn_end,
                !e.action_state_false_keys.is_empty(),
                e.distance_remaining,
            ),
            None => (false, false, false, 0.0),
        };
        if alive && !skip_reset {
            let pre_rolled = !suppressed && saved_pre > 1e-6 && saved_pre < 1e5;
            let base_d = self
                .world
                .pending_turn_reset_distance
                .unwrap_or(if pre_rolled { saved_pre } else { 10000.0 });
            if let Some(e) = self.world.get_entity_mut(actor_name) {
                e.distance_remaining = base_d;
            }
            self.replay_on_turn_action_completed(actor_name, true)?;
            let cur_d = self
                .world
                .get_entity(actor_name)
                .map_or(base_d, |e| e.distance_remaining);
            let delta_d = cur_d - base_d;
            if delta_d.abs() > 1e-6 {
                self.world.pending_turn_reset_distance = Some((base_d + delta_d).max(0.0));
            } else if self.world.pending_turn_reset_distance.is_none() && pre_rolled {
                self.world.pending_turn_reset_distance = Some(saved_pre);
            }
            if suppressed {
                if let Some(e) = self.world.get_entity_mut(actor_name) {
                    e.distance_remaining = saved_pre;
                }
            }
            return Ok(());
        }
        self.replay_on_turn_action_completed(actor_name, true)
    }

}
