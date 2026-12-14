//! Pure Rust Honkai: Star Rail Turn & AV Scheduling Battle Simulator (`TurnSimulator`, Phase 2 Part 3).
//!
//! 1-to-1 structural and semantic parity with `simulator/core.py::TurnSimulator`:
//! - Exact AV runway advancement & `round(remaining_av, 4)` due-turn scanning
//! - Exact tie-breaking: `(round4(remaining_av), -speed, -av_tie_epoch, spawn_seq)`
//! - Exact Ready Queue insertion (`notify_entity_ready` with `allow_jump_natural`)
//! - Full turn lifecycle: `TurnBegin` (`tick_on_turn_begin`, `OnPhase1`, `OnTurnBegin`, enemy break recovery)
//!   -> Primary Action (policy / SP fallback / `BattleWorld::execute_ability`)
//!   -> Auto-Ultimate & `ActionScheduler` drain
//!   -> `TurnEnd` (`tick_on_turn_end`, `ModifierEngine::tick_life_step("TurnEnd")`, `OnTurnEnd`, distance reset)
//! - Multi-wave encounter transition (`WaveSpec`) with AV reset on wave clear
//! - Full `Clone` support for zero-allocation-overhead FreeRun beam search & parallel rollouts

use crate::entity::{Entity, EntityId};
use crate::expr::dotnet_hash;
use crate::priority_table::{ActionKind, ActionScheduleCategory, FollowUpPhase};
use crate::scheduler::{
    PopResult, ScheduledActionIntent, SchedulerEntityInfo, SchedulerWorld,
    MAX_SCHEDULED_ACTIONS_PER_DRAIN,
};
use crate::status::StatType;
use crate::vm::executor::{
    BattleWorld, PendingElationUnit, PendingInsertAction, SummonMonsterBlueprint,
};
use crate::vm::predicates::{eval_predicate, PredicateWorld};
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

/// Per-entity ConfigAbility bindings for Basic / Skill / Ultimate / Talent / Technique / Enemy AI.
#[derive(Debug, Clone, Default)]
pub struct ActorSkillSet {
    pub basic_ability: String,
    pub basic_sp_delta: i32,
    pub skill_ability: String,
    pub skill_sp_delta: i32,
    pub ult_ability: String,
    pub talent_ability: String,
    pub technique_ability: String,
    pub enemy_skills: Vec<String>,
    pub skill_abilities_by_key: FxHashMap<String, String>,
    pub skill_sp_bases: FxHashMap<String, f64>,
    pub skill_sp_needs: FxHashMap<String, f64>,
    pub skill_target_infos: FxHashMap<String, Value>,
}

impl ActorSkillSet {
    pub fn ally(
        basic: impl Into<String>,
        skill: impl Into<String>,
        ult: impl Into<String>,
    ) -> Self {
        Self {
            basic_ability: basic.into(),
            basic_sp_delta: 1,
            skill_ability: skill.into(),
            skill_sp_delta: -1,
            ult_ability: ult.into(),
            talent_ability: String::new(),
            technique_ability: String::new(),
            enemy_skills: Vec::new(),
            skill_abilities_by_key: FxHashMap::default(),
            skill_sp_bases: FxHashMap::default(),
            skill_sp_needs: FxHashMap::default(),
            skill_target_infos: FxHashMap::default(),
        }
    }

    pub fn enemy(skills: Vec<String>) -> Self {
        Self {
            enemy_skills: skills,
            ..Default::default()
        }
    }
}

/// Definition of a subsequent enemy wave for multi-wave encounters (MoC / AS / PF).
#[derive(Debug, Clone)]
pub struct WaveSpec {
    pub wave_index: i32,
    pub enemies: Vec<(Entity, ActorSkillSet)>,
    pub enemy_blueprints: Vec<(SummonMonsterBlueprint, i32)>,
    pub summon_blueprints: Vec<(i32, SummonMonsterBlueprint)>,
    pub is_moc: bool,
    pub is_infinite_wave: bool,
    pub infinite_wave_max_count: usize,
    pub infinite_wave_max_field: usize,
    pub wave_ability: Option<String>,
    pub wave_ability_params: Vec<f64>,
    pub clear_previous_ability: bool,
}

impl Default for WaveSpec {
    fn default() -> Self {
        Self {
            wave_index: 0,
            enemies: Vec::new(),
            enemy_blueprints: Vec::new(),
            summon_blueprints: Vec::new(),
            is_moc: true,
            is_infinite_wave: false,
            infinite_wave_max_count: 0,
            infinite_wave_max_field: 5,
            wave_ability: None,
            wave_ability_params: Vec::new(),
            clear_previous_ability: false,
        }
    }
}

/// Compact per-action record logged by `TurnSimulator`.
#[derive(Debug, Clone)]
pub struct TurnEventRecord {
    pub turn_id: i64,
    pub action_seq: u64,
    pub wave: i32,
    pub av: f64,
    pub cycle: i32,
    pub actor_name: String,
    pub action_kind: String,
    pub ability_name: String,
    pub sp_after: i32,
    pub damage_dealt: f64,
}

/// Summary returned by `TurnSimulator::run_until_av`.
#[derive(Debug, Clone)]
pub struct BattleSummary {
    pub total_turns: i64,
    pub total_actions: u64,
    pub final_av: f64,
    pub final_cycle: i32,
    pub final_wave: i32,
    pub total_damage: f64,
    pub total_hits: usize,
    pub victory: bool,
    pub defeat: bool,
}

#[derive(Debug, Clone)]
enum ScheduledPayload {
    Ultimate {
        actor_name: String,
        target_ids: Option<Vec<String>>,
    },
    Ability {
        actor_name: String,
        ability_name: String,
        target_ids: Vec<String>,
        skill_type: String,
        attack_type: String,
        dynamic_values: FxHashMap<i32, f64>,
        custom_strings: FxHashMap<String, String>,
        abort_behavior_flags: Vec<String>,
        active_predicate: Option<serde_json::Value>,
        pred_ctx: Option<ExecutionContext>,
    },
    ElationUnit {
        unit: PendingElationUnit,
    },
    EndElationTime {
        be_id: String,
        p_strs: Vec<String>,
    },
    InsertAction {
        action: PendingInsertAction,
    },
}

struct SimSchedulerWorld {
    entities: Vec<SchedulerEntityInfo>,
    wave_ready: bool,
    pending_deathrattle_together: i32,
}

impl SchedulerWorld for SimSchedulerWorld {
    fn entities(&self) -> &[SchedulerEntityInfo] {
        &self.entities
    }

    fn is_next_wave_ready_for_transition(&self) -> bool {
        self.wave_ready
    }

    fn pending_deathrattle_together(&self) -> i32 {
        self.pending_deathrattle_together
    }
}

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

/// Complete pure-Rust battle simulator with 1-to-1 parity to `simulator/core.py::TurnSimulator`.
#[derive(Debug, Clone)]
pub struct TurnSimulator {
    pub world: BattleWorld,
    pub auto_ult: bool,
    pub battle_started: bool,

    av_tie_epoch: FxHashMap<String, u64>,
    spawn_seq: FxHashMap<String, usize>,
    next_spawn_seq: usize,

    pub action_seq: u64,
    av_batch_seq: u64,
    turn_began_broken: bool,
    turn_primary_action_done: bool,

    pub skill_sets: FxHashMap<String, ActorSkillSet>,
    enemy_turn_cursor: FxHashMap<String, usize>,
    pub enemy_ai_states: FxHashMap<String, EnemyAIState>,
    pending_waves: Vec<WaveSpec>,
    pub active_wave_ability: Option<String>,

    next_payload_id: u64,
    scheduled_payloads: FxHashMap<u64, ScheduledPayload>,
    pending_ult_actors: FxHashSet<String>,
    elation_time_be_id: String,
    elation_time_p_strs: Vec<String>,
    elation_time_remaining: usize,
    elation_time_wait_end_fired: bool,

    pub turn_log: Vec<TurnEventRecord>,
    /// Optional V2 GT enemy target plan: `(av, enemy_name, sub_targets_per_sub_action)`.
    pub enemy_target_plan: Vec<(f64, String, Vec<Vec<String>>)>,
    pub enemy_target_plan_used: FxHashSet<usize>,
    /// Optional V2 GT interactive BattleEvent action plan (e.g. Gluttony 20042 Russian Roulette).
    pub battle_event_action_plan: Vec<ReplayBattleEventAction>,
    /// Optional V2 GT replay/intervention plan (drain-boundary, sub-action, pre-turn-end, post-turn ults).
    pub replay_plan: Option<ReplayPlan>,
    /// Optional V2 GT Aha (BattleEvent 70001) Skill41 interrupt turn plan.
    pub replay_aha_plan: Vec<ReplayAhaTurn>,
    in_aha_dispatch: bool,
    /// Optional V2 GT non-attack enemy turn skip plan: `(av, enemy_name)`.
    pub enemy_attack_skip_plan: Vec<(f64, String)>,
    /// Optional V2 GT enemy windwalk (`MCommon_FastAction`) fallback names & AV-keyed events.
    pub enemy_windwalk_names: FxHashSet<String>,
    pub enemy_windwalk_events: Vec<(f64, String)>,
    pub has_windwalk_events: bool,
}

impl Default for TurnSimulator {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnSimulator {
    pub fn new() -> Self {
        Self {
            world: BattleWorld::new(),
            auto_ult: true,
            battle_started: false,
            av_tie_epoch: FxHashMap::default(),
            spawn_seq: FxHashMap::default(),
            next_spawn_seq: 0,
            action_seq: 0,
            av_batch_seq: 0,
            turn_began_broken: false,
            turn_primary_action_done: false,
            skill_sets: FxHashMap::default(),
            enemy_turn_cursor: FxHashMap::default(),
            enemy_ai_states: FxHashMap::default(),
            pending_waves: Vec::new(),
            active_wave_ability: None,
            next_payload_id: 1,
            scheduled_payloads: FxHashMap::default(),
            pending_ult_actors: FxHashSet::default(),
            elation_time_be_id: String::new(),
            elation_time_p_strs: Vec::new(),
            elation_time_remaining: 0,
            elation_time_wait_end_fired: false,
            turn_log: Vec::new(),
            enemy_target_plan: Vec::new(),
            enemy_target_plan_used: FxHashSet::default(),
            battle_event_action_plan: Vec::new(),
            replay_plan: None,
            replay_aha_plan: Vec::new(),
            in_aha_dispatch: false,
            enemy_attack_skip_plan: Vec::new(),
            enemy_windwalk_names: FxHashSet::default(),
            enemy_windwalk_events: Vec::new(),
            has_windwalk_events: false,
        }
    }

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

    fn check_enemy_windwalk(&mut self, eagle_name: &str) -> bool {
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

    fn should_skip_enemy_attack(&self, actor_name: &str, av: f64) -> bool {
        self.enemy_attack_skip_plan.iter().any(|(s_av, s_name)| {
            (av - *s_av).abs() < 0.05 && (s_name.is_empty() || s_name == actor_name)
        })
    }

    fn grant_fast_action(&mut self, target_name: &str, caster_name: &str) -> Result<(), String> {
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

    fn ensure_aha_battle_event(&mut self) -> Result<Option<String>, String> {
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

    fn run_single_aha_turn(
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
        self.world.aha_active = true;
        self.world.aha_be_name = be_name.clone();
        self.world.aha_bounces = bounces;
        self.world.aha_bounce_cursor = 0;
        *self.world.aha_current_bounce.lock().unwrap() = None;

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

        self.world.aha_active = false;
        *self.world.aha_current_bounce.lock().unwrap() = None;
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

    fn resolve_battle_event_skill(
        &self,
        actor_name: &str,
        eff_kind: Option<ActionKind>,
    ) -> (String, String, String, Option<String>, bool) {
        let skills_map = self.world.battle_event_skills.get(actor_name);
        let default_key = self
            .world
            .battle_event_default_skill
            .get(actor_name)
            .cloned()
            .unwrap_or_else(|| "Skill01".to_string());
        let has_key = |k: &str| skills_map.is_some_and(|m| m.contains_key(k));
        let mapped_key = match eff_kind {
            Some(ActionKind::Skill) => {
                if let Some(m) = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.to_string(), "ControlSkill02".to_string()))
                    .filter(|k| has_key(k))
                {
                    m.clone()
                } else if has_key("Skill02") {
                    "Skill02".to_string()
                } else if let Some(m) = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.to_string(), "ControlSkill01".to_string()))
                    .filter(|k| has_key(k))
                {
                    m.clone()
                } else if let Some(k_bp) = skills_map.and_then(|m| {
                    m.iter()
                        .filter(|(_, meta)| meta.attack_type == "BPSkill")
                        .min_by(|a, b| a.0.cmp(b.0))
                        .map(|(k, _)| k.clone())
                }) {
                    k_bp
                } else {
                    default_key
                }
            }
            Some(ActionKind::Ultimate) => {
                if let Some(m) = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.to_string(), "ControlSkill03".to_string()))
                    .filter(|k| has_key(k))
                {
                    m.clone()
                } else if has_key("Skill03") {
                    "Skill03".to_string()
                } else {
                    default_key
                }
            }
            Some(ActionKind::Basic) => {
                if let Some(m) = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.to_string(), "ControlSkill01".to_string()))
                    .filter(|k| has_key(k))
                {
                    m.clone()
                } else if has_key("Skill01") {
                    "Skill01".to_string()
                } else {
                    default_key
                }
            }
            _ => self
                .world
                .control_skill_mapping
                .get(&(actor_name.to_string(), "ControlSkill01".to_string()))
                .filter(|k| has_key(k))
                .or_else(|| {
                    self.world
                        .control_skill_mapping
                        .get(&(actor_name.to_string(), "ControlSkill02".to_string()))
                        .filter(|k| has_key(k))
                })
                .or_else(|| {
                    self.world
                        .turn_control_skill_snapshot
                        .get(actor_name)
                        .filter(|k| has_key(k))
                })
                .cloned()
                .unwrap_or(default_key),
        };
        let meta_opt = skills_map.and_then(|m| {
            m.get(&mapped_key).or_else(|| m.values().next()).cloned()
        });
        let mut dummy_prefer_minion = false;
        let mut attack_type_override: Option<String> = None;
        let (ab, stype) = if let Some(meta) = meta_opt {
            if !meta.always_auto_lock && meta.attack_type != "BPSkill" {
                dummy_prefer_minion = true;
            }
            if !meta.attack_type.is_empty() {
                attack_type_override = Some(meta.attack_type);
            }
            let st = if !meta.skill_type.is_empty() {
                meta.skill_type
            } else {
                "Skill".to_string()
            };
            (meta.entry_ability, st)
        } else {
            (String::new(), "Skill".to_string())
        };
        (ab, stype, mapped_key, attack_type_override, dummy_prefer_minion)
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
        let tgts = head.target_ids;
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
                }
                return;
            }
        }
        if let Some(sq) = plan.servant_insert_queues.get_mut(actor_name) {
            if let Some(front) = sq.front() {
                if (front.av - now_av).abs() <= 0.25 && (front.skill_id == skill_id || skill_id == 0) {
                    if let Some(head) = sq.pop_front() {
                        plan.fired_master.insert(head.master_idx);
                    }
                }
            }
        }
    }

    fn execute_insert_single_action(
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
                    let _ = self.world.dispatch_listen_bp_change(actor_id, eff_sp);
                }
            } else if eff_sp > 0 {
                let gained = self.world.sp.generate(eff_sp, actor_id, "Skill", self.world.current_av);
                let _ = self.world.dispatch_listen_bp_change(actor_id, gained);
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
                let _ = self.world.dispatch_listen_bp_change(actor_id, gained);
            } else if eff_sp < 0 {
                if self.world.consume_sp_with_boost(actor_id, -eff_sp, "Basic") {
                    let _ = self.world.dispatch_listen_bp_change(actor_id, eff_sp);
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
        let targets = explicit_targets.unwrap_or_else(|| {
            self.resolve_skill_targets(actor_id, &cur_sk_key, &ability_name, is_enemy, false)
        });
        let dmg_before = self.world.damage_log.len();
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
            let ctrl_type = self
                .world
                .pending_use_skill_one_more
                .get_mut(actor_id)
                .map(|q| q.remove(0))
                .unwrap_or_else(|| "ControlSkill01".to_string());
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
                let sub_sk_key = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_id.to_string(), ctrl_type.clone()))
                    .cloned()
                    .unwrap_or_else(|| def_key.to_string());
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
            while self.world.scheduler.continuous_action_hold() {
                self.world.scheduler.release_continuous_action_hold();
            }
        }
        if self.world.merged_attack_scope_active && !self.world.scheduler.continuous_action_hold() {
            self.world.merged_attack_scope_active = false;
            self.world.settle_attack_boundary()?;
        }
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
        });
        Ok(true)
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

    fn enemy_name_matches_owner(entity_name: &str, u_owner: &str) -> bool {
        if u_owner.is_empty() {
            return false;
        }
        if u_owner.chars().last().is_some_and(|c| c.is_ascii_digit()) {
            entity_name.replace('_', "") == u_owner.replace('_', "")
        } else {
            entity_name.starts_with(u_owner)
        }
    }

    fn replay_spirit_due(&mut self, actor: &str, skill_id: i32) -> bool {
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

    fn replay_ult_blocked(&mut self, entry: &ReplayUltEntry, now_av: f64, allow_cur_enemy: bool) -> bool {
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
                if plan.turn_meta.iter().any(|tm| {
                    (tm.master_idx < entry.master_idx || tm.actor == *u_owner)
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

    fn replay_has_living_non_controller_enemy(&self) -> bool {
        self.world.entities.iter().any(|e| {
            e.is_enemy
                && !e.is_stage_controller
                && (e.current_hp > 0.0 || e.is_infinite_hp)
        })
    }

    fn can_transition_wave(&self) -> bool {
        !self.has_living_side(true)
            && !self.pending_waves.is_empty()
            && !self.world.has_infinite_monster_wave_left()
    }

    fn replay_dispatch_ult_item(&mut self, item: ReplayUltEntry) -> Result<bool, String> {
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

    fn replay_on_drain_boundary(&mut self) {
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
            if self.world.diag_trace_enabled {
                self.world.delay_diag.push((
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

    fn replay_on_sub_action_end(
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
        if self.world.diag_trace_enabled {
            let cur_e = self
                .world
                .get_entity(&h_actor)
                .map(|e| e.energy)
                .unwrap_or(-1.0);
            let req_e = self.ultimate_energy_required(&h_actor);
            self.world.delay_diag.push((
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

    fn replay_on_turn_action_completed(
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

    fn replay_on_pre_turn_end(&mut self, actor_name: &str) -> Result<(), String> {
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
            let base_d = self.world.pending_turn_reset_distance.unwrap_or(10000.0);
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

    pub fn sync_newly_summoned_enemies(&mut self) {
        if self.world.newly_summoned_enemies.is_empty() {
            return;
        }
        let spawned = std::mem::take(&mut self.world.newly_summoned_enemies);
        for (sname, ai_opt) in spawned {
            if !self.spawn_seq.contains_key(&sname) {
                self.next_spawn_seq += 1;
                self.spawn_seq.insert(sname.clone(), self.next_spawn_seq);
                self.av_tie_epoch.insert(sname.clone(), self.av_batch_seq);
            }
            if let Some(ai_json) = ai_opt {
                let _ = self.set_enemy_ai_json(&sname, &ai_json);
            }
        }
    }

    pub fn sync_newly_summoned_servants(&mut self) {
        if self.world.newly_summoned_servants.is_empty() {
            return;
        }
        let spawned = std::mem::take(&mut self.world.newly_summoned_servants);
        for (sname, bp) in spawned {
            if !self.spawn_seq.contains_key(&sname) {
                self.next_spawn_seq += 1;
                self.spawn_seq.insert(sname.clone(), self.next_spawn_seq);
                self.av_tie_epoch.insert(sname.clone(), self.av_batch_seq);
            }
            let ss = self.skill_sets.entry(sname).or_default();
            if !bp.basic_ability.is_empty() {
                ss.basic_ability = bp.basic_ability;
            }
            if !bp.skill_ability.is_empty() {
                ss.skill_ability = bp.skill_ability;
            }
            for (k, v) in bp.skill_abilities_by_key {
                ss.skill_abilities_by_key.insert(k, v);
            }
            for (k, v) in bp.skill_sp_bases {
                ss.skill_sp_bases.insert(k, v);
            }
            for (k, v) in bp.skill_target_infos {
                ss.skill_target_infos.insert(k, v);
            }
        }
    }

    #[inline]
    pub fn current_cycle(&self) -> i32 {
        if self.world.current_av <= 150.0 {
            0
        } else {
            1 + ((self.world.current_av - 150.0) / 100.0).floor() as i32
        }
    }

    pub fn add_entity(&mut self, entity: Entity, skills: ActorSkillSet) {
        let name = entity.name.clone();
        self.next_spawn_seq += 1;
        self.spawn_seq.insert(name.clone(), self.next_spawn_seq);
        let epoch = if self.battle_started {
            self.av_batch_seq
        } else {
            0
        };
        self.av_tie_epoch.insert(name.clone(), epoch);
        self.skill_sets.insert(name, skills);
        self.world.add_entity(entity);
    }

    pub fn set_entity_spawn_seq(&mut self, name: &str, spawn_seq: usize) {
        if let Some(e) = self.world.get_entity_mut(name) {
            e.spawn_seq = spawn_seq;
        }
        self.world.next_spawn_seq = self.world.next_spawn_seq.max(spawn_seq);
        self.spawn_seq.insert(name.to_string(), spawn_seq);
        self.next_spawn_seq = self.next_spawn_seq.max(spawn_seq);
        self.world.sync_views();
    }

    pub fn add_wave(&mut self, wave: WaveSpec) {
        self.pending_waves.push(wave);
        self.world.pending_wave_count = self.pending_waves.len();
    }

    pub fn set_active_wave_ability(&mut self, ab: Option<String>) {
        self.active_wave_ability = ab;
    }

    fn get_or_create_pending_wave_mut(&mut self, wave_index: i32) -> &mut WaveSpec {
        if let Some(pos) = self
            .pending_waves
            .iter()
            .position(|w| w.wave_index == wave_index)
        {
            return &mut self.pending_waves[pos];
        }
        self.pending_waves.push(WaveSpec {
            wave_index,
            ..WaveSpec::default()
        });
        self.world.pending_wave_count = self.pending_waves.len();
        self.pending_waves.last_mut().unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn configure_pending_wave(
        &mut self,
        wave_index: i32,
        is_moc: bool,
        is_infinite_wave: bool,
        infinite_wave_max_count: usize,
        infinite_wave_max_field: usize,
        wave_ability: Option<String>,
        wave_ability_params: Vec<f64>,
        clear_previous_ability: bool,
    ) {
        let w = self.get_or_create_pending_wave_mut(wave_index);
        w.is_moc = is_moc;
        w.is_infinite_wave = is_infinite_wave;
        w.infinite_wave_max_count = infinite_wave_max_count;
        w.infinite_wave_max_field = infinite_wave_max_field;
        w.wave_ability = wave_ability;
        w.wave_ability_params = wave_ability_params;
        w.clear_previous_ability = clear_previous_ability;
    }

    pub fn add_pending_wave_enemy_blueprint(
        &mut self,
        wave_index: i32,
        bp: SummonMonsterBlueprint,
        elite_group: i32,
    ) {
        let w = self.get_or_create_pending_wave_mut(wave_index);
        w.enemy_blueprints.push((bp, elite_group));
    }

    pub fn set_pending_wave_enemy_phases(
        &mut self,
        wave_index: i32,
        monster_id: i32,
        max_phase: i32,
        phase_max_hps: Vec<f64>,
        phase_max_toughnesses: Vec<f64>,
    ) {
        if let Some(w) = self
            .pending_waves
            .iter_mut()
            .find(|w| w.wave_index == wave_index)
        {
            for (bp, _) in &mut w.enemy_blueprints {
                if bp.monster_id == monster_id {
                    bp.max_phase = max_phase.max(phase_max_hps.len() as i32).max(1);
                    bp.phase_max_hps = phase_max_hps.clone();
                    bp.phase_max_toughnesses = phase_max_toughnesses.clone();
                }
            }
        }
    }

    pub fn add_pending_wave_summon_blueprint(
        &mut self,
        wave_index: i32,
        monster_id: i32,
        bp: SummonMonsterBlueprint,
    ) {
        let w = self.get_or_create_pending_wave_mut(wave_index);
        w.summon_blueprints.push((monster_id, bp));
    }

    /// Initialize battle: execute Techniques, Talent `OnAdd`, `OnEnterBattle`, and align starting MaxHP.
    pub fn start_battle(&mut self, use_techniques: bool) -> Result<(), String> {
        if self.battle_started {
            return Ok(());
        }
        let names: Vec<(String, bool)> = self
            .world
            .entities
            .iter()
            .map(|e| (e.name.clone(), e.is_enemy))
            .collect();

        if use_techniques {
            for (name, is_enemy) in &names {
                if *is_enemy {
                    continue;
                }
                let tech = self
                    .skill_sets
                    .get(name)
                    .map(|s| s.technique_ability.clone())
                    .unwrap_or_default();
                if !tech.is_empty() {
                    let targets = self.default_targets_for(name, false);
                    let mut ctx = ExecutionContext::new(name.clone(), tech.clone());
                    ctx.skill_target_ids = targets.clone();
                    ctx.ability_target_ids = targets;
                    ctx.current_skill_type = "Maze".to_string();
                    self.world.execute_ability(&tech, ctx, "OnStart")?;
                }
            }
        }

        // Apply Talent / Passive abilities (OnAdd)
        for (name, _) in &names {
            let talent = self
                .skill_sets
                .get(name)
                .map(|s| s.talent_ability.clone())
                .unwrap_or_default();
            if !talent.is_empty() {
                let ctx = ExecutionContext::new(name.clone(), talent.clone());
                self.world.execute_ability(&talent, ctx, "OnAdd")?;
            }
        }

        // Dispatch global OnEnterBattle
        let mut enter_ctx = ExecutionContext::new("__LEVEL__", "");
        self.world.dispatch_event("OnEnterBattle", None, &mut enter_ctx)?;

        // Align full-HP allies to their buffed MaxHP
        for (name, is_enemy) in &names {
            if !*is_enemy {
                let max_hp = self
                    .world
                    .calculate_entity_stat(name, StatType::MaxHpPercent, false, None);
                if let Some(e) = self.world.get_entity_mut(name) {
                    if e.base_max_hp > 0.0
                        && e.current_hp >= e.base_max_hp
                        && max_hp > 0.0
                        && max_hp.is_finite()
                    {
                        e.current_hp = max_hp;
                    }
                }
            }
        }

        self.battle_started = true;
        self.world.sync_views();
        Ok(())
    }

    fn entity_speed(&mut self, name: &str) -> f64 {
        self.world
            .calculate_entity_stat(name, StatType::Speed, false, None)
    }

    fn entity_remaining_av(&mut self, name: &str) -> f64 {
        let spd = self.entity_speed(name);
        self.world
            .get_entity(name)
            .map(|e| e.remaining_av(spd))
            .unwrap_or(f64::INFINITY)
    }

    #[inline]
    fn round4(v: f64) -> f64 {
        (v * 10000.0).round_ties_even() / 10000.0
    }

    /// Synchronize post-init `ready_queue` and `natural_due_names` from an initialized Python simulator.
    pub fn sync_ready_queue(&mut self, ready: Vec<String>, natural_due: Vec<String>) {
        self.world.ready_queue = ready;
        self.world.natural_due_names = natural_due.into_iter().collect();
    }

    /// Exact parity with `simulator/core.py::TurnSimulator::notify_entity_ready`.
    pub fn notify_entity_ready(&mut self, entity_name: &str, allow_jump_natural: bool) {
        self.world.notify_entity_ready(entity_name, allow_jump_natural);
    }

    fn alive_names(&self) -> Vec<String> {
        self.world
            .entities
            .iter()
            .filter(|e| e.current_hp > 0.0 || e.is_infinite_hp)
            .map(|e| e.name.clone())
            .collect()
    }

    fn has_living_side(&self, is_enemy: bool) -> bool {
        self.world.entities.iter().any(|e| {
            e.is_enemy == is_enemy
                && !e.is_countdown
                && !e.is_stage_controller
                && (e.current_hp > 0.0 || e.is_infinite_hp)
        })
    }

    fn is_entity_action_bar_frozen(&self, name: &str) -> bool {
        self.world
            .get_entity(name)
            .is_some_and(|e| e.is_action_bar_frozen())
    }

    fn scan_due_turns(&mut self, alive: &[String]) {
        let cur_name = self.world.current_turn_entity.clone();
        let mut due: Vec<(String, f64, f64, u64, usize)> = Vec::new();
        for name in alive {
            if cur_name.as_deref() == Some(name.as_str()) {
                continue;
            }
            if self.is_entity_action_bar_frozen(name) {
                continue;
            }
            if self.world.ready_queue.iter().any(|n| n == name) {
                continue;
            }
            let spd = self.entity_speed(name);
            if spd <= 0.0 {
                continue;
            }
            let rem = self.entity_remaining_av(name);
            if Self::round4(rem) <= 0.0 {
                let epoch = self.av_tie_epoch.get(name).copied().unwrap_or(0);
                let seq = self.spawn_seq.get(name).copied().unwrap_or(0);
                due.push((name.clone(), Self::round4(rem), spd, epoch, seq));
            }
        }
        if due.is_empty() {
            return;
        }
        due.sort_by(|a, b| {
            a.1.total_cmp(&b.1)
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| a.4.cmp(&b.4))
        });
        for (name, _, _, _, _) in due {
            self.world.natural_due_names.insert(name.clone());
            self.world.ready_queue.push(name);
        }
    }

    pub fn advance_clock(&mut self, delta_av: f64) {
        if delta_av <= 0.0 || !delta_av.is_finite() {
            return;
        }
        let speeds: Vec<(String, f64)> = self
            .world
            .entities
            .iter()
            .map(|e| e.name.clone())
            .collect::<Vec<_>>()
            .into_iter()
            .map(|n| {
                let s = self.entity_speed(&n);
                (n, s)
            })
            .collect();
        for (name, spd) in speeds {
            if let Some(e) = self.world.get_entity_mut(&name) {
                if e.is_action_bar_frozen() {
                    continue;
                }
                e.distance_remaining = (e.distance_remaining - spd * delta_av).max(0.0);
            }
        }
        self.world.current_av += delta_av;
        let delay_add = delta_av / 10.0;
        self.world.global_action_delay += delay_add;
        let mut gd_ctx = ExecutionContext::new("", "");
        gd_ctx.change_value = delay_add;
        gd_ctx.change_value2 = self.world.global_action_delay;
        let _ = self
            .world
            .dispatch_event("OnListenGlobalActionDelayChanged", None, &mut gd_ctx);
    }

    pub fn peek_landing_av(&mut self) -> f64 {
        if self.world.current_turn_entity.is_some() {
            return self.world.current_av;
        }
        let alive = self.alive_names();
        if alive.is_empty() {
            return self.world.current_av;
        }
        let alive_set: FxHashSet<String> = alive
            .iter()
            .filter(|n| !self.is_entity_action_bar_frozen(n))
            .cloned()
            .collect();
        self.world.ready_queue.retain(|n| alive_set.contains(n));
        self.world.natural_due_names.retain(|n| alive_set.contains(n));
        if self.world.ready_queue.is_empty() {
            self.scan_due_turns(&alive);
        }
        if !self.world.ready_queue.is_empty() {
            return self.world.current_av;
        }
        let mut min_av = f64::INFINITY;
        for name in &alive {
            if self.is_entity_action_bar_frozen(name) {
                continue;
            }
            let spd = self.entity_speed(name);
            if spd > 0.0 {
                let rem = self.entity_remaining_av(name);
                if rem < min_av {
                    min_av = rem;
                }
            }
        }
        if min_av.is_finite() {
            self.world.current_av + min_av
        } else {
            self.world.current_av
        }
    }

    pub fn peek_next_actor(&mut self) -> Option<String> {
        if let Some(ref cur) = self.world.current_turn_entity {
            return Some(cur.clone());
        }
        let alive = self.alive_names();
        if alive.is_empty() {
            return None;
        }
        let alive_set: FxHashSet<String> = alive
            .iter()
            .filter(|n| !self.is_entity_action_bar_frozen(n))
            .cloned()
            .collect();
        self.world.ready_queue.retain(|n| alive_set.contains(n));
        self.world.natural_due_names.retain(|n| alive_set.contains(n));
        if self.world.ready_queue.is_empty() {
            self.scan_due_turns(&alive);
        }
        if let Some(first) = self.world.ready_queue.first() {
            return Some(first.clone());
        }
        let mut best: Option<(String, f64, f64, u64, usize)> = None;
        for name in &alive {
            if self.is_entity_action_bar_frozen(name) {
                continue;
            }
            let spd = self.entity_speed(name);
            if spd <= 0.0 {
                continue;
            }
            let rem = Self::round4(self.entity_remaining_av(name));
            let epoch = self.av_tie_epoch.get(name).copied().unwrap_or(0);
            let seq = self.spawn_seq.get(name).copied().unwrap_or(0);
            let cand = (name.clone(), rem, spd, epoch, seq);
            let is_better = match &best {
                None => true,
                Some(b) => {
                    cand.1
                        .total_cmp(&b.1)
                        .then_with(|| b.2.total_cmp(&cand.2))
                        .then_with(|| b.3.cmp(&cand.3))
                        .then_with(|| cand.4.cmp(&b.4))
                        == std::cmp::Ordering::Less
                }
            };
            if is_better {
                best = Some(cand);
            }
        }
        best.map(|b| b.0)
    }

    /// Exact parity with `simulator/core.py::TurnSimulator::advance_to_next_turn`.
    pub fn advance_to_next_turn(&mut self) -> Result<Option<String>, String> {
        if let Some(ref cur) = self.world.current_turn_entity {
            return Ok(Some(cur.clone()));
        }
        let alive = self.alive_names();
        if alive.is_empty() {
            return Ok(None);
        }
        let alive_set: FxHashSet<String> = alive
            .iter()
            .filter(|n| !self.is_entity_action_bar_frozen(n))
            .cloned()
            .collect();
        self.world.ready_queue.retain(|n| alive_set.contains(n));
        self.world.natural_due_names.retain(|n| alive_set.contains(n));

        self.scan_due_turns(&alive);

        if self.world.ready_queue.is_empty() {
            let mut min_av = f64::INFINITY;
            for name in &alive {
                if self.is_entity_action_bar_frozen(name) {
                    continue;
                }
                let spd = self.entity_speed(name);
                if spd > 0.0 {
                    let rem = self.entity_remaining_av(name);
                    if rem < min_av {
                        min_av = rem;
                    }
                }
            }
            if min_av > 0.0 && min_av.is_finite() {
                self.advance_clock(min_av);
            }
            self.scan_due_turns(&alive);
        }

        if self.world.ready_queue.is_empty() {
            return Ok(None);
        }

        let actor_name = self.world.ready_queue.remove(0);
        self.world.natural_due_names.remove(&actor_name);

        self.world.current_turn_entity = Some(actor_name.clone());
        self.world.current_turn_id += 1;
        if self.world.diag_trace_enabled {
            self.world.delay_diag.push((
                self.world.current_av,
                actor_name.clone(),
                0.0,
                0.0,
                "turn_begin".to_string(),
                actor_name.clone(),
                self.world.ready_queue.clone(),
            ));
        }
        self.world.pending_turn_reset_distance = None;
        self.world.pending_turn_set_delay_dist = None;
        self.world.pending_turn_immediate_jump = false;
        if let Some(mapped) = self
            .world
            .control_skill_mapping
            .get(&(actor_name.clone(), "ControlSkill01".to_string()))
            .cloned()
        {
            self.world
                .turn_control_skill_snapshot
                .insert(actor_name.clone(), mapped);
        }

        // TurnBegin lifecycle (1-to-1 with runtime.py::on_turn_begin)
        self.world.status_mgr.tick_on_turn_begin(&actor_name);
        let (is_broken_start, is_enemy_actor) = self
            .world
            .get_entity(&actor_name)
            .map(|e| (e.is_broken, e.is_enemy))
            .unwrap_or((false, false));
        self.turn_began_broken = is_broken_start;
        self.turn_primary_action_done = false;
        self.world.turn_primary_action_done = false;

        let mut tb_ctx = ExecutionContext::new(actor_name.clone(), "");
        tb_ctx.param_entity_id = Some(actor_name.clone());
        self.world
            .dispatch_event("OnListenTurnBegin", None, &mut tb_ctx)?;
        self.world
            .dispatch_event("OnPhase1", Some(&actor_name), &mut tb_ctx)?;

        // Enemy toughness recovery on turn begin (after OnPhase1 DoT tick)
        let should_recover = self
            .world
            .get_entity(&actor_name)
            .is_some_and(|e| e.is_enemy && e.is_broken);
        if should_recover {
            if let Some(e) = self.world.get_entity_mut(&actor_name) {
                e.is_broken = false;
                e.current_toughness = e.max_toughness;
                e.current_stance_count = e.max_stance_count.max(1);
                e.red_stance_active = false;
                e.current_red_stance = 0.0;
                e.red_stance_count = e.base_red_stance_count;
                if let Some(saved_tdr) = e.phase_saved_toughness_dmg_reduction.take() {
                    e.toughness_dmg_reduction = saved_tdr;
                }
            }
            self.turn_began_broken = false;
            let mut br_ctx = ExecutionContext::new(actor_name.clone(), "");
            br_ctx.param_entity_id = Some(actor_name.clone());
            self.world
                .dispatch_event("OnEndBreak", Some(&actor_name), &mut br_ctx)?;
            self.world
                .dispatch_event("OnListenEndBreak", None, &mut br_ctx)?;
        }

        self.world
            .dispatch_event("OnListenTurnPhase1Begin", None, &mut tb_ctx)?;
        self.world.in_turn_phase1_end = true;
        self.world
            .dispatch_event("OnListenBeforeTurnPhase1End", None, &mut tb_ctx)?;
        self.world
            .dispatch_event("OnTurnBegin", Some(&actor_name), &mut tb_ctx)?;
        self.world.in_turn_phase1_end = false;

        if !is_enemy_actor {
            self.drain_scheduler()?;
        }
        self.world
            .tick_life_step_with_lifecycle("ModifierPhase1End", &actor_name)?;
        self.world
            .dispatch_event("OnActionPhaseBegin", Some(&actor_name), &mut tb_ctx)?;
        if !is_enemy_actor {
            self.drain_scheduler()?;
        }
        let can_allow = self
            .world
            .get_entity(&actor_name)
            .is_some_and(|e| {
                (e.current_hp > 0.0 || e.is_infinite_hp)
                    && !e.is_action_bar_frozen()
                    && (!e.is_countdown || e.is_dummy)
            })
            && !self
                .world
                .modifier_engine
                .has_behavior_flag(&actor_name, "DisableAction", None);
        if can_allow {
            self.world
                .dispatch_event("OnListenAllowAction", None, &mut tb_ctx)?;
        }
        // Match Python `with self.scheduler.action_frame():` exit drain at end of advance_to_next_turn
        if !is_enemy_actor {
            self.drain_scheduler()?;
        }

        self.world.sync_views();
        Ok(self.world.current_turn_entity.clone())
    }

    fn default_targets_for(&self, actor_name: &str, actor_is_enemy: bool) -> Vec<String> {
        let mut candidates: Vec<&Entity> = self
            .world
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
            // Single primary enemy target matching Python ConfigAbilityKitAdapter.execute:
            // max by (is_boss, max_hp, current_hp)
            candidates.sort_by(|a, b| {
                b.is_boss
                    .cmp(&a.is_boss)
                    .then_with(|| b.base_max_hp.total_cmp(&a.base_max_hp))
                    .then_with(|| b.current_hp.total_cmp(&a.current_hp))
            });
            return vec![candidates[0].name.clone()];
        }
        candidates.into_iter().map(|e| e.name.clone()).collect()
    }

    fn normalize_explicit_skill_targets(
        &self,
        actor_name: &str,
        sk_key: &str,
        targets: Vec<String>,
    ) -> Vec<String> {
        if sk_key.is_empty() || targets.len() < 2 {
            return targets;
        }
        let is_enemy = self
            .world
            .get_entity(actor_name)
            .is_some_and(|e| e.is_enemy);
        if is_enemy {
            return targets;
        }
        let Some(t_info) = self
            .skill_sets
            .get(actor_name)
            .and_then(|s| s.skill_target_infos.get(sk_key))
        else {
            return targets;
        };
        let t_type = t_info
            .get("TargetType")
            .and_then(Value::as_str)
            .unwrap_or("");
        if t_type != "EnemySelect" {
            return targets;
        }
        let picked_names: Vec<&str> = self
            .world
            .entities
            .iter()
            .filter(|e| {
                e.is_enemy
                    && !e.is_countdown
                    && !e.is_battle_event
                    && !e.is_unselectable
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
            })
            .map(|e| e.name.as_str())
            .collect();
        let sub_type = t_info
            .get("SubTargetType")
            .and_then(Value::as_str)
            .unwrap_or("");
        if sub_type == "TargetAdjoinEntity" {
            let mut valid: Vec<(usize, String)> = Vec::new();
            for tid in &targets {
                if let Some(pos) = picked_names.iter().position(|n| *n == tid.as_str()) {
                    if !valid.iter().any(|(p, _)| *p == pos) {
                        valid.push((pos, tid.clone()));
                    }
                }
            }
            valid.sort_by_key(|(p, _)| *p);
            if valid.len() == 3 {
                return vec![valid[1].1.clone()];
            }
            if valid.len() == 2 {
                if valid[0].0 == 0 {
                    return vec![valid[0].1.clone()];
                }
                if valid[1].0 + 1 == picked_names.len() {
                    return vec![valid[1].1.clone()];
                }
                return vec![targets[0].clone()];
            }
            if let Some((_, first)) = valid.into_iter().next() {
                return vec![first];
            }
            return vec![targets[0].clone()];
        }
        if let Some(first_alive) = targets
            .iter()
            .find(|tid| picked_names.iter().any(|n| *n == tid.as_str()))
        {
            return vec![first_alive.clone()];
        }
        vec![targets[0].clone()]
    }

    fn resolve_skill_targets(
        &self,
        actor_name: &str,
        sk_key: &str,
        ability_name: &str,
        actor_is_enemy: bool,
        dummy_prefer_minion: bool,
    ) -> Vec<String> {
        let t_info = self
            .skill_sets
            .get(actor_name)
            .and_then(|s| s.skill_target_infos.get(sk_key))
            .or_else(|| {
                self.world
                    .get_entity(actor_name)
                    .filter(|e| e.is_memosprite)
                    .and_then(|e| {
                        self.world
                            .servant_blueprints
                            .get(&(e.avatar_id as i32))
                            .or_else(|| {
                                self.world
                                    .servant_blueprints
                                    .values()
                                    .find(|bp| bp.name == actor_name)
                            })
                    })
                    .and_then(|bp| bp.skill_target_infos.get(sk_key))
            });
        let t_type = t_info
            .and_then(|v| v.get("TargetType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match t_type {
            "FriendSelect" if !actor_is_enemy => {
                let t_info = t_info.unwrap();
                let avoid_self = t_info
                    .get("AvoidSelf")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let forbid_sv = t_info
                    .get("AllowFriendServant")
                    .and_then(Value::as_str)
                    == Some("Forbidden");
                let mut picked: Vec<String> = Vec::new();
                if let Some(t_filter) = t_info.get("TargetFilter").filter(|v| v.is_object()) {
                    let mut ctx = ExecutionContext::new(actor_name.to_string(), ability_name.to_string());
                    ctx.ability_target_ids = vec![actor_name.to_string()];
                    for tid in resolve_target_type(&self.world, Some(t_filter), &ctx) {
                        if let Some(e) = self.world.get_entity(&tid) {
                            if !e.is_countdown
                                && !e.is_battle_event
                                && (e.current_hp > 0.0 || e.is_infinite_hp)
                                && (!avoid_self || e.name != actor_name)
                                && (!forbid_sv || !e.is_memosprite)
                            {
                                picked.push(e.name.clone());
                            }
                        }
                    }
                }
                if picked.is_empty() {
                    for e in &self.world.entities {
                        if !e.is_enemy
                            && !e.is_countdown
                            && !e.is_battle_event
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                            && (!avoid_self || e.name != actor_name)
                            && (!forbid_sv || !e.is_memosprite)
                        {
                            picked.push(e.name.clone());
                        }
                    }
                }
                if let Some(first) = picked.into_iter().next() {
                    vec![first]
                } else if !avoid_self {
                    vec![actor_name.to_string()]
                } else {
                    Vec::new()
                }
            }
            "AllEnemy" if !actor_is_enemy => {
                let mut enemies: Vec<&Entity> = self
                    .world
                    .entities
                    .iter()
                    .filter(|e| {
                        e.is_enemy
                            && !e.is_countdown
                            && !e.is_battle_event
                            && !e.is_unselectable
                            && (e.current_hp > 0.0 || e.is_infinite_hp)
                    })
                    .collect();
                enemies.sort_by_key(|e| e.spawn_seq);
                enemies.into_iter().map(|e| e.name.clone()).collect()
            }
            "AllTeamMember" if !actor_is_enemy => self
                .world
                .entities
                .iter()
                .filter(|e| {
                    !e.is_enemy
                        && !e.is_countdown
                        && !e.is_battle_event
                        && !e.is_unselectable
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                })
                .map(|e| e.name.clone())
                .collect(),
            "Caster" => vec![actor_name.to_string()],
            _ => {
                if dummy_prefer_minion && !actor_is_enemy {
                    let living: Vec<&Entity> = self
                        .world
                        .entities
                        .iter()
                        .filter(|e| {
                            e.is_enemy
                                && (e.current_hp > 0.0 || e.is_infinite_hp)
                                && !e.is_countdown
                                && !e.is_battle_event
                                && !e.is_unselectable
                        })
                        .collect();
                    if let Some(m) = living.iter().find(|e| !e.is_boss) {
                        vec![m.name.clone()]
                    } else if let Some(first) = living.first() {
                        vec![first.name.clone()]
                    } else {
                        vec![actor_name.to_string()]
                    }
                } else {
                    self.default_targets_for(actor_name, actor_is_enemy)
                }
            }
        }
    }

    fn build_scheduler_world(&self) -> SimSchedulerWorld {
        let entities = self
            .world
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
        let wave_ready = self.can_transition_wave();
        SimSchedulerWorld {
            entities,
            wave_ready,
            pending_deathrattle_together: self.world.pending_deathrattle_together,
        }
    }

    pub fn ultimate_energy_cost(&self, actor_name: &str) -> f64 {
        let Some(e) = self.world.get_entity(actor_name) else {
            return 0.0;
        };
        let max_ep = e.max_energy;
        if e.is_memosprite || max_ep <= 0.0 {
            return max_ep;
        }
        let sk_key = self
            .world
            .control_skill_mapping
            .get(&(actor_name.to_string(), "ControlSkill03".to_string()))
            .map(|s| s.as_str())
            .unwrap_or("Skill03");
        if let Some(val) = self
            .skill_sets
            .get(actor_name)
            .and_then(|s| s.skill_sp_needs.get(sk_key).copied())
        {
            if val > 0.0 {
                return max_ep.min(val);
            }
        }
        max_ep
    }

    pub fn ultimate_energy_required(&self, actor_name: &str) -> f64 {
        let cost = self.ultimate_energy_cost(actor_name);
        let is_servant = self
            .world
            .get_entity(actor_name)
            .is_some_and(|e| e.is_memosprite);
        if is_servant || cost <= 0.0 {
            return cost;
        }
        let dyn_need = self
            .world
            .entity_dynamics
            .get(&(actor_name.to_string(), dotnet_hash("SpecialSPNeed")))
            .copied()
            .unwrap_or(0.0);
        if dyn_need > 0.0 {
            return cost.max(dyn_need);
        }
        cost
    }

    pub fn can_cast_ultimate(&self, actor_name: &str) -> bool {
        let has_ult = self.skill_sets.get(actor_name).is_some_and(|s| {
            self.world
                .control_skill_mapping
                .get(&(actor_name.to_string(), "ControlSkill03".to_string()))
                .and_then(|k| s.skill_abilities_by_key.get(k))
                .is_some_and(|a| !a.is_empty())
                || !s.ult_ability.is_empty()
        });
        if !has_ult {
            return false;
        }
        let req = self.ultimate_energy_required(actor_name);
        if req <= 0.0 {
            return false;
        }
        self.world.get_entity(actor_name).is_some_and(|e| {
            !e.is_enemy
                && (e.current_hp > 0.0 || e.is_infinite_hp)
                && e.energy >= req - 1e-4
        })
    }

    pub fn request_ultimate(
        &mut self,
        actor_name: &str,
        target_ids: Option<Vec<String>>,
    ) -> bool {
        if !self.can_cast_ultimate(actor_name) || self.pending_ult_actors.contains(actor_name) {
            return false;
        }
        let pid = self.next_payload_id;
        self.next_payload_id += 1;
        self.scheduled_payloads.insert(
            pid,
            ScheduledPayload::Ultimate {
                actor_name: actor_name.to_string(),
                target_ids,
            },
        );
        self.pending_ult_actors.insert(actor_name.to_string());
        let sw = self.build_scheduler_world();
        self.world.scheduler.enqueue(
            &sw,
            ScheduledActionIntent {
                payload_id: pid,
                actor_id: actor_name.to_string(),
                name: format!("Ultimate({actor_name})"),
                category: ActionScheduleCategory::Ultimate,
                phase: FollowUpPhase::Normal,
                action_kind: ActionKind::Ultimate,
                skill_id: 0,
                enqueue_seq: 0,
                publish_execute_event: false,
                preempt_follow_up: false,
                immediate_priority: 10,
                priority_key: None,
                allow_limbo: false,
                abort_on_wave_clear: false,
                has_dead_abort: false,
            },
        );
        true
    }

    /// Enqueue a follow-up or extra ability into `ActionScheduler` for priority-ordered execution.
    pub fn schedule_followup_ability(
        &mut self,
        actor_name: &str,
        ability_name: &str,
        target_ids: Vec<String>,
        category: ActionScheduleCategory,
        phase: FollowUpPhase,
        priority_key: Option<String>,
    ) -> u64 {
        self.schedule_followup_ability_with_context(
            actor_name,
            ability_name,
            target_ids,
            category,
            phase,
            priority_key,
            "FollowUp",
            "Insert",
            FxHashMap::default(),
            FxHashMap::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn schedule_followup_ability_with_context(
        &mut self,
        actor_name: &str,
        ability_name: &str,
        target_ids: Vec<String>,
        category: ActionScheduleCategory,
        phase: FollowUpPhase,
        priority_key: Option<String>,
        skill_type: &str,
        attack_type: &str,
        dynamic_values: FxHashMap<i32, f64>,
        custom_strings: FxHashMap<String, String>,
    ) -> u64 {
        let pid = self.next_payload_id;
        self.next_payload_id += 1;
        self.scheduled_payloads.insert(
            pid,
            ScheduledPayload::Ability {
                actor_name: actor_name.to_string(),
                ability_name: ability_name.to_string(),
                target_ids,
                skill_type: skill_type.to_string(),
                attack_type: attack_type.to_string(),
                dynamic_values,
                custom_strings,
                abort_behavior_flags: Vec::new(),
                active_predicate: None,
                pred_ctx: None,
            },
        );
        let sw = self.build_scheduler_world();
        self.world.scheduler.enqueue(
            &sw,
            ScheduledActionIntent {
                payload_id: pid,
                actor_id: actor_name.to_string(),
                name: format!("{actor_name}:{ability_name}"),
                category,
                phase,
                action_kind: ActionKind::FollowUp,
                skill_id: 0,
                enqueue_seq: 0,
                publish_execute_event: false,
                preempt_follow_up: false,
                immediate_priority: 10,
                priority_key,
                allow_limbo: false,
                abort_on_wave_clear: false,
                has_dead_abort: false,
            },
        )
    }

    fn trigger_elation_wait_end(&mut self) -> Result<(), String> {
        if self.elation_time_wait_end_fired {
            return Ok(());
        }
        self.elation_time_wait_end_fired = true;
        let be_id = self.elation_time_be_id.clone();
        let p_strs = self.elation_time_p_strs.clone();
        let mut ev_ctx = ExecutionContext::new(be_id.clone(), String::new());
        ev_ctx.param_entity_id = Some(be_id.clone());
        ev_ctx.param_strings = p_strs.clone();
        self.world
            .dispatch_event("OnListenElationTimeWaitEnd", None, &mut ev_ctx)?;
        let pid = self.next_payload_id;
        self.next_payload_id += 1;
        self.scheduled_payloads.insert(
            pid,
            ScheduledPayload::EndElationTime {
                be_id: be_id.clone(),
                p_strs,
            },
        );
        let sw = self.build_scheduler_world();
        self.world.scheduler.enqueue(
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

    /// Apply active `skill_property_overrides` (`BPNeed`) to an actor's base SP delta.
    fn resolve_sp_delta(&self, actor_id: &str, sk_key: &str, base_sp_delta: i32) -> i32 {
        if base_sp_delta >= 0 {
            return base_sp_delta;
        }
        let mut sp_cost = -base_sp_delta;
        if let Some(ovs) = self.world.skill_property_overrides.get(actor_id) {
            for ov in ovs {
                if ov.property_type == "BPNeed"
                    && (ov.skill_name.is_empty() || ov.skill_name == sk_key)
                    && ov.operator_type != "Unset"
                {
                    sp_cost = match ov.operator_type.as_str() {
                        "Mul" => (sp_cost as f64 * ov.value).round_ties_even() as i32,
                        "Add" => (sp_cost as f64 + ov.value).round_ties_even() as i32,
                        _ => ov.value.round_ties_even() as i32,
                    };
                }
            }
        }
        -sp_cost
    }

    /// Clear non-persistent `skill_property_overrides` after a skill key is executed.
    fn consume_non_persistent_skill_overrides(&mut self, actor_id: &str, sk_key: &str) {
        if let Some(list) = self.world.skill_property_overrides.get_mut(actor_id) {
            list.retain(|ov| {
                ov.persistent || (!ov.skill_name.is_empty() && ov.skill_name != sk_key)
            });
            if list.is_empty() {
                self.world.skill_property_overrides.remove(actor_id);
            }
        }
    }

    /// Flush any `TurnInsertAbility` / `TurnInsertAction` emitted by `BattleWorld` into `ActionScheduler`.
    pub fn flush_pending_inserts(&mut self) {
        if !self.world.pending_elation_starts.is_empty() {
            let starts = std::mem::take(&mut self.world.pending_elation_starts);
            for st in starts {
                self.elation_time_be_id = st.be_id;
                self.elation_time_p_strs = st.param_strings;
                self.elation_time_remaining = st.units.len();
                self.elation_time_wait_end_fired = false;
                if st.units.is_empty() {
                    let _ = self.trigger_elation_wait_end();
                } else {
                    for u in st.units {
                        let pid = self.next_payload_id;
                        self.next_payload_id += 1;
                        let tid = u.tid.clone();
                        let entry_ab = u.entry_ab.clone();
                        let skill_id = u.skill_id;
                        self.scheduled_payloads
                            .insert(pid, ScheduledPayload::ElationUnit { unit: u });
                        let sw = self.build_scheduler_world();
                        self.world.scheduler.enqueue(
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
            }
        }
        if !self.world.pending_inserts.is_empty() {
            let inserts = std::mem::take(&mut self.world.pending_inserts);
            for ins in inserts {
                let pid = self.next_payload_id;
                self.next_payload_id += 1;
                let targets = if ins.target_ids.is_empty() {
                    let is_en = self
                        .world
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
                    && self.world.get_entity(&ins.actor_id).is_some_and(|e| e.is_enemy);
                let has_dead_abort = is_enemy_caster && !ins.allow_limbo;
                let sw = self.build_scheduler_world();
                self.world.scheduler.enqueue(
                    &sw,
                    ScheduledActionIntent {
                        payload_id: pid,
                        actor_id: ins.actor_id.clone(),
                        name: ins.ability_name.clone(),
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
        }
        if !self.world.pending_insert_actions.is_empty() {
            let actions = std::mem::take(&mut self.world.pending_insert_actions);
            for act in actions {
                let pid = self.next_payload_id;
                self.next_payload_id += 1;
                let actor_id = act.actor_id.clone();
                let name = act.name.clone();
                let category = act.category;
                let action_kind = act.action_kind;
                let abort_on_wave_clear = act.abort_on_wave_clear;
                self.scheduled_payloads
                    .insert(pid, ScheduledPayload::InsertAction { action: act });
                let sw = self.build_scheduler_world();
                self.world.scheduler.enqueue(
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
        }
    }

    pub fn enqueue_ready_ultimates(&mut self) -> Vec<String> {
        let ready: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| !e.is_enemy && self.can_cast_ultimate(&e.name))
            .map(|e| e.name.clone())
            .collect();
        let mut queued = Vec::new();
        for name in ready {
            if self.request_ultimate(&name, None) {
                queued.push(name);
            }
        }
        queued
    }

    fn complete_deathrattle_action(
        &mut self,
        actor_name: &str,
        priority_key: Option<&str>,
    ) -> Result<(), String> {
        if matches!(
            priority_key,
            Some("MonsterDeathRattleTogether")
                | Some("DuringElationTime_MonsterDeathRattleTogether")
        ) {
            return self.complete_deathrattle_together();
        }
        if priority_key == Some("MonsterChangePhase") {
            if let Some(e) = self.world.get_entity_mut(actor_name) {
                e.vm_limbo_pending = false;
                e.vm_phase_change_pending = false;
            }
        }
        let force_limbo_prio = matches!(
            priority_key,
            Some("MonsterDeathRattle") | Some("MonsterForceKill")
        );
        let should_complete = force_limbo_prio
            || self
                .world
                .get_entity(actor_name)
                .is_some_and(|e| e.in_deathrattle_limbo && e.pending_deathrattle_actions > 0);
        if !should_complete {
            return Ok(());
        }
        let in_elation = self.world.in_elation_time;
        let together_clear = self.world.pending_deathrattle_together == 0;
        let should_finalize = if let Some(e) = self.world.get_entity_mut(actor_name) {
            e.pending_deathrattle_actions = (e.pending_deathrattle_actions - 1).max(0);
            e.pending_deathrattle_actions == 0
                && together_clear
                && e.in_deathrattle_limbo
                && !(e.elation_insert_limbo && in_elation)
                && (e.die_immediately_after_deathrattle || e.current_hp <= 0.0)
        } else {
            false
        };
        if should_finalize {
            self.world.finalize_limbo_entity(actor_name)?;
        }
        Ok(())
    }

    fn complete_deathrattle_together(&mut self) -> Result<(), String> {
        self.world.pending_deathrattle_together =
            (self.world.pending_deathrattle_together - 1).max(0);
        if self.world.pending_deathrattle_together > 0 {
            return Ok(());
        }
        let in_elation = self.world.in_elation_time;
        let to_finalize: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| {
                e.in_deathrattle_limbo
                    && e.pending_deathrattle_actions == 0
                    && !(e.elation_insert_limbo && in_elation)
                    && (e.die_immediately_after_deathrattle || e.current_hp <= 0.0)
            })
            .map(|e| e.name.clone())
            .collect();
        for tid in to_finalize {
            self.world.finalize_limbo_entity(&tid)?;
        }
        Ok(())
    }

    pub fn drain_scheduler(&mut self) -> Result<usize, String> {
        let mut executed = 0usize;
        for _ in 0..MAX_SCHEDULED_ACTIONS_PER_DRAIN {
            self.flush_pending_inserts();
            let sw = self.build_scheduler_world();
            self.world.scheduler.commit_staging_wave(&sw);
            match self.world.scheduler.pop_next_intent(&sw) {
                PopResult::Intent(intent) => {
                    let Some(payload) = self.scheduled_payloads.remove(&intent.payload_id) else {
                        continue;
                    };
                    match payload {
                        ScheduledPayload::Ultimate {
                            actor_name,
                            target_ids,
                        } => {
                            self.pending_ult_actors.remove(&actor_name);
                            if self.execute_ultimate_now(&actor_name, target_ids)? {
                                executed += 1;
                            }
                        }
                        ScheduledPayload::Ability {
                            actor_name,
                            ability_name,
                            target_ids,
                            skill_type,
                            attack_type,
                            dynamic_values,
                            custom_strings,
                            abort_behavior_flags,
                            active_predicate,
                            pred_ctx,
                        } => {
                            let actor_alive = actor_name == "__LEVEL__"
                                || self.world.get_entity(&actor_name).is_none_or(|e| {
                                    e.current_hp > 0.0 || e.is_infinite_hp || e.in_deathrattle_limbo
                                });
                            if !intent.allow_limbo && !actor_alive {
                                if intent.has_dead_abort {
                                    let mut ab_ev_ctx = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                                    ab_ev_ctx.param_strings.push(ability_name.clone());
                                    self.world.dispatch_event("OnInsertAbilityAbort", Some(&actor_name), &mut ab_ev_ctx)?;
                                    let mut ab_ctx = pred_ctx.unwrap_or_else(|| {
                                        ExecutionContext::new(actor_name.clone(), ability_name.clone())
                                    });
                                    ab_ctx.caster_id = actor_name.clone();
                                    ab_ctx.ability_name = ability_name.clone();
                                    self.world.execute_ability(&ability_name, ab_ctx, "OnInsertAbort")?;
                                    self.world.finalize_deferred_insert_death(&actor_name)?;
                                }
                                continue;
                            }
                            if intent.abort_on_wave_clear
                                && !self.has_living_side(true)
                                && !self.world.has_infinite_monster_wave_left()
                            {
                                let mut ab_ev_ctx = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                                ab_ev_ctx.param_strings.push(ability_name.clone());
                                self.world.dispatch_event("OnInsertAbilityAbort", Some(&actor_name), &mut ab_ev_ctx)?;
                                let mut ab_ctx = pred_ctx.unwrap_or_else(|| {
                                    ExecutionContext::new(actor_name.clone(), ability_name.clone())
                                });
                                ab_ctx.caster_id = actor_name.clone();
                                ab_ctx.ability_name = ability_name.clone();
                                self.world.execute_ability(&ability_name, ab_ctx, "OnInsertAbort")?;
                                self.complete_deathrattle_action(&actor_name, intent.priority_key.as_deref())?;
                                continue;
                            }
                            if !abort_behavior_flags.is_empty()
                                && abort_behavior_flags.iter().any(|flg| {
                                    self.world.modifier_engine.has_behavior_flag(&actor_name, flg, None)
                                })
                            {
                                let mut ab_ev_ctx = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                                ab_ev_ctx.param_strings.push(ability_name.clone());
                                self.world.dispatch_event("OnInsertAbilityAbort", Some(&actor_name), &mut ab_ev_ctx)?;
                                let mut ab_ctx = pred_ctx.unwrap_or_else(|| {
                                    ExecutionContext::new(actor_name.clone(), ability_name.clone())
                                });
                                ab_ctx.caster_id = actor_name.clone();
                                ab_ctx.ability_name = ability_name.clone();
                                self.world.execute_ability(&ability_name, ab_ctx, "OnInsertAbort")?;
                                self.complete_deathrattle_action(&actor_name, intent.priority_key.as_deref())?;
                                continue;
                            }
                            if let Some(pred) = active_predicate.as_ref() {
                                self.world.sync_views();
                                let pctx = pred_ctx.as_ref().cloned().unwrap_or_else(|| {
                                    let mut c = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                                    c.param_entity_id = Some(actor_name.clone());
                                    c
                                });
                                if !eval_predicate(&self.world, Some(pred), &pctx).unwrap_or(false) {
                                    let mut ab_ctx = pctx;
                                    ab_ctx.caster_id = actor_name.clone();
                                    ab_ctx.ability_name = ability_name.clone();
                                    self.world.execute_ability(&ability_name, ab_ctx, "OnInsertAbort")?;
                                    self.complete_deathrattle_action(&actor_name, intent.priority_key.as_deref())?;
                                    continue;
                                }
                            }
                            let is_enemy_actor = actor_name != "__LEVEL__"
                                && self.world.get_entity(&actor_name).is_some_and(|e| e.is_enemy);
                            let mut eff_target_ids = target_ids;
                            if !is_enemy_actor && actor_name != "__LEVEL__" {
                                let live_preset: Vec<String> = eff_target_ids
                                    .into_iter()
                                    .filter(|t| {
                                        self.world.get_entity(t).is_some_and(|e| {
                                            if !e.is_enemy {
                                                true
                                            } else {
                                                !e.is_countdown
                                                    && !e.is_battle_event
                                                    && !e.is_unselectable
                                                    && (e.current_hp > 0.0
                                                        || e.is_infinite_hp
                                                        || e.in_deathrattle_limbo)
                                            }
                                        })
                                    })
                                    .collect();
                                eff_target_ids = if !live_preset.is_empty() {
                                    live_preset
                                } else {
                                    self.world
                                        .entities
                                        .iter()
                                        .filter(|e| {
                                            e.is_enemy
                                                && !e.is_countdown
                                                && !e.is_battle_event
                                                && !e.is_unselectable
                                                && (e.current_hp > 0.0
                                                    || e.is_infinite_hp
                                                    || e.in_deathrattle_limbo)
                                        })
                                        .map(|e| e.name.clone())
                                        .collect()
                                };
                                if eff_target_ids.is_empty()
                                    && self
                                        .world
                                        .bundle
                                        .abilities
                                        .get(&ability_name)
                                        .is_some_and(|ab| !ab.on_insert_abort.is_empty())
                                {
                                    let mut ab_ctx = pred_ctx.unwrap_or_else(|| {
                                        ExecutionContext::new(actor_name.clone(), ability_name.clone())
                                    });
                                    ab_ctx.caster_id = actor_name.clone();
                                    ab_ctx.ability_name = ability_name.clone();
                                    self.world.execute_ability(&ability_name, ab_ctx, "OnInsertAbort")?;
                                    self.complete_deathrattle_action(&actor_name, intent.priority_key.as_deref())?;
                                    continue;
                                }
                            }
                            self.action_seq += 1;
                            self.av_batch_seq += 1;
                            let dmg_before = self.world.damage_log.len();
                            let sp_base_opt = if !ability_name.is_empty() && actor_name != "__LEVEL__" {
                                self.skill_sets.get(&actor_name).and_then(|s| {
                                    s.skill_sp_bases.get(&ability_name).copied().or_else(|| {
                                        s.skill_abilities_by_key
                                            .iter()
                                            .find(|(_, ab)| ab.as_str() == ability_name.as_str())
                                            .and_then(|(k, _)| s.skill_sp_bases.get(k).copied())
                                    })
                                })
                            } else {
                                None
                            };
                            let prev_sp_base = self.world.active_skill_sp_base;
                            let prev_sp_ratio_granted = self.world.skill_sp_ratio_granted;
                            let prev_sp_explicit = self.world.skill_sp_explicit_modify_granted;
                            if let Some(sb) = sp_base_opt {
                                self.world.active_skill_sp_base = Some(sb);
                                self.world.skill_sp_ratio_granted = false;
                                self.world.skill_sp_explicit_modify_granted = false;
                            }
                            let mut ctx =
                                ExecutionContext::new(actor_name.clone(), ability_name.clone());
                            ctx.skill_target_ids = eff_target_ids.clone();
                            ctx.ability_target_ids = eff_target_ids;
                            ctx.current_skill_type = skill_type.clone();
                            ctx.current_attack_type = attack_type;
                            ctx.local_dynamics = dynamic_values;
                            ctx.custom_strings = custom_strings;
                            let ab_res = self.world.execute_ability(&ability_name, ctx, "OnStart");
                            let mut sp_granted = false;
                            if sp_base_opt.is_some() {
                                sp_granted = self.world.skill_sp_ratio_granted;
                                self.world.active_skill_sp_base = prev_sp_base;
                                self.world.skill_sp_ratio_granted = prev_sp_ratio_granted;
                                self.world.skill_sp_explicit_modify_granted = prev_sp_explicit;
                            }
                            ab_res?;
                            if let Some(sb) = sp_base_opt {
                                if sb > 0.0 && !sp_granted && actor_name != "__LEVEL__" {
                                    let ep_tid = self
                                        .world
                                        .get_entity(&actor_name)
                                        .and_then(|e| {
                                            if e.is_memosprite {
                                                e.master_name.clone()
                                            } else {
                                                None
                                            }
                                        })
                                        .unwrap_or_else(|| actor_name.clone());
                                    let can_gain = self
                                        .world
                                        .get_entity(&ep_tid)
                                        .is_some_and(|e| !e.uses_special_sp);
                                    if can_gain {
                                        let err = self.world.calculate_entity_stat(
                                            &ep_tid,
                                            StatType::Err,
                                            false,
                                            None,
                                        );
                                        if let Some(e) = self.world.get_entity_mut(&ep_tid) {
                                            e.energy = (e.energy + sb * err).clamp(0.0, e.max_energy);
                                        }
                                    }
                                }
                            }
                            self.sync_newly_summoned_enemies();
                            self.sync_newly_summoned_servants();
                            let mut fin_ctx = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                            fin_ctx.param_entity_id = Some(actor_name.clone());
                            if !ability_name.is_empty() {
                                fin_ctx.param_strings.push(ability_name.clone());
                            }
                            self.world.dispatch_event("OnListenInsertAbilityFinish", None, &mut fin_ctx)?;
                            self.world.dispatch_event("OnListenInsertActionFinish", None, &mut fin_ctx)?;
                            let mut settle_ctx = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                            settle_ctx.param_entity_id = Some(actor_name.clone());
                            settle_ctx.param_flags.push("CallBack_SettleSkillOrInsertAbility".to_string());
                            self.world.dispatch_event("CheckParamFlagCallBack", None, &mut settle_ctx)?;
                            self.complete_deathrattle_action(&actor_name, intent.priority_key.as_deref())?;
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
                                actor_name,
                                action_kind: skill_type,
                                ability_name,
                                sp_after: self.world.sp.current_sp,
                                damage_dealt: dmg_dealt,
                            });
                            executed += 1;
                        }
                        ScheduledPayload::ElationUnit { unit } => {
                            let alive = self
                                .world
                                .get_entity(&unit.tid)
                                .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                            if alive {
                                let eff_tgts: Vec<String> = match unit.target_type.as_str() {
                                    "Caster" | "Self" => vec![unit.tid.clone()],
                                    "AllTeamMember" | "AllLightTeam" | "AllLightMember" => self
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
                                    _ => {
                                        let mut enemies: Vec<(usize, String)> = self
                                            .world
                                            .entities
                                            .iter()
                                            .filter(|e| {
                                                e.is_enemy
                                                    && !e.is_countdown
                                                    && !e.is_unselectable
                                                    && e.current_hp > 0.0
                                            })
                                            .map(|e| {
                                                (
                                                    self.spawn_seq.get(&e.name).copied().unwrap_or(0),
                                                    e.name.clone(),
                                                )
                                            })
                                            .collect();
                                        enemies.sort_by_key(|(seq, _)| *seq);
                                        enemies.into_iter().map(|(_, n)| n).collect()
                                    }
                                };
                                let should_run = match unit.target_type.as_str() {
                                    "Caster" | "Self" | "AllTeamMember" | "AllLightTeam" | "AllLightMember" => true,
                                    _ => !eff_tgts.is_empty(),
                                };
                                if should_run {
                                    self.action_seq += 1;
                                    self.av_batch_seq += 1;
                                    let dmg_before = self.world.damage_log.len();
                                    let prev_sp_base = self.world.active_skill_sp_base;
                                    if unit.sp_base > 0.0 {
                                        self.world.active_skill_sp_base = Some(unit.sp_base);
                                        self.world.skill_sp_ratio_granted = false;
                                        self.world.skill_sp_explicit_modify_granted = false;
                                    }
                                    let res = self.execute_skill_frame(
                                        &unit.tid,
                                        &unit.entry_ab,
                                        &unit.sk_name,
                                        eff_tgts,
                                        "Elation",
                                        &unit.attack_type,
                                        false,
                                    );
                                    if unit.sp_base > 0.0 {
                                        self.world.active_skill_sp_base = prev_sp_base;
                                    }
                                    res?;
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
                                        actor_name: unit.tid,
                                        action_kind: "Elation".to_string(),
                                        ability_name: unit.entry_ab,
                                        sp_after: self.world.sp.current_sp,
                                        damage_dealt: dmg_dealt,
                                    });
                                    executed += 1;
                                }
                            }
                            self.elation_time_remaining =
                                self.elation_time_remaining.saturating_sub(1);
                            if self.elation_time_remaining == 0 {
                                self.trigger_elation_wait_end()?;
                            }
                        }
                        ScheduledPayload::EndElationTime { be_id, p_strs } => {
                            let mut ev_ctx = ExecutionContext::new(be_id.clone(), String::new());
                            ev_ctx.param_entity_id = Some(be_id);
                            ev_ctx.param_strings = p_strs;
                            self.world
                                .dispatch_event("OnListenElationTimeEnd", None, &mut ev_ctx)?;
                            self.world.in_elation_time = false;
                            self.world.elation_time_override_points = 0.0;
                            self.world.elation_time_custom_tag.clear();
                            self.world.elation_time_units.clear();
                            if self.world.pending_deathrattle_together == 0 {
                                let elation_limbo: Vec<String> = self
                                    .world
                                    .entities
                                    .iter()
                                    .filter(|e| {
                                        e.elation_insert_limbo
                                            && e.in_deathrattle_limbo
                                            && e.pending_deathrattle_actions == 0
                                            && (e.die_immediately_after_deathrattle
                                                || e.current_hp <= 0.0)
                                    })
                                    .map(|e| e.name.clone())
                                    .collect();
                                for tid in elation_limbo {
                                    self.world.finalize_limbo_entity(&tid)?;
                                }
                            }
                        }
                        ScheduledPayload::InsertAction { action } => {
                            let run_abort = |world: &mut BattleWorld, on_abort: &Option<Value>, pred_ctx: &ExecutionContext, actor_id: &str| -> Result<(), String> {
                                if let Some(Value::Array(arr)) = on_abort {
                                    let mut actx = pred_ctx.clone();
                                    actx.caster_id = actor_id.to_string();
                                    world.execute_tasks(arr, &mut actx)?;
                                }
                                Ok(())
                            };
                            self.world.sync_views();
                            if let Some(ref pred) = action.active_predicate {
                                if !eval_predicate(&self.world, Some(pred), &action.pred_ctx)
                                    .unwrap_or(false)
                                {
                                    run_abort(&mut self.world, &action.on_insert_abort, &action.pred_ctx, &action.actor_id)?;
                                    continue;
                                }
                            }
                            let Some((alive, is_enemy)) = self
                                .world
                                .get_entity(&action.actor_id)
                                .map(|e| (e.current_hp > 0.0 || e.is_infinite_hp, e.is_enemy))
                            else {
                                continue;
                            };
                            if !alive {
                                continue;
                            }
                            if action.emit_insert_events {
                                let has_sel_enemy = self.world.entities.iter().any(|e| {
                                    e.is_enemy
                                        && !e.is_unselectable
                                        && !e.is_countdown
                                        && !e.is_battle_event
                                        && e.current_hp > 0.0
                                });
                                if !is_enemy && !has_sel_enemy {
                                    run_abort(&mut self.world, &action.on_insert_abort, &action.pred_ctx, &action.actor_id)?;
                                    continue;
                                }
                                if self.world.modifier_engine.has_behavior_flag(&action.actor_id, "DisableAction", None)
                                    || self.world.modifier_engine.has_behavior_flag(&action.actor_id, "STAT_CTRL", None)
                                {
                                    run_abort(&mut self.world, &action.on_insert_abort, &action.pred_ctx, &action.actor_id)?;
                                    continue;
                                }
                                let mut ev_ctx = ExecutionContext::new(action.actor_id.clone(), String::new());
                                ev_ctx.param_entity_id = Some(action.actor_id.clone());
                                ev_ctx.param_strings = action.custom_tags.clone();
                                self.world.dispatch_event("OnBeforeInsertActionPrepare", Some(&action.actor_id), &mut ev_ctx)?;
                                self.world.dispatch_event("OnInsertActionStart", Some(&action.actor_id), &mut ev_ctx)?;
                                self.world.dispatch_event("OnListenInsertActionStart", None, &mut ev_ctx)?;
                            }
                            let prev_ins = self.world.in_insert_action;
                            if action.emit_insert_events {
                                self.world.in_insert_action = true;
                            }
                            let is_memosprite_actor = self
                                .world
                                .get_entity(&action.actor_id)
                                .is_some_and(|e| e.is_memosprite);
                            let mut eff_kind = action.action_kind;
                            let mut eff_targets = if action.target_ids.is_empty() {
                                None
                            } else {
                                Some(action.target_ids.clone())
                            };
                            if self.replay_plan.is_some() {
                                if action.emit_insert_events
                                    || (is_memosprite_actor
                                        && action.category != ActionScheduleCategory::AutoSkill)
                                {
                                    if let Some((dec_kind, dec_tgts)) =
                                        self.pop_replay_actor_decision(&action.actor_id, true)
                                    {
                                        eff_kind = dec_kind;
                                        if dec_tgts.is_some() {
                                            eff_targets = dec_tgts;
                                        }
                                    }
                                } else if action.category == ActionScheduleCategory::AutoSkill {
                                    self.replay_on_auto_chained_skill(&action.actor_id, 0);
                                }
                            }
                            let exec_res: Result<(), String> = (|| {
                                if self.execute_insert_single_action(
                                    &action.actor_id,
                                    eff_kind,
                                    eff_targets,
                                    is_enemy,
                                )? {
                                    executed += 1;
                                }
                                if self.replay_plan.is_some() && self.world.scheduler.continuous_action_hold() {
                                    self.replay_fire_due_ults(false)?;
                                }
                                let mut hold_guard = 0usize;
                                while self.world.scheduler.continuous_action_hold() {
                                    hold_guard += 1;
                                    if hold_guard >= 32 {
                                        while self.world.scheduler.continuous_action_hold() {
                                            self.world.scheduler.release_continuous_action_hold();
                                        }
                                        break;
                                    }
                                    let still_alive = self
                                        .world
                                        .get_entity(&action.actor_id)
                                        .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
                                    if !still_alive {
                                        while self.world.scheduler.continuous_action_hold() {
                                            self.world.scheduler.release_continuous_action_hold();
                                        }
                                        break;
                                    }
                                    let nxt = if self.replay_plan.is_some() {
                                        self.pop_replay_actor_decision(&action.actor_id, true)
                                    } else {
                                        None
                                    };
                                    let Some((nxt_kind, nxt_tgts)) = nxt else {
                                        while self.world.scheduler.continuous_action_hold() {
                                            self.world.scheduler.release_continuous_action_hold();
                                        }
                                        break;
                                    };
                                    if self.execute_insert_single_action(
                                        &action.actor_id,
                                        nxt_kind,
                                        nxt_tgts,
                                        is_enemy,
                                    )? {
                                        executed += 1;
                                    }
                                    if self.replay_plan.is_some() && self.world.scheduler.continuous_action_hold() {
                                        self.replay_fire_due_ults(false)?;
                                    }
                                }
                                if self.world.merged_attack_scope_active {
                                    self.world.merged_attack_scope_active = false;
                                    self.world.settle_attack_boundary()?;
                                }
                                Ok(())
                            })();
                            self.world.in_insert_action = prev_ins;
                            exec_res?;
                            if action.emit_insert_events {
                                let mut ev_ctx = ExecutionContext::new(action.actor_id.clone(), String::new());
                                ev_ctx.param_entity_id = Some(action.actor_id.clone());
                                ev_ctx.param_strings = action.custom_tags;
                                self.world.dispatch_event("OnInsertActionFinish", Some(&action.actor_id), &mut ev_ctx)?;
                                self.world.dispatch_event("OnListenInsertActionFinish", None, &mut ev_ctx)?;
                            }
                        }
                    }
                    if self.replay_plan.is_some() {
                        self.flush_pending_inserts();
                        self.replay_on_drain_boundary();
                        let sw_b = self.build_scheduler_world();
                        self.world.scheduler.commit_staging_wave(&sw_b);
                    }
                }
                PopResult::Empty => {
                    let deferred_names: Vec<String> = self
                        .world
                        .entities
                        .iter()
                        .filter(|e| !e.deferred_insert_death_killer.is_empty())
                        .map(|e| e.name.clone())
                        .collect();
                    let mut finalized_any = false;
                    for name in deferred_names {
                        if !self.world.has_pending_non_limbo_insert(&name) {
                            self.world.finalize_deferred_insert_death(&name)?;
                            finalized_any = true;
                        }
                    }
                    if finalized_any {
                        self.flush_pending_inserts();
                        let sw_end = self.build_scheduler_world();
                        self.world.scheduler.commit_staging_wave(&sw_end);
                        if self.world.scheduler.has_pending() {
                            continue;
                        }
                    }
                    break;
                }
                PopResult::Blocked => break,
            }
        }
        Ok(executed)
    }

    /// Run a unified skill ability frame (1-to-1 with `lifecycle.py::run_ability_frame`).
    fn execute_skill_frame(
        &mut self,
        actor_name: &str,
        ability_name: &str,
        skill_key: &str,
        targets: Vec<String>,
        skill_type: &str,
        attack_type: &str,
        emit_ultra_prepare: bool,
    ) -> Result<(), String> {
        let prev_skill_name = std::mem::replace(
            &mut self.world.current_skill_name,
            if !skill_key.is_empty() {
                skill_key.to_string()
            } else {
                ability_name.to_string()
            },
        );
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
                    .dispatch_event("OnListenUltraSkillPrepare", None, &mut frame_ctx)?;
            }
            self.world
                .dispatch_event("OnBeforeAction", Some(actor_name), &mut frame_ctx)?;
            self.world
                .dispatch_event("OnBeforeSkillUse", Some(actor_name), &mut frame_ctx)?;
            self.world
                .dispatch_event("OnListenBeforeSkillUse", None, &mut frame_ctx)?;

            if !ability_name.is_empty() {
                let mut ab_ctx =
                    ExecutionContext::new(actor_name.to_string(), ability_name.to_string());
                ab_ctx.skill_target_ids = targets.clone();
                ab_ctx.ability_target_ids = targets;
                ab_ctx.current_skill_type = skill_type.to_string();
                ab_ctx.current_attack_type = attack_type.to_string();
                self.world.execute_ability(ability_name, ab_ctx, "OnStart")?;
                self.sync_newly_summoned_enemies();
                self.sync_newly_summoned_servants();
            }

            let in_hold = self.world.scheduler.continuous_action_hold();
            self.world
                .dispatch_event("OnAfterSkillUse", Some(actor_name), &mut frame_ctx)?;
            if !in_hold {
                self.world
                    .dispatch_event("OnActionEnd", Some(actor_name), &mut frame_ctx)?;
            }
            self.world
                .dispatch_event("OnListenAfterSkillUse", None, &mut frame_ctx)?;
            if !in_hold {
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
        self.world.current_skill_name = prev_skill_name;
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
                        if let Some(e) = self.world.get_entity_mut(&ep_tid) {
                            e.energy = (e.energy + sb * err).clamp(0.0, e.max_energy);
                        }
                    }
                }
            }
        }
        res
    }

    fn living_allies_ordered(&self) -> Vec<String> {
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

    fn resolve_enemy_skill_targets(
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
                    return vec![cand_allies[0].clone()];
                }
                if (sk.has_damage || sk.target_type == "EnemySelect") && !living_allies.is_empty() {
                    if let Some(picked) = plan_pick(&living_allies) {
                        return vec![picked];
                    }
                    return vec![living_allies[0].clone()];
                }
                vec![actor_name.to_string()]
            }
        }
    }

    fn apply_ai_skill_selector(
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

    fn eval_ai_root_task(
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

    fn execute_enemy_ai_turn(&mut self, actor_name: &str) -> Result<(), String> {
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
            let prev_enemy_sp_hit_base = self.world.current_enemy_sp_hit_base;
            let prev_enemy_has_damage = self.world.current_enemy_skill_has_damage;
            let prev_enemy_plan_idx = self.world.current_enemy_plan_idx;
            self.world.current_enemy_sp_hit_base = sk_meta.sp_hit_base;
            self.world.current_enemy_skill_has_damage = sk_meta.has_damage;
            self.world.current_enemy_sub_idx = sub_idx.saturating_sub(1);
            self.world.current_enemy_plan_idx = turn_plan_idx;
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
            self.world.current_enemy_skill_has_damage = prev_enemy_has_damage;
            self.world.current_enemy_plan_idx = prev_enemy_plan_idx;
            frame_res?;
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
                action_kind: "EnemySkill".to_string(),
                ability_name: sk_meta.entry_ability,
                sp_after: self.world.sp.current_sp,
                damage_dealt: dmg_dealt,
            });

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
            if has_next_sub_action
                || self.world.scheduler.has_pending()
                || !self.world.pending_inserts.is_empty()
            {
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

    fn execute_ultimate_now(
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
        let mut trigger_special_sp_apc = false;
        if let Some(e) = self.world.get_entity_mut(actor_name) {
            let max_ep = e.max_energy;
            let old_ep = e.energy;
            if e.uses_special_sp && ult_cost > 0.0 && ult_cost < max_ep - 1e-6 {
                e.energy = (old_ep - ult_cost).max(0.0);
                trigger_special_sp_apc = true;
            } else {
                e.energy = 0.0;
            }
        }
        if trigger_special_sp_apc {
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
        let dmg_before = self.world.damage_log.len();
        self.execute_skill_frame(actor_name, &ult_ab, &ult_sk_key, targets, "Ultra", "Ultra", true)?;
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
        });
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
            if self.advance_to_next_turn()?.is_none() {
                return Ok(None);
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

        if !skip_current_turn && !is_dead && !disabled && !no_living_enemies_for_ally {
            if is_enemy && self.enemy_ai_states.contains_key(&actor_name) {
                self.execute_enemy_ai_turn(&actor_name)?;
            } else {
            self.action_seq += 1;
            self.av_batch_seq += 1;

            let mut dummy_prefer_minion = false;
            let mut attack_type_override: Option<String> = None;
            let mut servant_sk_key_override: Option<String> = None;
            let (action_kind_str, ability_name, skill_type_str) = if is_enemy {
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
                let sv_avatar_id = self
                    .world
                    .get_entity(&actor_name)
                    .map(|e| e.avatar_id)
                    .unwrap_or(0);
                if sv_avatar_id == 11512 && eff_sk_key_owned == "Skill01" {
                    let gained = self.world.sp.generate(
                        1,
                        &actor_name,
                        "Servant",
                        self.world.current_av,
                    );
                    let _ = self.world.dispatch_listen_bp_change(&actor_name, gained);
                }
                servant_sk_key_override = Some(eff_sk_key_owned);
                ("Servant".to_string(), ab, "Servant".to_string())
            } else if is_countdown {
                ("Countdown".to_string(), String::new(), "Skill".to_string())
            } else {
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
                let use_skill = want_skill
                    && !resolved_skill_ab.is_empty()
                    && (cost == 0 || self.world.can_consume_sp_with_boost(&actor_name, cost));

                if let Some(e) = self.world.get_entity_mut(&actor_name) {
                    e.policy_index += 1;
                }

                if use_skill {
                    if eff_skill_sp < 0 {
                        if self.world.consume_sp_with_boost(
                            &actor_name,
                            -eff_skill_sp,
                            "Skill",
                        ) {
                            let _ = self.world.dispatch_listen_bp_change(&actor_name, eff_skill_sp);
                        }
                    } else if eff_skill_sp > 0 {
                        let gained = self.world.sp.generate(
                            eff_skill_sp,
                            &actor_name,
                            "Skill",
                            self.world.current_av,
                        );
                        let _ = self.world.dispatch_listen_bp_change(&actor_name, gained);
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
                        let _ = self.world.dispatch_listen_bp_change(&actor_name, gained);
                    } else if eff_basic_sp < 0 {
                        if self.world.consume_sp_with_boost(
                            &actor_name,
                            -eff_basic_sp,
                            "Basic",
                        ) {
                            let _ = self.world.dispatch_listen_bp_change(&actor_name, eff_basic_sp);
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
                _ => ability_name.clone(),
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
            let dmg_before = self.world.damage_log.len();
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
                let mut ctrl_type = self
                    .world
                    .pending_use_skill_one_more
                    .get_mut(&actor_name)
                    .map(|q| q.remove(0))
                    .unwrap_or_else(|| "ControlSkill01".to_string());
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
                    let sub_sk_key = self
                        .world
                        .control_skill_mapping
                        .get(&(actor_name.clone(), ctrl_type.clone()))
                        .cloned()
                        .unwrap_or_else(|| def_key.to_string());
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
                while self.world.scheduler.continuous_action_hold() {
                    self.world.scheduler.release_continuous_action_hold();
                }
            }
            if self.world.merged_attack_scope_active && !self.world.scheduler.continuous_action_hold() {
                self.world.merged_attack_scope_active = false;
                self.world.settle_attack_boundary()?;
            }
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
            });
            }
        }
        self.turn_primary_action_done = true;
        self.world.turn_primary_action_done = true;

        // Enqueue auto-ultimates & drain scheduler
        if self.auto_ult {
            self.enqueue_ready_ultimates();
        }
        if self.world.scheduler.has_pending() || !self.world.pending_inserts.is_empty() {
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
    fn trigger_auto_use_ultra_skills(&mut self) -> Result<(), String> {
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

                self.world.current_skill_name = prev_skill_name;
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

    fn end_current_turn(&mut self, actor_name: &str) -> Result<(), String> {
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

    fn spawn_wave_enemy_from_blueprint(
        &mut self,
        bp: &SummonMonsterBlueprint,
        is_controller: bool,
    ) -> String {
        let mut ename = if !is_controller && self.world.is_infinite_wave {
            self.world.alloc_infinite_enemy_name(&bp.name)
        } else {
            bp.name.clone()
        };
        if !is_controller
            && !self.world.is_infinite_wave
            && self.world.entities.iter().any(|e| e.name == ename)
        {
            let mut n = 2usize;
            loop {
                let cand = format!("{}_{}", bp.name, n);
                if !self.world.entities.iter().any(|e| e.name == cand) {
                    ename = cand;
                    break;
                }
                n += 1;
            }
        }
        let eid = EntityId(self.world.next_summon_eid);
        self.world.next_summon_eid += 1;
        let mut ent = Entity::new(eid, ename.clone(), bp.base_speed, bp.max_hp, true);
        ent.base_atk = bp.base_atk;
        ent.base_def = bp.base_def;
        ent.base_effect_res = bp.effect_res;
        ent.level = bp.level;
        ent.max_toughness = bp.max_toughness;
        ent.current_toughness = bp.max_toughness;
        ent.max_stance_count = bp.stance_count.max(1);
        ent.current_stance_count = bp.stance_count.max(1);
        ent.distance_remaining = if is_controller { 1e12 } else { bp.initial_distance };
        ent.is_boss = bp.is_boss;
        ent.is_unselectable = is_controller;
        ent.is_stage_controller = is_controller;
        ent.weaknesses = bp.weaknesses.clone();
        ent.damage_res = bp.damage_res.clone();
        ent.monster_id = bp.monster_id;
        ent.monster_template_id = bp.monster_template_id;
        ent.monster_rank = bp.rank.clone();
        ent.custom_value_tag_hashes = bp.custom_value_tag_hashes.clone();
        ent.max_phase = bp.max_phase.max(bp.phase_max_hps.len() as i32).max(1);
        ent.phase_max_hps = bp.phase_max_hps.clone();
        ent.phase_max_toughnesses = bp.phase_max_toughnesses.clone();

        self.world.next_spawn_seq += 1;
        let seq = self.world.next_spawn_seq;
        ent.spawn_seq = seq;
        self.world.entities.push(ent);
        for (&dk, &dv) in &bp.initial_dynamics {
            self.world.entity_dynamics.insert((ename.clone(), dk), dv);
        }
        self.world
            .newly_summoned_enemies
            .push((ename.clone(), bp.ai_spec_json.clone()));
        ename
    }

    fn apply_wave_ability(
        &mut self,
        wave_ability: Option<&str>,
        wave_ability_params: &[f64],
        clear_previous_ability: bool,
    ) -> Result<(), String> {
        if clear_previous_ability {
            if let Some(prev_ab) = self.active_wave_ability.take() {
                let mut uids_to_destroy: Vec<u64> = Vec::new();
                for uid in self.world.modifier_engine.get_owner_modifier_uids("__LEVEL__", None) {
                    if self
                        .world
                        .modifier_engine
                        .get_modifier(uid)
                        .is_some_and(|m| m.ability_name == prev_ab)
                    {
                        uids_to_destroy.push(uid);
                    }
                }
                let all_ent_names: Vec<String> = self
                    .world
                    .entities
                    .iter()
                    .map(|e| e.name.clone())
                    .collect();
                for ename in &all_ent_names {
                    for uid in self.world.modifier_engine.get_owner_modifier_uids(ename, None) {
                        if self
                            .world
                            .modifier_engine
                            .get_modifier(uid)
                            .is_some_and(|m| m.ability_name == prev_ab)
                        {
                            uids_to_destroy.push(uid);
                        }
                    }
                }
                for uid in uids_to_destroy {
                    let _ = self.world.destroy_modifier_with_lifecycle(uid);
                }
                self.world
                    .added_abilities
                    .remove(&("__LEVEL__".to_string(), prev_ab));
            }
        }

        let Some(ab_name) = wave_ability.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        if !self.world.bundle.abilities.contains_key(ab_name) {
            return Ok(());
        }
        self.active_wave_ability = Some(ab_name.to_string());
        const MAZE_BUFF_PARAM_HASHES: [i32; 5] = [462955996, 59671469, 1625755410, 866240523, -1862642832];
        let mut init_dyn: FxHashMap<i32, f64> = FxHashMap::default();
        for (idx, &val) in wave_ability_params.iter().enumerate() {
            if idx < MAZE_BUFF_PARAM_HASHES.len() {
                let h = MAZE_BUFF_PARAM_HASHES[idx];
                init_dyn.insert(h, val);
                self.world
                    .equip_dynamics
                    .insert(("__LEVEL__".to_string(), ab_name.to_string(), h), val);
            }
        }
        let before_uids: FxHashSet<u64> = self
            .world
            .modifier_engine
            .get_owner_modifier_uids("__LEVEL__", None)
            .into_iter()
            .collect();
        let ent_names: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| !e.is_countdown)
            .map(|e| e.name.clone())
            .collect();
        let mut was_full_before: FxHashSet<String> = FxHashSet::default();
        for ename in &ent_names {
            let prev_max = self
                .world
                .calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
            if self
                .world
                .get_entity(ename)
                .is_some_and(|e| e.current_hp > 0.0 && (e.current_hp - prev_max).abs() <= 1.0)
            {
                was_full_before.insert(ename.clone());
            }
        }
        let mut ctx = ExecutionContext::new("__LEVEL__", ab_name);
        ctx.ability_target_ids = vec!["__LEVEL__".to_string()];
        ctx.modifier_owner_id = Some("__LEVEL__".to_string());
        ctx.local_dynamics = init_dyn;
        self.world
            .added_abilities
            .remove(&("__LEVEL__".to_string(), ab_name.to_string()));
        self.world.execute_ability(ab_name, ctx, "OnAdd")?;
        let after_uids = self
            .world
            .modifier_engine
            .get_owner_modifier_uids("__LEVEL__", None);
        for &uid in &after_uids {
            if let Some(m) = self.world.modifier_engine.get_modifier_mut(uid) {
                if m.ability_name == ab_name {
                    for (idx, &val) in wave_ability_params.iter().enumerate() {
                        if idx < MAZE_BUFF_PARAM_HASHES.len() {
                            m.dynamic_values.insert(MAZE_BUFF_PARAM_HASHES[idx], val);
                        }
                    }
                }
            }
        }
        let new_uids: Vec<u64> = after_uids
            .into_iter()
            .filter(|u| !before_uids.contains(u))
            .collect();
        if !new_uids.is_empty() {
            for ename in &ent_names {
                let mut cctx = ExecutionContext::new("__LEVEL__", ab_name);
                cctx.param_entity_id = Some(ename.clone());
                self.world
                    .dispatch_event_to_modifiers(&new_uids, "OnListenCharacterCreate", &mut cctx)?;
            }
        }
        for ename in &was_full_before {
            let new_max = self
                .world
                .calculate_entity_stat(ename, StatType::MaxHpPercent, false, None);
            if let Some(e) = self.world.get_entity_mut(ename) {
                if new_max > e.current_hp {
                    e.current_hp = new_max;
                }
            }
        }
        Ok(())
    }

    fn transition_to_next_wave(&mut self) -> Result<(), String> {
        let next_wave = self.pending_waves.remove(0);
        self.world.pending_wave_count = self.pending_waves.len();
        self.world.current_wave = (self.world.current_wave + 1).max(next_wave.wave_index);

        // 1. Kill & destroy modifiers of previous wave stage controllers
        let ctrl_names: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| e.is_enemy && e.is_stage_controller)
            .map(|e| e.name.clone())
            .collect();
        for cname in &ctrl_names {
            if let Some(e) = self.world.get_entity_mut(cname) {
                e.current_hp = 0.0;
            }
            let uids = self.world.modifier_engine.get_owner_modifier_uids(cname, None);
            for uid in uids {
                let _ = self.world.destroy_modifier_with_lifecycle(uid);
            }
        }

        // 1b. If wave cleared during an ally's turn before their primary action ran,
        // end the current turn without resetting runway distance (matches Python stage_director.py:1247-1257)
        // so TurnEnd modifier lifetimes tick and the ally immediately re-enters their turn on the next wave.
        if let Some(cur_name) = self.world.current_turn_entity.clone() {
            let should_end_turn = !self.turn_primary_action_done
                && self.world.get_entity(&cur_name).is_some_and(|e| {
                    !e.is_enemy && !e.is_battle_event && !e.is_countdown
                });
            if should_end_turn {
                if let Some(e) = self.world.get_entity_mut(&cur_name) {
                    e.skip_reset_dist_on_turn_end = true;
                }
                self.end_current_turn(&cur_name)?;
            }
        }

        // 2. Clear dead enemies from previous wave (preserve infinite-wave name counters)
        let prev_enemy_names: Vec<String> = self
            .world
            .entities
            .iter()
            .filter(|e| e.is_enemy && !e.is_stage_controller)
            .map(|e| e.name.clone())
            .collect();
        for ename in &prev_enemy_names {
            self.world.record_infinite_seen_name(ename);
        }
        self.world
            .entities
            .retain(|e| !e.is_enemy || e.current_hp > 0.0 || e.is_infinite_hp);
        self.world.removed_from_formation.clear();

        // 3. MoC wave transition: reset living non-enemy runway to 10000 & clear ready queue
        if next_wave.is_moc {
            let legacy_mode = next_wave.enemy_blueprints.is_empty();
            for e in &mut self.world.entities {
                if legacy_mode {
                    e.distance_remaining = 10000.0;
                } else if !e.is_enemy
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
                    && e.base_speed > 0.0
                    && e.distance_remaining < 1e5
                {
                    e.distance_remaining = 10000.0;
                }
            }
            self.world.ready_queue.clear();
            self.world.natural_due_names.clear();
        }

        // 4. Register wave-specific summon blueprints (replace previous wave's summon pool on non-legacy waves)
        if !next_wave.enemy_blueprints.is_empty() {
            self.world.summon_blueprints.clear();
        }
        for (mid, sbp) in &next_wave.summon_blueprints {
            self.world.summon_blueprints.insert(*mid, sbp.clone());
        }

        // 5. Spawn next wave enemies
        let mut spawned_entries: Vec<(String, SummonMonsterBlueprint)> = Vec::new();
        if next_wave.is_infinite_wave {
            self.world.is_infinite_wave = true;
            self.world.infinite_wave_pool = next_wave.enemy_blueprints.clone();
            self.world.infinite_wave_cursor = 0;
            let max_count = if next_wave.infinite_wave_max_count > 0 {
                next_wave.infinite_wave_max_count
            } else {
                next_wave.enemy_blueprints.len()
            };
            self.world.infinite_wave_max_count = max_count;
            let max_field = next_wave.infinite_wave_max_field.max(1);
            self.world.infinite_wave_max_field = max_field;
            self.world.recorded_formation_slots.clear();

            let limit = self.world.infinite_wave_pool.len().min(max_count);
            let mut formation_count = 0usize;
            while self.world.infinite_wave_cursor < limit && formation_count < max_field {
                let (bp, _eg) = self.world.infinite_wave_pool[self.world.infinite_wave_cursor].clone();
                self.world.infinite_wave_cursor += 1;
                let is_controller = bp.monster_id == 8003060
                    || bp
                        .ability_list
                        .iter()
                        .any(|a| a == "Monster_XP_MonsterGroup_00_PassiveSkillInitiate");
                let ename = self.spawn_wave_enemy_from_blueprint(&bp, is_controller);
                if !is_controller {
                    if let Some(e) = self.world.get_entity_mut(&ename) {
                        e.infinite_formation_slot = Some(formation_count);
                    }
                    formation_count += 1;
                }
                spawned_entries.push((ename, bp));
            }
        } else if !next_wave.enemy_blueprints.is_empty() {
            self.world.is_infinite_wave = false;
            self.world.infinite_wave_pool.clear();
            self.world.infinite_wave_cursor = 0;
            self.world.infinite_wave_max_count = 0;
            self.world.recorded_formation_slots.clear();

            for (bp, _eg) in &next_wave.enemy_blueprints {
                let is_controller = bp.monster_id == 8003060
                    || bp
                        .ability_list
                        .iter()
                        .any(|a| a == "Monster_XP_MonsterGroup_00_PassiveSkillInitiate");
                let ename = self.spawn_wave_enemy_from_blueprint(bp, is_controller);
                spawned_entries.push((ename, bp.clone()));
            }
        } else {
            // Legacy WaveSpec path (unit tests & add_wave_enemy)
            for (enemy, skills) in next_wave.enemies {
                self.add_entity(enemy, skills);
            }
            let mut w_ctx = ExecutionContext::new("__LEVEL__", "");
            self.world
                .dispatch_event("OnWaveStart", None, &mut w_ctx)?;
            self.world.sync_views();
            return Ok(());
        }

        self.world.sync_views();
        self.sync_newly_summoned_enemies();

        // 6. Initialize spawned monsters (OnListenCharacterCreate, halos, MaxHP, AbilityList OnAdd, Passive OnStart)
        for (ename, bp) in &spawned_entries {
            self.world.init_spawned_monster(ename, bp)?;
        }
        self.world.sync_views();

        // 7. Apply wave ability (e.g. FantasticStory_Wave_Ability_0001)
        self.apply_wave_ability(
            next_wave.wave_ability.as_deref(),
            &next_wave.wave_ability_params,
            next_wave.clear_previous_ability,
        )?;

        // 8. Dispatch OnWaveMonster & OnEnterBattle, then drain scheduler
        let mut wm_ctx = ExecutionContext::new("__LEVEL__", "");
        self.world
            .dispatch_event("OnWaveMonster", None, &mut wm_ctx)?;
        if !spawned_entries.is_empty() {
            let mut eb_ctx = ExecutionContext::new("__LEVEL__", "");
            self.world
                .dispatch_event("OnEnterBattle", None, &mut eb_ctx)?;
        }
        self.drain_scheduler()?;
        self.sync_newly_summoned_enemies();

        // 9. Non-infinite wave: dispatch OnListenTurnBegin on __LEVEL__
        if !next_wave.is_infinite_wave {
            let mut tb_ctx = ExecutionContext::new("__LEVEL__", "");
            tb_ctx.param_entity_id = Some("__LEVEL__".to_string());
            self.world
                .dispatch_event("OnListenTurnBegin", None, &mut tb_ctx)?;
        }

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
                return Ok(None);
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
        let total_damage: f64 = self
            .world
            .damage_log
            .iter()
            .map(|r| r.breakdown.final_damage)
            .sum();
        Ok(BattleSummary {
            total_turns: self.world.current_turn_id,
            total_actions: self.action_seq,
            final_av: self.world.current_av,
            final_cycle: self.current_cycle(),
            final_wave: self.world.current_wave,
            total_damage,
            total_hits: self.world.damage_log.len(),
            victory: !self.has_living_side(true) && self.pending_waves.is_empty(),
            defeat: !self.has_living_side(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::damage::CritMode;
    use crate::entity::EntityId;

    fn sample_battle() -> TurnSimulator {
        let mut sim = TurnSimulator::new();
        sim.world.crit_mode = CritMode::Always;

        let basic_json = r#"{
            "OnStart": [
                {
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "DamageType": "Quantum",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 1.0}},
                        "StanceValue": {"FixedValue": {"Value": 10.0}},
                        "SPHitRatio": {"FixedValue": {"Value": 20.0}}
                    }
                }
            ]
        }"#;
        let skill_json = r#"{
            "OnStart": [
                {
                    "$type": "RPG.GameCore.AddModifier",
                    "TargetType": {"Alias": "Caster"},
                    "ModifierName": "M_AtkUp"
                },
                {
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "DamageType": "Quantum",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 2.2}},
                        "StanceValue": {"FixedValue": {"Value": 30.0}},
                        "SPHitRatio": {"FixedValue": {"Value": 35.0}}
                    }
                }
            ],
            "Modifiers": {
                "M_AtkUp": {
                    "Stacking": "Replace",
                    "LifeTime": {"FixedValue": {"Value": 2}},
                    "Properties": {"AttackAddedRatio": {"FixedValue": {"Value": 0.40}}}
                }
            }
        }"#;
        let ult_json = r#"{
            "OnStart": [
                {
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AbilityTargetEntity"},
                    "AttackProperty": {
                        "DamageType": "Quantum",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 4.0}},
                        "StanceValue": {"FixedValue": {"Value": 60.0}},
                        "SPHitRatio": {"FixedValue": {"Value": 5.0}}
                    }
                }
            ]
        }"#;
        let enemy_json = r#"{
            "OnStart": [
                {
                    "$type": "RPG.GameCore.DamageByAttackProperty",
                    "TargetType": {"Alias": "AllLightTeam.SelectFirst"},
                    "AttackProperty": {
                        "DamageType": "Physical",
                        "DamageProperty": "Attack",
                        "DamagePercentage": {"FixedValue": {"Value": 0.5}}
                    }
                }
            ]
        }"#;

        sim.world.bundle_mut().load_ability_json("Ab_Basic", basic_json).unwrap();
        sim.world.bundle_mut().load_ability_json("Ab_Skill", skill_json).unwrap();
        sim.world.bundle_mut().load_ability_json("Ab_Ult", ult_json).unwrap();
        sim.world.bundle_mut().load_ability_json("Ab_Enemy", enemy_json).unwrap();

        let mut dps = Entity::new(EntityId(1), "DPS", 134.0, 3500.0, false);
        dps.base_atk = 3000.0;
        dps.base_white_atk = 1200.0;
        dps.base_crit_rate = 1.0;
        dps.base_crit_dmg = 1.5;
        dps.element = "Quantum".to_string();
        dps.max_energy = 100.0;
        dps.energy = 65.0; // Ready to ult after 1 Skill (+35)
        dps.policy = "EE".to_string();

        let mut sup = Entity::new(EntityId(2), "Sup", 160.0, 4000.0, false);
        sup.base_atk = 1800.0;
        sup.element = "Quantum".to_string();
        sup.max_energy = 120.0;
        sup.policy = "A".to_string();

        let mut mob1 = Entity::new(EntityId(3), "Wave1_Mob", 100.0, 35000.0, true);
        mob1.level = 90;
        mob1.max_toughness = 60.0;
        mob1.current_toughness = 60.0;
        mob1.weaknesses = vec!["Quantum".to_string()];

        sim.add_entity(dps, ActorSkillSet::ally("Ab_Basic", "Ab_Skill", "Ab_Ult"));
        sim.add_entity(sup, ActorSkillSet::ally("Ab_Basic", "Ab_Skill", ""));
        sim.add_entity(mob1, ActorSkillSet::enemy(vec!["Ab_Enemy".to_string()]));

        // Wave 2 Boss
        let mut boss2 = Entity::new(EntityId(4), "Wave2_Boss", 110.0, 500000.0, true);
        boss2.level = 90;
        boss2.max_toughness = 120.0;
        boss2.current_toughness = 120.0;
        boss2.weaknesses = vec!["Quantum".to_string()];
        sim.add_wave(WaveSpec {
            wave_index: 2,
            enemies: vec![(boss2, ActorSkillSet::enemy(vec!["Ab_Enemy".to_string()]))],
            ..WaveSpec::default()
        });

        sim
    }

    #[test]
    fn test_turn_simulator_full_loop_ult_and_wave_transition() {
        let mut sim = sample_battle();
        let summary = sim.run_until_av(250.0, 50).unwrap();

        assert!(summary.total_turns >= 6);
        assert!(summary.total_damage > 35000.0, "damage={}", summary.total_damage);
        // Should have fired at least one auto-ultimate
        assert!(sim.turn_log.iter().any(|r| r.action_kind == "Ultimate"));
        // Wave 1 cleared and transitioned to Wave 2
        assert_eq!(summary.final_wave, 2);
        assert!(sim.world.get_entity("Wave2_Boss").is_some());

        // Clone determinism test (for FreeRun beam search & rayon rollouts)
        let mut clone_a = sample_battle();
        let mut clone_b = clone_a.clone();
        let sa = clone_a.run_until_av(150.0, 30).unwrap();
        let sb = clone_b.run_until_av(150.0, 30).unwrap();
        assert!((sa.total_damage - sb.total_damage).abs() < 1e-9);
        assert_eq!(sa.total_turns, sb.total_turns);
        assert_eq!(sa.total_actions, sb.total_actions);
    }
}
