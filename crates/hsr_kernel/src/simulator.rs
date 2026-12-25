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

use crate::entity::Entity;
use crate::expr::dotnet_hash;
use crate::priority_table::{ActionKind, ActionScheduleCategory, FollowUpPhase};
use crate::scheduler::{
    PopResult, ScheduledActionIntent, SchedulerEntityInfo, SchedulerWorld,
    MAX_SCHEDULED_ACTIONS_PER_DRAIN,
};
use crate::status::StatType;
use crate::vm::executor::{BattleWorld, ScheduledPayload};
use crate::vm::predicates::{eval_predicate, PredicateWorld};
use crate::vm::target_alias::{resolve_target_type, ExecutionContext};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

pub use crate::replay::{
    ReplayActionEntry, ReplayAhaTurn, ReplayBattleEventAction, ReplayPlan, ReplayTurnMeta,
    ReplayUltEntry,
};
pub use crate::stage::director::WaveSpec;
pub use crate::stage::enemy_ai::{
    EnemyAIDecision, EnemyAISpec, EnemyAIState, EnemySkillMeta, EnemyUsabilityAxis,
};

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
    pub skill_usable_conditions: FxHashMap<String, Vec<Value>>,
    pub skill_child_lists: FxHashMap<String, Vec<String>>,
    pub skill_ids_by_key: FxHashMap<String, i32>,
    /// Skill keys / entry abilities whose Excel `SkillEffect` deals damage.
    pub damaging_skill_keys: FxHashSet<String>,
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
            skill_usable_conditions: FxHashMap::default(),
            skill_child_lists: FxHashMap::default(),
            skill_ids_by_key: FxHashMap::default(),
            damaging_skill_keys: FxHashSet::default(),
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
    pub targets: Vec<String>,
    pub action_tags: Vec<String>,
    pub dmg_log_start: usize,
    pub dmg_log_end: usize,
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

pub(crate) struct SimSchedulerWorld {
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

/// Complete pure-Rust battle simulator with 1-to-1 parity to `simulator/core.py::TurnSimulator`.
#[derive(Debug, Clone)]
pub struct TurnSimulator {
    pub world: BattleWorld,
    pub auto_ult: bool,
    pub battle_started: bool,

    pub(crate) av_tie_epoch: FxHashMap<String, u64>,
    pub(crate) spawn_seq: FxHashMap<String, usize>,
    pub(crate) next_spawn_seq: usize,

    pub action_seq: u64,
    pub(crate) av_batch_seq: u64,
    pub(crate) turn_began_broken: bool,
    pub(crate) turn_primary_action_done: bool,

    pub skill_sets: crate::vm::executor::Shared<FxHashMap<String, ActorSkillSet>>,
    pub(crate) enemy_turn_cursor: FxHashMap<String, usize>,
    pub enemy_ai_states: FxHashMap<String, EnemyAIState>,
    pub pending_waves: Vec<WaveSpec>,
    pub active_wave_ability: Option<String>,

    pub(crate) pending_ult_actors: FxHashSet<String>,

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
    pub(crate) in_aha_dispatch: bool,
    /// Optional V2 GT non-attack enemy turn skip plan: `(av, enemy_name)`.
    pub enemy_attack_skip_plan: Vec<(f64, String)>,
    /// Optional V2 GT enemy windwalk (`MCommon_FastAction`) fallback names & AV-keyed events.
    pub enemy_windwalk_names: FxHashSet<String>,
    pub enemy_windwalk_events: Vec<(f64, String)>,
    pub has_windwalk_events: bool,
    /// When `true` (interactive manual battle), pause `drain_scheduler()` on player-controlled
    /// extra turns (`ScheduledPayload::InsertAction`) so the player can choose Skill/Basic or insert Ults.
    pub manual_pause_on_insert: bool,
    pub paused_insert_action: Option<crate::vm::world::PendingInsertAction>,
    pub paused_insert_in_hold: bool,
    paused_insert_prev_in_insert: bool,
    pub pending_replay_assist_skill_id: Option<i32>,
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
            skill_sets: crate::vm::executor::Shared::default(),
            enemy_turn_cursor: FxHashMap::default(),
            enemy_ai_states: FxHashMap::default(),
            pending_waves: Vec::new(),
            active_wave_ability: None,
            pending_ult_actors: FxHashSet::default(),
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
            manual_pause_on_insert: false,
            paused_insert_action: None,
            paused_insert_in_hold: false,
            paused_insert_prev_in_insert: false,
            pending_replay_assist_skill_id: None,
        }
    }

    /// Enable fast search-only mode on this simulator, seeding aggregate score accumulators
    /// from any existing `damage_log` / `turn_log` entries so mid-battle clones remain exact.
    pub fn enable_score_only(&mut self) {
        if self.world.score_only {
            return;
        }
        let mut non_player: FxHashSet<&str> = FxHashSet::default();
        for e in &self.world.entities {
            if e.is_enemy || e.is_countdown {
                non_player.insert(e.name.as_str());
            }
        }
        for name in &self.world.removed_non_player_names {
            non_player.insert(name.as_str());
        }
        let mut total_dmg = 0.0_f64;
        let mut total_hits = 0usize;
        let mut player_dmg = 0.0_f64;
        let mut player_hits = 0usize;
        let mut by_actor: FxHashMap<String, f64> = FxHashMap::default();
        for rec in &self.world.damage_log {
            let d = rec.breakdown.final_damage;
            total_dmg += d;
            total_hits += 1;
            if !non_player.contains(rec.attacker_id.as_str()) {
                player_dmg += d;
                player_hits += 1;
                *by_actor.entry(rec.attacker_id.clone()).or_insert(0.0) += d;
            }
        }
        let mut ult_count = 0usize;
        let mut wave_clear_avs: Vec<f64> = Vec::new();
        let mut prev_wave: Option<i32> = None;
        let mut prev_av = 0.0_f64;
        let mut ally_casts: FxHashMap<String, usize> = FxHashMap::default();
        for ev in &self.turn_log {
            if ev.action_kind == "Ultimate" {
                ult_count += 1;
            }
            if let Some(pw) = prev_wave {
                if ev.wave > pw {
                    wave_clear_avs.push(prev_av);
                }
            }
            prev_wave = Some(ev.wave);
            prev_av = ev.av;
            if matches!(ev.action_kind.as_str(), "Skill" | "Ultimate" | "Servant")
                && ev.targets.first().is_some_and(|t| {
                    self.world
                        .get_entity(t)
                        .is_some_and(|te| !te.is_enemy && !te.is_battle_event)
                })
            {
                *ally_casts.entry(ev.actor_name.clone()).or_insert(0) += 1;
            }
        }
        self.world.score_total_damage = total_dmg;
        self.world.score_total_hits = total_hits;
        self.world.score_player_damage = player_dmg;
        self.world.score_player_hits = player_hits;
        self.world.score_by_actor_damage = by_actor;
        self.world.score_ult_count = ult_count;
        self.world.score_wave_clear_avs = wave_clear_avs;
        self.world.score_prev_wave = prev_wave;
        self.world.score_prev_av = prev_av;
        self.world.score_turn_count = self.turn_log.len();
        self.world.score_ally_cast_counts = ally_casts;
        self.world.score_only = true;
    }

    #[inline]
    pub(crate) fn record_turn_score(&mut self, actor_name: &str, action_kind: &str, first_target: Option<&str>) {
        let wave = self.world.current_wave;
        let av = self.world.current_av;
        self.world.score_turn_count += 1;
        if action_kind == "Ultimate" {
            self.world.score_ult_count += 1;
        }
        if let Some(pw) = self.world.score_prev_wave {
            if wave > pw {
                self.world.score_wave_clear_avs.push(self.world.score_prev_av);
            }
        }
        self.world.score_prev_wave = Some(wave);
        self.world.score_prev_av = av;
        if matches!(action_kind, "Skill" | "Ultimate" | "Servant") {
            if let Some(t) = first_target {
                if self
                    .world
                    .get_entity(t)
                    .is_some_and(|te| !te.is_enemy && !te.is_battle_event)
                {
                    if let Some(c) = self.world.score_ally_cast_counts.get_mut(actor_name) {
                        *c += 1;
                    } else {
                        self.world
                            .score_ally_cast_counts
                            .insert(actor_name.to_string(), 1);
                    }
                }
            }
        }
    }

    /// Evaluate official `ConfigCharacter.SkillList[].UsableConditions` predicates for a skill key
    /// without mutating world state (for read-only checks like `can_cast_ultimate`).
    pub fn is_skill_usable_ref(&self, actor_name: &str, skill_key: &str) -> bool {
        let Some(conds) = self
            .skill_sets
            .get(actor_name)
            .and_then(|ss| ss.skill_usable_conditions.get(skill_key))
            .filter(|v| !v.is_empty())
        else {
            return true;
        };
        let mut ctx = ExecutionContext::new(actor_name.to_string(), "");
        ctx.modifier_owner_id = Some(actor_name.to_string());
        conds
            .iter()
            .all(|pred| eval_predicate(&self.world, Some(pred), &ctx).unwrap_or(true))
    }

    /// Evaluate official `ConfigCharacter.SkillList[].UsableConditions` predicates for a skill key.
    pub fn is_skill_usable(&mut self, actor_name: &str, skill_key: &str) -> bool {
        let Some(conds) = self
            .skill_sets
            .get(actor_name)
            .and_then(|ss| ss.skill_usable_conditions.get(skill_key))
            .filter(|v| !v.is_empty())
            .cloned()
        else {
            return true;
        };
        self.world.sync_views();
        let mut ctx = ExecutionContext::new(actor_name.to_string(), "");
        ctx.modifier_owner_id = Some(actor_name.to_string());
        ctx.param_entity_id = Some(actor_name.to_string());
        for pred in &conds {
            if !crate::vm::predicates::eval_predicate(&self.world, Some(pred), &ctx).unwrap_or(true)
            {
                return false;
            }
        }
        true
    }

    pub(crate) fn resolve_battle_event_skill(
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

    pub(crate) fn entity_speed(&mut self, name: &str) -> f64 {
        self.world
            .calculate_entity_stat(name, StatType::Speed, false, None)
    }

    pub(crate) fn entity_remaining_av(&mut self, name: &str) -> f64 {
        let spd = self.entity_speed(name);
        self.world
            .get_entity(name)
            .map(|e| e.remaining_av(spd))
            .unwrap_or(f64::INFINITY)
    }

    #[inline]
    pub(crate) fn round4(v: f64) -> f64 {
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

    pub(crate) fn alive_names(&self) -> Vec<String> {
        self.world
            .entities
            .iter()
            .filter(|e| e.current_hp > 0.0 || e.is_infinite_hp)
            .map(|e| e.name.clone())
            .collect()
    }

    pub(crate) fn has_living_side(&self, is_enemy: bool) -> bool {
        if is_enemy {
            let mut has_any_finite = false;
            let mut has_living_finite = false;
            let mut has_infinite = false;
            for e in &self.world.entities {
                if !e.is_enemy || e.is_countdown || e.is_stage_controller || e.is_battle_event {
                    continue;
                }
                if let Some(ref leader_name) = e.group_leader_name {
                    let leader_dead = self
                        .world
                        .entities
                        .iter()
                        .find(|l| &l.name == leader_name)
                        .is_some_and(|l| l.current_hp <= 0.0 && !l.is_infinite_hp && !l.vm_limbo_pending);
                    if leader_dead {
                        continue;
                    }
                }
                if e.is_infinite_hp {
                    has_infinite = true;
                } else {
                    has_any_finite = true;
                    if e.current_hp > 0.0 || e.vm_limbo_pending {
                        has_living_finite = true;
                    }
                }
            }
            if has_any_finite {
                return has_living_finite;
            }
            return has_infinite;
        }
        self.world.entities.iter().any(|e| {
            !e.is_enemy
                && !e.is_countdown
                && !e.is_stage_controller
                && !e.is_battle_event
                && (e.current_hp > 0.0 || e.is_infinite_hp)
        })
    }

    pub(crate) fn is_entity_action_bar_frozen(&self, name: &str) -> bool {
        self.world
            .get_entity(name)
            .is_some_and(|e| e.is_action_bar_frozen())
    }

    pub(crate) fn scan_due_turns(&mut self, alive: &[String]) {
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
        if self.world.diag.trace_enabled {
            self.world.diag.delay_diag.push((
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
                .dispatch_event("OnAllowAction", Some(&actor_name), &mut tb_ctx)?;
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

    pub(crate) fn default_targets_for(&self, actor_name: &str, actor_is_enemy: bool) -> Vec<String> {
        self.world.default_targets_for(actor_name, actor_is_enemy)
    }

    pub(crate) fn normalize_explicit_skill_targets(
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
            if valid.len() == 2 && picked_names.len() >= 3 {
                if valid[0].0 == 0 {
                    return vec![valid[0].1.clone()];
                }
                if valid[1].0 + 1 == picked_names.len() {
                    return vec![valid[1].1.clone()];
                }
            }
        }
        // When `valid.len() == 2 && picked_names.len() == 2` (or non-blast skills),
        // trust the replay target list order (`selected_target` first).
        if let Some(first_alive) = targets
            .iter()
            .find(|tid| picked_names.iter().any(|n| *n == tid.as_str()))
        {
            return vec![first_alive.clone()];
        }
        vec![targets[0].clone()]
    }

    pub(crate) fn resolve_skill_targets(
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
                // Check per-cast `ally_target_sequence` (clamped to last entry) before static `default_ally_target`.
                let seq_opt: Option<&[String]> = self.world.get_entity(actor_name).and_then(|e| {
                    if !e.ally_target_sequence.is_empty() {
                        Some(e.ally_target_sequence.as_slice())
                    } else {
                        e.master_name
                            .as_deref()
                            .and_then(|m| self.world.get_entity(m))
                            .filter(|me| !me.ally_target_sequence.is_empty())
                            .map(|me| me.ally_target_sequence.as_slice())
                    }
                });
                if let Some(seq) = seq_opt {
                    let prev_ally_casts = if self.world.score_only {
                        self.world
                            .score_ally_cast_counts
                            .get(actor_name)
                            .copied()
                            .unwrap_or(0)
                    } else {
                        self.turn_log
                            .iter()
                            .filter(|ev| {
                                ev.actor_name == actor_name
                                    && matches!(
                                        ev.action_kind.as_str(),
                                        "Skill" | "Ultimate" | "Servant"
                                    )
                                    && ev.targets.first().is_some_and(|t| {
                                        self.world
                                            .get_entity(t)
                                            .is_some_and(|te| !te.is_enemy && !te.is_battle_event)
                                    })
                            })
                            .count()
                    };
                    let desired = &seq[prev_ally_casts.min(seq.len() - 1)];
                    if picked.iter().any(|n| n == desired) {
                        return vec![desired.clone()];
                    }
                }
                let pref = self.world.get_entity(actor_name).and_then(|e| {
                    e.default_ally_target.as_deref().or_else(|| {
                        e.master_name
                            .as_deref()
                            .and_then(|m| self.world.get_entity(m))
                            .and_then(|me| me.default_ally_target.as_deref())
                    })
                });
                if let Some(pref) = pref {
                    if picked.iter().any(|n| n == pref) {
                        return vec![pref.to_string()];
                    }
                }
                if picked.len() > 1 {
                    let path_rank = |p: &str| -> u8 {
                        match p {
                            "Destruction" | "Hunt" | "Erudition" | "Remembrance" | "Elation"
                            | "Warrior" | "Rogue" | "Mage" | "Memory" => 3,
                            "Nihility" | "Warlock" => 2,
                            "Harmony" | "Shaman" => 1,
                            _ => 0,
                        }
                    };
                    picked.sort_by(|a, b| {
                        let ea = self.world.get_entity(a);
                        let eb = self.world.get_entity(b);
                        let sa = ea.map(|e| {
                            (
                                path_rank(&e.path),
                                e.base_crit_rate * e.base_crit_dmg,
                                e.base_atk + e.base_max_hp * 0.25,
                            )
                        });
                        let sb = eb.map(|e| {
                            (
                                path_rank(&e.path),
                                e.base_crit_rate * e.base_crit_dmg,
                                e.base_atk + e.base_max_hp * 0.25,
                            )
                        });
                        sb.map(|x| x.0)
                            .cmp(&sa.map(|x| x.0))
                            .then_with(|| {
                                sb.map(|x| x.1)
                                    .partial_cmp(&sa.map(|x| x.1))
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .then_with(|| {
                                sb.map(|x| x.2)
                                    .partial_cmp(&sa.map(|x| x.2))
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            })
                    });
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

    pub(crate) fn build_scheduler_world(&self) -> SimSchedulerWorld {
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
            return dyn_need;
        }
        cost
    }

    pub fn has_disabled_skill_type(&self, actor_name: &str, skill_type: &str) -> bool {
        if self
            .world
            .direct_skill_type_disables
            .get(actor_name)
            .is_some_and(|s| s.contains(skill_type))
        {
            return true;
        }
        self.world
            .modifier_engine
            .owner_modifier_uids_slice(actor_name, None)
            .iter()
            .any(|&u| {
                self.world
                    .modifier_engine
                    .get_modifier(u)
                    .is_some_and(|m| !m.destroyed && m.disabled_skill_types.contains(skill_type))
            })
    }

    pub fn can_cast_ultimate(&self, actor_name: &str) -> bool {
        let ult_sk_key = self
            .world
            .control_skill_mapping
            .get(&(actor_name.to_string(), "ControlSkill03".to_string()))
            .map(|s| s.as_str())
            .unwrap_or("Skill03");
        let has_ult = self.skill_sets.get(actor_name).is_some_and(|s| {
            s.skill_abilities_by_key
                .get(ult_sk_key)
                .is_some_and(|a| !a.is_empty())
                || !s.ult_ability.is_empty()
        });
        if !has_ult {
            return false;
        }
        if self.replay_plan.is_none()
            && (self.has_disabled_skill_type(actor_name, "Ultra")
                || self.has_disabled_skill_type(actor_name, "ControlSkill03")
                || self
                    .world
                    .modifier_engine
                    .has_behavior_flag(actor_name, "STAT_CTRL", None)
                || self
                    .world
                    .modifier_engine
                    .has_behavior_flag(actor_name, "DisableAction", None)
                || !self.is_skill_usable_ref(actor_name, ult_sk_key))
        {
            return false;
        }
        let req = self.ultimate_energy_required(actor_name);
        if req <= 0.0 {
            return false;
        }
        self.world.get_entity(actor_name).is_some_and(|e| {
            !e.is_enemy
                && !e.is_countdown
                && !e.is_battle_event
                && (e.current_hp > 0.0 || e.is_infinite_hp)
                && e.energy >= req - 1e-4
        })
    }

    /// Return all legally selectable ally targets for `actor_name`'s `sk_key` (e.g. `"Skill02"` / `"Skill03"`),
    /// strictly enforcing official `AvoidSelf`, `AllowFriendServant`, `TargetFilter`, `!is_departed`, and `!is_unselectable`.
    pub fn valid_friend_select_targets(&self, actor_name: &str, sk_key: &str) -> Vec<String> {
        let Some(t_info) = self
            .skill_sets
            .get(actor_name)
            .and_then(|s| s.skill_target_infos.get(sk_key))
        else {
            return Vec::new();
        };
        if t_info.get("TargetType").and_then(Value::as_str) != Some("FriendSelect") {
            return Vec::new();
        }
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
            let mut ctx = ExecutionContext::new(actor_name.to_string(), String::new());
            ctx.ability_target_ids = vec![actor_name.to_string()];
            for tid in resolve_target_type(&self.world, Some(t_filter), &ctx) {
                if let Some(e) = self.world.get_entity(&tid) {
                    if !e.is_enemy
                        && !e.is_countdown
                        && !e.is_battle_event
                        && !e.is_stage_controller
                        && !e.is_departed
                        && !e.is_unselectable
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                        && (!avoid_self || e.name != actor_name)
                        && (!forbid_sv || !e.is_memosprite)
                        && !picked.contains(&e.name)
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
                    && !e.is_stage_controller
                    && !e.is_departed
                    && !e.is_unselectable
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
                    && (!avoid_self || e.name != actor_name)
                    && (!forbid_sv || !e.is_memosprite)
                {
                    picked.push(e.name.clone());
                }
            }
        }
        picked
    }

    /// Return legally selectable ally targets if `summoner_name`'s memosprite blueprint has
    /// a `FriendSelect` skill (e.g. Remembrance summoners whose memosprite buffs a single ally).
    pub fn valid_servant_friend_select_targets(&self, summoner_name: &str) -> Vec<String> {
        let Some(summoner) = self.world.get_entity(summoner_name) else {
            return Vec::new();
        };
        if summoner.is_enemy || summoner.is_memosprite || summoner.avatar_id == 0 {
            return Vec::new();
        }
        let aid = summoner.avatar_id as i32;
        let Some(bp) = self
            .world
            .servant_blueprints
            .get(&(10000 + aid))
            .or_else(|| {
                self.world
                    .servant_blueprints
                    .values()
                    .find(|b| b.servant_id % 10000 == aid)
            })
        else {
            return Vec::new();
        };
        let Some(t_info) = bp
            .skill_target_infos
            .get("Skill02")
            .filter(|ti| ti.get("TargetType").and_then(Value::as_str) == Some("FriendSelect"))
            .or_else(|| {
                bp.skill_target_infos
                    .values()
                    .find(|ti| ti.get("TargetType").and_then(Value::as_str) == Some("FriendSelect"))
            })
        else {
            return Vec::new();
        };
        let avoid_self = t_info
            .get("AvoidSelf")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let forbid_sv = t_info
            .get("AllowFriendServant")
            .and_then(Value::as_str)
            == Some("Forbidden");
        let mut picked = Vec::new();
        for e in &self.world.entities {
            if !e.is_enemy
                && !e.is_countdown
                && !e.is_battle_event
                && !e.is_stage_controller
                && !e.is_departed
                && !e.is_unselectable
                && (e.current_hp > 0.0 || e.is_infinite_hp)
                && (!avoid_self || e.name != bp.name)
                && (!forbid_sv || !e.is_memosprite)
            {
                picked.push(e.name.clone());
            }
        }
        picked
    }

    pub fn request_ultimate(
        &mut self,
        actor_name: &str,
        target_ids: Option<Vec<String>>,
    ) -> bool {
        if !self.can_cast_ultimate(actor_name) || self.pending_ult_actors.contains(actor_name) {
            return false;
        }
        let pid = self.world.next_payload_id;
        self.world.next_payload_id += 1;
        self.world.scheduled_payloads.insert(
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
        let pid = self.world.next_payload_id;
        self.world.next_payload_id += 1;
        self.world.scheduled_payloads.insert(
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


    /// Apply per-skill `entity_skill_props` (`BPNeed`/`BPAdd`) and active
    /// `skill_property_overrides` (`BPNeed`) to an actor's base SP delta.
    pub(crate) fn resolve_sp_delta(&self, actor_id: &str, sk_key: &str, base_sp_delta: i32) -> i32 {
        let mut eff_base = base_sp_delta;
        if let Some(props) = self
            .world
            .entity_skill_props
            .get(&(actor_id.to_string(), sk_key.to_string()))
        {
            let bp_need = props.get("BPNeed").copied().unwrap_or(0.0).round_ties_even() as i32;
            let bp_add = props.get("BPAdd").copied().unwrap_or(0.0).round_ties_even() as i32;
            if bp_need > 0 {
                eff_base = -bp_need;
            } else if bp_add > 0 {
                eff_base = bp_add;
            } else if props.contains_key("BPNeed") || props.contains_key("BPAdd") {
                eff_base = 0;
            }
        }
        if eff_base >= 0 {
            return eff_base;
        }
        let mut sp_cost = -eff_base;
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
    pub(crate) fn consume_non_persistent_skill_overrides(&mut self, actor_id: &str, sk_key: &str) {
        if let Some(list) = self.world.skill_property_overrides.get_mut(actor_id) {
            list.retain(|ov| {
                ov.persistent || (!ov.skill_name.is_empty() && ov.skill_name != sk_key)
            });
            if list.is_empty() {
                self.world.skill_property_overrides.remove(actor_id);
            }
        }
    }


    pub fn enqueue_ready_ultimates(&mut self) -> Vec<String> {
        if !self.has_living_side(true) {
            return Vec::new();
        }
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

    pub(crate) fn complete_deathrattle_action(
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

    pub(crate) fn complete_deathrattle_together(&mut self) -> Result<(), String> {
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

    fn execute_insert_action_body(
        &mut self,
        action: crate::vm::world::PendingInsertAction,
        is_enemy: bool,
        manual_override: Option<(ActionKind, Option<Vec<String>>)>,
    ) -> Result<usize, String> {
        let mut executed = 0usize;
        if action.emit_insert_events {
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
        if let Some((ov_kind, ov_tgts)) = manual_override {
            eff_kind = ov_kind;
            if ov_tgts.is_some() {
                eff_targets = ov_tgts;
            }
        } else if self.replay_plan.is_some() {
            if action.emit_insert_events
                || (is_memosprite_actor && action.category != ActionScheduleCategory::AutoSkill)
            {
                if let Some((dec_kind, dec_tgts)) =
                    self.pop_replay_actor_decision(&action.actor_id, true)
                {
                    eff_kind = dec_kind;
                    if dec_tgts.is_some() {
                        eff_targets = dec_tgts;
                    }
                } else if !is_enemy
                    && !is_memosprite_actor
                    && action.emit_insert_events
                    && action.override_ability.is_none()
                    && action.category != ActionScheduleCategory::AutoSkill
                    && self.replay_plan.as_ref().is_some_and(|p| {
                        p.actor_queues
                            .get(&action.actor_id)
                            .is_none_or(|q| q.is_empty())
                    })
                {
                    // Battle log ended before this player-controlled insert action (e.g. player exited mid-chain):
                    // do not invent unrecorded bonus actions past the log's final decision.
                    if action.emit_insert_events {
                        self.world.in_insert_action = prev_ins;
                    }
                    return Ok(executed);
                }
            } else if action.category == ActionScheduleCategory::AutoSkill {
                self.replay_on_auto_chained_skill(&action.actor_id, 0);
            }
        } else if !is_enemy
            && !is_memosprite_actor
            && action.emit_insert_events
            && action.category != ActionScheduleCategory::AutoSkill
        {
            if let Some((pol, pidx)) = self
                .world
                .get_entity(&action.actor_id)
                .map(|e| (e.policy.clone(), e.policy_index))
            {
                let want_skill = self.eval_policy_want_skill(&action.actor_id, &pol, pidx);
                let skill_sk_key = self
                    .world
                    .control_skill_mapping
                    .get(&(action.actor_id.clone(), "ControlSkill02".to_string()))
                    .cloned()
                    .unwrap_or_else(|| "Skill02".to_string());
                let default_delta = self
                    .skill_sets
                    .get(&action.actor_id)
                    .map(|s| s.skill_sp_delta)
                    .unwrap_or(-1);
                let eff_skill_sp = self.resolve_sp_delta(
                    &action.actor_id,
                    &skill_sk_key,
                    default_delta,
                );
                let cost = (-eff_skill_sp).max(0);
                let has_skill = self.skill_sets.get(&action.actor_id).is_some_and(|ss| {
                    !ss.skill_ability.is_empty()
                        || ss
                            .skill_abilities_by_key
                            .get(&skill_sk_key)
                            .is_some_and(|a| !a.is_empty())
                });
                let can_use_skill = want_skill
                    && has_skill
                    && self.is_skill_usable(&action.actor_id, &skill_sk_key)
                    && !self.has_disabled_skill_type(&action.actor_id, "Skill")
                    && !self.has_disabled_skill_type(&action.actor_id, "BPSkill")
                    && !self.has_disabled_skill_type(&action.actor_id, "ControlSkill02")
                    && !self.world.modifier_engine.has_behavior_flag(
                        &action.actor_id,
                        "DisableBPSkill",
                        None,
                    )
                    && (cost == 0 || self.world.can_consume_sp_with_boost(&action.actor_id, cost));
                if let Some(e) = self.world.get_entity_mut(&action.actor_id) {
                    e.policy_index += 1;
                }
                eff_kind = if can_use_skill {
                    ActionKind::Skill
                } else {
                    ActionKind::Basic
                };
            }
        }
        let exec_res: Result<(), String> = (|| {
            self.world.continuous_skill_uses = 0;
            self.world.continuous_skill_count_baseline =
                if self.world.continuous_skill_caps.contains_key(&action.actor_id) {
                    Some(self.world.skill_count_layers(&action.actor_id))
                } else {
                    None
                };
            if matches!(eff_kind, ActionKind::Skill) {
                self.world.continuous_skill_uses += 1;
            }
            if let Some((ref entry_ab, ref st)) = action.override_ability {
                let mut ab_tgts = if let Some(ref ts) = eff_targets {
                    ts.iter()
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
                        .cloned()
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                if ab_tgts.is_empty() && !is_enemy {
                    ab_tgts = self
                        .world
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
                        .collect();
                }
                let eff_st = match st.as_str() {
                    "Skill" => "BPSkill",
                    other => other,
                };
                let sk_key = self
                    .skill_sets
                    .get(&action.actor_id)
                    .and_then(|ss| {
                        ss.skill_abilities_by_key
                            .iter()
                            .find(|(_, ab)| ab.as_str() == entry_ab.as_str())
                            .map(|(k, _)| k.clone())
                    })
                    .or_else(|| {
                        self.world
                            .entity_skills_by_key
                            .get(&action.actor_id)
                            .and_then(|m| {
                                m.iter()
                                    .find(|(_, (ab, _))| ab.as_str() == entry_ab.as_str())
                                    .map(|(k, _)| k.clone())
                            })
                    })
                    .unwrap_or_default();
                self.execute_skill_frame_with_ctx(
                    &action.actor_id,
                    entry_ab,
                    &sk_key,
                    ab_tgts,
                    eff_st,
                    eff_st,
                    false,
                    (!action.dynamic_values.is_empty()).then(|| action.dynamic_values.clone()),
                    (!action.custom_strings.is_empty()).then(|| action.custom_strings.clone()),
                )?;
                executed += 1;
            } else if self.execute_insert_single_action(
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
                if hold_guard >= 48 {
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
                } else if !is_enemy {
                    let skill_sk_key = self
                        .world
                        .control_skill_mapping
                        .get(&(action.actor_id.clone(), "ControlSkill02".to_string()))
                        .cloned()
                        .unwrap_or_else(|| "Skill02".to_string());
                    let default_delta = self
                        .skill_sets
                        .get(&action.actor_id)
                        .map(|s| s.skill_sp_delta)
                        .unwrap_or(-1);
                    let eff_skill_sp = self.resolve_sp_delta(
                        &action.actor_id,
                        &skill_sk_key,
                        default_delta,
                    );
                    let cost = (-eff_skill_sp).max(0);
                    let skill_disabled = self.has_disabled_skill_type(&action.actor_id, "Skill")
                        || self.has_disabled_skill_type(&action.actor_id, "BPSkill")
                        || self.has_disabled_skill_type(&action.actor_id, "ControlSkill02")
                        || self.world.modifier_engine.has_behavior_flag(
                            &action.actor_id,
                            "DisableBPSkill",
                            None,
                        );
                    let can_continue_skill = hold_guard <= 30
                        && !skill_disabled
                        && !self.world.should_stop_continuous_skill(&action.actor_id)
                        && self.is_skill_usable(&action.actor_id, &skill_sk_key)
                        && (cost == 0
                            || self.world.can_consume_sp_with_boost(&action.actor_id, cost));
                    if can_continue_skill {
                        self.world.continuous_skill_uses += 1;
                    }
                    Some((
                        if can_continue_skill {
                            ActionKind::Skill
                        } else {
                            ActionKind::Basic
                        },
                        None,
                    ))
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
        Ok(executed)
    }

    pub fn crazy_ai_valid_types(&self, actor_name: &str) -> Option<Vec<String>> {
        let mut best: Option<(u64, &Vec<String>)> = None;
        for (&uid, m) in self.world.modifier_engine.by_uid.iter() {
            if let Some(entries) = m.attached_crazy_ai_behaviors.get(actor_name) {
                if let Some((_, valid_types)) = entries.last() {
                    if best.is_none_or(|(best_uid, _)| uid > best_uid) {
                        best = Some((uid, valid_types));
                    }
                }
            }
        }
        if let Some((_, valid_types)) = best {
            return if valid_types.is_empty() {
                None
            } else {
                Some(valid_types.clone())
            };
        }
        self.world
            .static_crazy_ai_behaviors
            .get(actor_name)
            .and_then(|v| v.last())
            .and_then(|(_, valid_types)| {
                if valid_types.is_empty() {
                    None
                } else {
                    Some(valid_types.clone())
                }
            })
    }

    pub fn is_manual_skill_locked(&mut self, actor_name: &str) -> bool {
        let skill_sk_key = self
            .world
            .control_skill_mapping
            .get(&(actor_name.to_string(), "ControlSkill02".to_string()))
            .cloned()
            .unwrap_or_else(|| "Skill02".to_string());
        let has_skill = self.skill_sets.get(actor_name).is_some_and(|ss| {
            !ss.skill_ability.is_empty()
                || ss
                    .skill_abilities_by_key
                    .get(&skill_sk_key)
                    .is_some_and(|a| !a.is_empty())
        });
        let crazy_blocks_skill = self.crazy_ai_valid_types(actor_name).is_some_and(|vt| {
            !vt.iter()
                .any(|t| matches!(t.as_str(), "BPSkill" | "Skill" | "ControlSkill02"))
        });
        !has_skill
            || crazy_blocks_skill
            || !self.is_skill_usable(actor_name, &skill_sk_key)
            || self.has_disabled_skill_type(actor_name, "Skill")
            || self.has_disabled_skill_type(actor_name, "BPSkill")
            || self.has_disabled_skill_type(actor_name, "ControlSkill02")
            || self.world.modifier_engine.has_behavior_flag(
                actor_name,
                "DisableBPSkill",
                None,
            )
            || (self.world.scheduler.continuous_action_hold()
                && self.world.should_stop_continuous_skill(actor_name))
    }

    pub fn can_use_manual_skill(&mut self, actor_name: &str) -> bool {
        if self.is_manual_skill_locked(actor_name) {
            return false;
        }
        let skill_sk_key = self
            .world
            .control_skill_mapping
            .get(&(actor_name.to_string(), "ControlSkill02".to_string()))
            .cloned()
            .unwrap_or_else(|| "Skill02".to_string());
        let default_delta = self
            .skill_sets
            .get(actor_name)
            .map(|s| s.skill_sp_delta)
            .unwrap_or(-1);
        let eff_skill_sp = self.resolve_sp_delta(actor_name, &skill_sk_key, default_delta);
        let cost = (-eff_skill_sp).max(0);
        cost == 0 || self.world.can_consume_sp_with_boost(actor_name, cost)
    }

    pub fn resume_paused_insert_action(
        &mut self,
        kind: ActionKind,
        target_ids: Option<Vec<String>>,
    ) -> Result<bool, String> {
        let Some(action) = self.paused_insert_action.take() else {
            return Ok(false);
        };
        let is_enemy = self
            .world
            .get_entity(&action.actor_id)
            .is_some_and(|e| e.is_enemy);
        if self.manual_pause_on_insert {
            if !self.paused_insert_in_hold {
                self.paused_insert_prev_in_insert = self.world.in_insert_action;
                self.world.in_insert_action = true;
                self.world.continuous_skill_uses = 0;
                self.world.continuous_skill_count_baseline =
                    if self.world.continuous_skill_caps.contains_key(&action.actor_id) {
                        Some(self.world.skill_count_layers(&action.actor_id))
                    } else {
                        None
                    };
            }
            if matches!(kind, ActionKind::Skill) {
                self.world.continuous_skill_uses += 1;
            }
            let exec_res = self.execute_insert_single_action(
                &action.actor_id,
                kind,
                target_ids,
                is_enemy,
            );
            if let Err(err) = exec_res {
                while self.world.scheduler.continuous_action_hold() {
                    self.world.scheduler.release_continuous_action_hold();
                }
                self.world.in_insert_action = self.paused_insert_prev_in_insert;
                self.paused_insert_in_hold = false;
                return Err(err);
            }
            let still_alive = self
                .world
                .get_entity(&action.actor_id)
                .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
            if self.world.scheduler.continuous_action_hold() && still_alive {
                self.paused_insert_action = Some(action);
                self.paused_insert_in_hold = true;
                return Ok(true);
            }
            while self.world.scheduler.continuous_action_hold() {
                self.world.scheduler.release_continuous_action_hold();
            }
            if self.world.merged_attack_scope_active {
                self.world.merged_attack_scope_active = false;
                self.world.settle_attack_boundary()?;
            }
            self.world.in_insert_action = self.paused_insert_prev_in_insert;
            self.paused_insert_in_hold = false;
            if action.emit_insert_events {
                let mut ev_ctx = ExecutionContext::new(action.actor_id.clone(), String::new());
                ev_ctx.param_entity_id = Some(action.actor_id.clone());
                ev_ctx.param_strings = action.custom_tags;
                self.world
                    .dispatch_event("OnInsertActionFinish", Some(&action.actor_id), &mut ev_ctx)?;
                self.world
                    .dispatch_event("OnListenInsertActionFinish", None, &mut ev_ctx)?;
            }
            self.drain_scheduler()?;
            return Ok(true);
        }
        self.execute_insert_action_body(action, is_enemy, Some((kind, target_ids)))?;
        self.drain_scheduler()?;
        Ok(true)
    }

    pub fn drain_scheduler(&mut self) -> Result<usize, String> {
        let mut executed = 0usize;
        for _ in 0..MAX_SCHEDULED_ACTIONS_PER_DRAIN {
            let sw = self.build_scheduler_world();
            self.world.scheduler.commit_staging_wave(&sw);
            if self.paused_insert_action.is_some() {
                if let Some(ult_intent) = self.world.scheduler.pop_pending_ultimate() {
                    if let Some(ScheduledPayload::Ultimate {
                        actor_name,
                        target_ids,
                    }) = self.world.scheduled_payloads.remove(&ult_intent.payload_id)
                    {
                        self.pending_ult_actors.remove(&actor_name);
                        if self.execute_ultimate_now(&actor_name, target_ids)? {
                            executed += 1;
                        }
                        if self.can_transition_wave() {
                            self.transition_to_next_wave()?;
                        }
                        continue;
                    }
                }
                break;
            }
            let next_allows_ult = self
                .world
                .scheduler
                .peek_next_immediate_payload_id()
                .and_then(|pid| self.world.scheduled_payloads.get(&pid))
                .is_some_and(|p| matches!(p, ScheduledPayload::InsertAction { action } if action.can_insert_ultra_skill));
            if next_allows_ult {
                if self.replay_plan.is_some() {
                    self.replay_on_drain_boundary();
                }
                if let Some(ult_intent) = self.world.scheduler.pop_pending_ultimate() {
                    if let Some(ScheduledPayload::Ultimate {
                        actor_name,
                        target_ids,
                    }) = self.world.scheduled_payloads.remove(&ult_intent.payload_id)
                    {
                        self.pending_ult_actors.remove(&actor_name);
                        if self.execute_ultimate_now(&actor_name, target_ids)? {
                            executed += 1;
                        }
                        if self.can_transition_wave() {
                            self.transition_to_next_wave()?;
                        }
                        continue;
                    }
                }
            }
            match self.world.scheduler.pop_next_intent(&sw) {
                PopResult::Intent(intent) => {
                    let Some(payload) = self.world.scheduled_payloads.remove(&intent.payload_id) else {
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
                                let had_explicit_targets = !eff_target_ids.is_empty();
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
                                } else if had_explicit_targets {
                                    Vec::new()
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
                                if eff_target_ids.is_empty() && had_explicit_targets {
                                    if self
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
                                    }
                                    self.complete_deathrattle_action(&actor_name, intent.priority_key.as_deref())?;
                                    continue;
                                }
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
                            if self.world.track_action_tags {
                                self.world.action_template_tags.clear();
                            }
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
                            let mut ins_pre_ctx =
                                ExecutionContext::new(actor_name.clone(), ability_name.clone());
                            ins_pre_ctx.param_entity_id = Some(actor_name.clone());
                            self.world.dispatch_param_flag_callback(
                                "CallBackBefore_OnListenInsertAbilityStart",
                                &ins_pre_ctx,
                            )?;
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
                                        let gain = sb * err;
                                        let mut actual_gain = 0.0;
                                        if let Some(e) = self.world.get_entity_mut(&ep_tid) {
                                            let prev = e.energy;
                                            e.energy = (e.energy + gain).clamp(0.0, e.max_energy);
                                            actual_gain = e.energy - prev;
                                        }
                                        self.world.notify_clamped_property_change(
                                            &ep_tid,
                                            "CurrentSP",
                                            gain,
                                        )?;
                                        if self
                                            .world
                                            .modifier_engine
                                            .has_event_listeners("OnSPChange", Some(&ep_tid))
                                        {
                                            let mut sp_ctx = ExecutionContext::new(
                                                actor_name.clone(),
                                                String::new(),
                                            );
                                            sp_ctx.param_entity_id = Some(ep_tid.clone());
                                            sp_ctx.change_value = actual_gain;
                                            sp_ctx.change_value2 = gain;
                                            sp_ctx.change_raw_delta = gain;
                                            sp_ctx.change_clamped_add =
                                                (gain - actual_gain).max(0.0);
                                            self.world.dispatch_event(
                                                "OnSPChange",
                                                Some(&ep_tid),
                                                &mut sp_ctx,
                                            )?;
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
                            self.world.dispatch_event("OnInsertAbilityFinish", Some(&actor_name), &mut fin_ctx)?;
                            self.world.dispatch_event("OnListenInsertAbilityFinish", None, &mut fin_ctx)?;
                            self.world.dispatch_event("OnListenInsertActionFinish", None, &mut fin_ctx)?;
                            let mut settle_ctx = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                            settle_ctx.param_entity_id = Some(actor_name.clone());
                            settle_ctx.param_flags.push("CallBack_SettleSkillOrInsertAbility".to_string());
                            self.world.dispatch_event("CheckParamFlagCallBack", None, &mut settle_ctx)?;
                            self.complete_deathrattle_action(&actor_name, intent.priority_key.as_deref())?;
                            if self.world.score_only {
                                self.record_turn_score(&actor_name, &skill_type, None);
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
                                    actor_name,
                                    action_kind: skill_type,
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
                                    if self.world.track_action_tags {
                                        self.world.action_template_tags.clear();
                                    }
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
                                    if self.world.score_only {
                                        self.record_turn_score(&unit.tid, "Elation", None);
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
                                            actor_name: unit.tid,
                                            action_kind: "Elation".to_string(),
                                            ability_name: unit.entry_ab,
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
                                    executed += 1;
                                }
                            }
                            self.world.elation_time_remaining =
                                self.world.elation_time_remaining.saturating_sub(1);
                            if self.world.elation_time_remaining == 0 {
                                self.world.trigger_elation_wait_end()?;
                            }
                        }
                        ScheduledPayload::InsertElationUnit { item } => {
                            let unit = item.unit;
                            let run_abort = |world: &mut BattleWorld, on_abort: &Option<Value>, pred_ctx: &ExecutionContext, actor_id: &str| -> Result<(), String> {
                                if let Some(Value::Array(arr)) = on_abort {
                                    let mut actx = pred_ctx.clone();
                                    actx.caster_id = actor_id.to_string();
                                    world.execute_tasks(arr, &mut actx)?;
                                }
                                Ok(())
                            };
                            let ent_ok = self
                                .world
                                .get_entity(&unit.tid)
                                .is_some_and(|e| {
                                    (e.current_hp > 0.0 || e.is_infinite_hp)
                                        && !(e.avatar_change_target_id.is_some() && !e.is_enemy)
                                });
                            let blocked = !item.abort_behavior_flags.is_empty()
                                && item.abort_behavior_flags.iter().any(|f| {
                                    self.world.modifier_engine.has_behavior_flag(&unit.tid, f, None)
                                });
                            if !ent_ok || blocked {
                                run_abort(&mut self.world, &item.on_abort, &item.pred_ctx, &unit.tid)?;
                                continue;
                            }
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
                            if !should_run {
                                run_abort(&mut self.world, &item.on_abort, &item.pred_ctx, &unit.tid)?;
                                continue;
                            }
                            self.action_seq += 1;
                            self.av_batch_seq += 1;
                            let dmg_before = self.world.damage_log.len();
                            if self.world.track_action_tags {
                                self.world.action_template_tags.clear();
                            }
                            let mut ev_ctx = ExecutionContext::new(unit.tid.clone(), unit.entry_ab.clone());
                            ev_ctx.param_entity_id = Some(unit.tid.clone());
                            ev_ctx.param_strings = item.param_strings.clone();
                            self.world.dispatch_param_flag_callback(
                                "CallBackBefore_OnListenInsertAbilityStart",
                                &ev_ctx,
                            )?;
                            self.world.dispatch_event("OnBeforeInsertActionPrepare", Some(&unit.tid), &mut ev_ctx)?;
                            self.world.dispatch_event("OnInsertActionStart", Some(&unit.tid), &mut ev_ctx)?;
                            self.world.dispatch_event("OnListenInsertActionStart", None, &mut ev_ctx)?;

                            let prev_ov = self.world.elation_time_override_points;
                            if item.override_points > 0.0 {
                                self.world.elation_time_override_points = item.override_points;
                            }
                            let mut prev_dyns: Vec<(i32, Option<f64>)> = Vec::new();
                            for (kh, dv) in &item.dynamic_values {
                                let prev = self.world.entity_dynamics.get_str(&unit.tid, *kh);
                                prev_dyns.push((*kh, prev));
                                self.world.set_entity_dynamic_and_notify(&unit.tid, *kh, *dv)?;
                            }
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
                            self.world.elation_time_override_points = prev_ov;
                            for (kh, prev_opt) in prev_dyns {
                                if let Some(pv) = prev_opt {
                                    self.world.entity_dynamics.insert_str(&unit.tid, kh, pv);
                                } else {
                                    self.world.entity_dynamics.remove_str(&unit.tid, kh);
                                }
                            }
                            res?;

                            let mut fin_ctx = ExecutionContext::new(unit.tid.clone(), unit.entry_ab.clone());
                            fin_ctx.param_entity_id = Some(unit.tid.clone());
                            fin_ctx.param_strings = item.param_strings;
                            if !unit.entry_ab.is_empty() && !fin_ctx.param_strings.contains(&unit.entry_ab) {
                                fin_ctx.param_strings.push(unit.entry_ab.clone());
                            }
                            self.world.dispatch_event("OnInsertAbilityFinish", Some(&unit.tid), &mut fin_ctx)?;
                            self.world.dispatch_event("OnInsertActionFinish", Some(&unit.tid), &mut fin_ctx)?;
                            self.world.dispatch_event("OnListenInsertAbilityFinish", None, &mut fin_ctx)?;
                            self.world.dispatch_event("OnListenInsertActionFinish", None, &mut fin_ctx)?;
                            let mut settle_ctx = ExecutionContext::new(unit.tid.clone(), unit.entry_ab.clone());
                            settle_ctx.param_entity_id = Some(unit.tid.clone());
                            settle_ctx.param_flags.push("CallBack_SettleSkillOrInsertAbility".to_string());
                            self.world.dispatch_event("CheckParamFlagCallBack", None, &mut settle_ctx)?;

                            if self.world.score_only {
                                self.record_turn_score(&unit.tid, "Elation", None);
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
                                    actor_name: unit.tid,
                                    action_kind: "Elation".to_string(),
                                    ability_name: unit.entry_ab,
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
                            executed += 1;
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
                            if !action.abort_behavior_flags.is_empty()
                                && action.abort_behavior_flags.iter().any(|flg| {
                                    self.world.modifier_engine.has_behavior_flag(
                                        &action.actor_id,
                                        flg,
                                        None,
                                    )
                                })
                            {
                                run_abort(&mut self.world, &action.on_insert_abort, &action.pred_ctx, &action.actor_id)?;
                                continue;
                            }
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
                            }
                            let is_memosprite_actor = self
                                .world
                                .get_entity(&action.actor_id)
                                .is_some_and(|e| e.is_memosprite);
                            if self.manual_pause_on_insert
                                && self.replay_plan.is_none()
                                && !is_enemy
                                && !is_memosprite_actor
                                && action.emit_insert_events
                                && action.category != ActionScheduleCategory::AutoSkill
                            {
                                let mut ev_ctx = ExecutionContext::new(action.actor_id.clone(), String::new());
                                ev_ctx.param_entity_id = Some(action.actor_id.clone());
                                ev_ctx.param_strings = action.custom_tags.clone();
                                self.world.dispatch_event("OnBeforeInsertActionPrepare", Some(&action.actor_id), &mut ev_ctx)?;
                                self.world.dispatch_event("OnInsertActionStart", Some(&action.actor_id), &mut ev_ctx)?;
                                self.world.dispatch_event("OnListenInsertActionStart", None, &mut ev_ctx)?;
                                self.paused_insert_action = Some(action);
                                return Ok(executed);
                            }
                            executed += self.execute_insert_action_body(action, is_enemy, None)?;
                        }
                    }
                    if self.replay_plan.is_some() {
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
                        let sw_end = self.build_scheduler_world();
                        self.world.scheduler.commit_staging_wave(&sw_end);
                        if self.world.scheduler.has_pending() {
                            continue;
                        }
                    }
                    if self.auto_ult
                        && !self.world.scheduler.continuous_action_hold()
                        && !self.enqueue_ready_ultimates().is_empty()
                    {
                        continue;
                    }
                    break;
                }
                PopResult::Blocked => break,
            }
        }
        Ok(executed)
    }

    /// Evaluate whether `actor_name` should attempt Skill (`true`) or Basic (`false`)
    /// under `policy` at step `policy_idx`.
    ///
    /// Preserves fixed `"E"`/`"ALWAYS_SKILL"`, `"A"`/`"ALWAYS_BASIC"`, and cyclic
    /// `E`/`A` strings, and supports generic state-aware `"S"`/`"SMART_SUPPORT"`.
    pub fn eval_policy_want_skill(
        &self,
        actor_name: &str,
        policy: &str,
        policy_idx: usize,
    ) -> bool {
        let trimmed = policy.trim().to_ascii_uppercase();
        if trimmed.is_empty() || trimmed == "ALWAYS_SKILL" || trimmed == "E" {
            return true;
        }
        if trimmed == "ALWAYS_BASIC" || trimmed == "A" {
            return false;
        }
        if trimmed == "S" || trimmed == "SMART_SUPPORT" {
            if policy_idx == 0 {
                return true;
            }
            let mut min_life: Option<f64> = None;
            let mut check_owner = |owner: &str| {
                let uids = self.world.modifier_engine.owner_modifier_uids_slice(owner, None);
                if !uids.is_empty() {
                    for uid in uids {
                        if let Some(m) = self.world.modifier_engine.by_uid.get(uid) {
                            if m.caster_id == actor_name && m.status_type != "Debuff" {
                                if let Some(lt) = m.life_time {
                                    if lt > 0.0 && lt < 99.0 {
                                        min_life = Some(min_life.map_or(lt, |cur| cur.min(lt)));
                                    }
                                }
                            }
                        }
                    }
                }
            };
            for e in &self.world.entities {
                if !e.is_enemy
                    && !e.is_countdown
                    && !e.is_battle_event
                    && !e.is_stage_controller
                    && !e.is_departed
                    && (e.current_hp > 0.0 || e.is_infinite_hp)
                {
                    check_owner(&e.name);
                }
            }
            for global_owner in ["__LEVEL__", "__LIGHT_TEAM__"] {
                check_owner(global_owner);
            }
            if min_life.is_none_or(|lt| lt <= 1.0) {
                return true;
            }
            if self.world.sp.current_sp >= (self.world.sp.max_sp - 1).max(1) {
                return true;
            }
            return false;
        }
        let bytes = trimmed.as_bytes();
        let ch = bytes[policy_idx % bytes.len()] as char;
        ch == 'E'
    }

    /// Replace all stage enemies, pending waves, and enemy AI/countdowns with `count` (1..=5)
    /// infinite-HP non-attacking training dummies for pure damage-comparison sandboxes.
    ///
    /// When `always_broken` is `true`, dummies spawn already toughness-broken (`current_toughness = 0`,
    /// `is_broken = true`, `toughness_dmg_reduction = 0`), keeping BrokenMult = 1.0 and enabling
    /// SuperBreak from the first hit.
    pub fn replace_with_dummy_enemies(
        &mut self,
        count: usize,
        level: i32,
        base_res: f64,
        max_toughness: f64,
        weaknesses: &[String],
        always_broken: bool,
    ) {
        let count = count.clamp(1, 5);
        let removed_names: FxHashSet<String> = self
            .world
            .entities
            .iter()
            .filter(|e| e.is_enemy || e.is_countdown || e.is_battle_event)
            .map(|e| e.name.clone())
            .collect();

        self.pending_waves.clear();
        self.world.pending_wave_count = 0;
        self.active_wave_ability = None;
        self.world.has_cycle_aha_extra_turn = false;
        self.enemy_ai_states.clear();
        self.enemy_turn_cursor.clear();
        self.enemy_target_plan.clear();
        self.enemy_target_plan_used.clear();
        self.enemy_attack_skip_plan.clear();
        self.enemy_windwalk_names.clear();
        self.enemy_windwalk_events.clear();
        self.has_windwalk_events = false;

        self.world
            .entities
            .retain(|e| !removed_names.contains(&e.name));
        for name in &removed_names {
            self.skill_sets.remove(name);
            let uids = self.world.modifier_engine.take_owner_modifier_uids(name);
            for uid in uids {
                self.world.modifier_engine.by_uid.remove(&uid);
            }
            self.world.status_mgr.remove_all_for_target(name);
        }

        let labels: &[&str] = match count {
            1 => &["木桩·主"],
            2 => &["木桩·主", "木桩·右"],
            3 => &["木桩·左", "木桩·主", "木桩·右"],
            4 => &["木桩·1", "木桩·主", "木桩·3", "木桩·4"],
            _ => &["木桩·1", "木桩·2", "木桩·主", "木桩·4", "木桩·5"],
        };
        let center_slot = match count {
            1 | 2 => 0,
            3 | 4 => 1,
            _ => 2,
        };
        let next_base_id = self
            .world
            .entities
            .iter()
            .map(|e| e.id.0)
            .max()
            .unwrap_or(0)
            + 10;

        let all_elements = [
            "Physical",
            "Fire",
            "Ice",
            "Lightning",
            "Wind",
            "Quantum",
            "Imaginary",
        ];
        let mut res_map: FxHashMap<String, f64> = FxHashMap::default();
        for el in all_elements {
            res_map.insert(el.to_string(), base_res);
        }
        let eff_tough = max_toughness.max(0.0);

        let mut spawned_names = Vec::with_capacity(count);
        for slot in 0..count {
            let name = labels[slot].to_string();
            let mut dummy = Entity::new(
                crate::entity::EntityId(next_base_id + slot as u32),
                name.clone(),
                0.0,
                1_000_000_000.0,
                true,
            );
            dummy.level = level.max(1);
            dummy.base_def = (dummy.level as f64) * 10.0 + 200.0;
            // Keep `is_dummy = false` (in hsr_kernel `is_dummy` marks DummyCharacter BattleEvents,
            // NOT enemy training dummies) and keep `base_max_hp` finite so HP-ratio reads stay 1.0
            // instead of `inf / inf = NaN`, while `is_infinite_hp = true` prevents HP loss & death.
            dummy.is_dummy = false;
            dummy.is_infinite_hp = true;
            dummy.is_boss = slot == center_slot;
            dummy.formation_index = Some(slot as i32);
            dummy.distance_remaining = f64::INFINITY;
            dummy.have_action_delay = false;
            dummy.action_delay_locked = true;
            dummy.skip_current_turn = true;
            dummy.max_toughness = eff_tough;
            if always_broken {
                dummy.current_toughness = 0.0;
                dummy.is_broken = true;
                dummy.toughness_dmg_reduction = 0.0;
            } else {
                dummy.current_toughness = eff_tough;
                dummy.toughness_dmg_reduction = if eff_tough > 0.0 { 0.10 } else { 0.0 };
            }
            dummy.weaknesses = weaknesses.to_vec();
            dummy.base_weaknesses = Some(weaknesses.to_vec());
            dummy.damage_res = res_map.clone();
            dummy.base_damage_res = Some(res_map.clone());
            dummy.monster_phase = 1;
            dummy.max_phase = 1;
            self.add_entity(dummy, ActorSkillSet::enemy(Vec::new()));
            spawned_names.push(name);
        }

        self.world.sync_views();
        for name in &spawned_names {
            let mut create_ctx =
                crate::vm::target_alias::ExecutionContext::new("__LEVEL__", "");
            create_ctx.param_entity_id = Some(name.clone());
            let _ = self.world.dispatch_param_flag_callback(
                "CallBackBefore_OnListenCharacterCreate",
                &create_ctx,
            );
            let _ = self
                .world
                .dispatch_event("OnListenCharacterCreate", None, &mut create_ctx);
            let _ = self.world.attach_halos_to_new_entity(name);
        }
        self.world.sync_views();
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
                        "SPHitRatio": {"FixedValue": {"Value": 1.0}}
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
                        "SPHitRatio": {"FixedValue": {"Value": 1.0}}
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
                        "SPHitRatio": {"FixedValue": {"Value": 1.0}}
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

        let mut dps_skills = ActorSkillSet::ally("Ab_Basic", "Ab_Skill", "Ab_Ult");
        dps_skills.skill_sp_bases.insert("Skill01".to_string(), 20.0);
        dps_skills.skill_sp_bases.insert("Skill02".to_string(), 35.0);
        dps_skills.skill_sp_bases.insert("Skill03".to_string(), 5.0);
        let mut sup_skills = ActorSkillSet::ally("Ab_Basic", "Ab_Skill", "");
        sup_skills.skill_sp_bases.insert("Skill01".to_string(), 20.0);
        sup_skills.skill_sp_bases.insert("Skill02".to_string(), 35.0);
        sim.add_entity(dps, dps_skills);
        sim.add_entity(sup, sup_skills);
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

    #[test]
    fn test_enqueue_ready_ultimates_skips_when_no_living_enemies() {
        let mut sim = sample_battle();
        sim.auto_ult = true;
        if let Some(dps) = sim.world.get_entity_mut("DPS") {
            dps.energy = dps.max_energy;
        }
        if let Some(mob) = sim.world.get_entity_mut("Wave1_Mob") {
            mob.current_hp = 0.0;
        }
        let enqueued = sim.enqueue_ready_ultimates();
        assert!(
            enqueued.is_empty(),
            "auto_ult must not enqueue ultimates when 0 living enemies remain; got {enqueued:?}"
        );
    }

    #[test]
    fn test_eval_policy_smart_support() {
        use crate::vm::modifier_engine::AddModifierParams;

        let mut sim = sample_battle();
        sim.start_battle(false).unwrap();
        sim.world.sp.max_sp = 5;
        sim.world.sp.current_sp = 2;

        // Turn 0 always wants Skill to establish opening buff/field.
        assert!(sim.eval_policy_want_skill("Sup", "S", 0));

        // After turn 0 with no active timed buff -> Skill.
        assert!(sim.eval_policy_want_skill("Sup", "S", 1));

        // Active timed buff (> 1.0 turn remaining) and low SP -> Basic.
        let bundle = sim.world.bundle.clone();
        let uid = sim
            .world
            .modifier_engine
            .add_modifier(
                &bundle,
                AddModifierParams {
                    mod_name: "M_AtkUp",
                    caster_id: "Sup",
                    owner_id: "DPS",
                    ability_name: "Ab_Skill",
                    reference_mod_name: "M_AtkUp",
                    life_time: Some(2.0),
                    ..Default::default()
                },
                |_| 0.0,
            )
            .unwrap()
            .uid;
        assert!(!sim.eval_policy_want_skill("Sup", "S", 1));

        // When SP is near cap (>= max_sp - 1), spend SP with Skill even if buff is active.
        sim.world.sp.current_sp = 4;
        assert!(sim.eval_policy_want_skill("Sup", "S", 1));

        // When remaining buff duration drops to <= 1.0 turn, Skill to refresh even at low SP.
        sim.world.sp.current_sp = 2;
        if let Some(m) = sim.world.modifier_engine.by_uid.get_mut(&uid) {
            m.life_time = Some(1.0);
        }
        assert!(sim.eval_policy_want_skill("Sup", "S", 1));
    }

    #[test]
    fn test_replace_with_dummy_enemies_infinite_hp_never_acts() {
        for count in [1usize, 3, 5] {
            let mut sim = sample_battle();
            sim.replace_with_dummy_enemies(
                count,
                95,
                0.0,
                100.0,
                &["Fire".to_string(), "Ice".to_string()],
                true,
            );
            let enemies: Vec<&Entity> = sim.world.entities.iter().filter(|e| e.is_enemy).collect();
            assert_eq!(enemies.len(), count);
            for e in &enemies {
                assert!(e.is_infinite_hp);
                assert!(!e.is_dummy);
                assert!(e.base_max_hp.is_finite());
                assert_eq!(e.base_speed, 0.0);
                assert!(e.distance_remaining.is_infinite());
                assert_eq!(e.level, 95);
                assert!(e.is_broken);
                assert_eq!(e.current_toughness, 0.0);
                assert_eq!(e.toughness_dmg_reduction, 0.0);
                assert_eq!(e.hp_lock_ratio, 0.0);
            }
            // Verify DirtyHPDamage SetHP & recompute_dirty_hp_ratio leave dummy HP untouched.
            let dummy_name = enemies[0].name.clone();
            let set_hp_task: serde_json::Value = serde_json::json!({
                "$type": "RPG.GameCore.SetHP",
                "TargetType": {"Alias": "ParamEntity"},
                "ModifyRatio": {"FixedValue": {"Value": 0.5}},
                "ChangeReason": "DirtyHPDamage"
            });
            let mut ctx = crate::vm::target_alias::ExecutionContext::new("__LEVEL__", "");
            ctx.param_entity_id = Some(dummy_name.clone());
            sim.world
                .execute_task(&set_hp_task, &mut ctx)
                .unwrap();
            sim.world.recompute_dirty_hp_ratio(&dummy_name).unwrap();
            let d = sim.world.get_entity(&dummy_name).unwrap();
            assert_eq!(d.hp_lock_ratio, 0.0, "dummy must ignore DirtyHPRatio");
            assert_eq!(d.current_hp, 1_000_000_000.0, "dummy HP must remain intact");
            sim.start_battle(false).unwrap();
            let sum = sim.run_until_av(300.0, 200).unwrap();
            assert!(!sum.victory, "infinite HP dummies must not die");
            assert!(!sum.defeat, "non-attacking dummies must not kill team");
            let enemy_turns = sim
                .turn_log
                .iter()
                .filter(|t| t.actor_name.starts_with("木桩"))
                .count();
            assert_eq!(enemy_turns, 0, "dummies must never take turns");
        }
    }

    #[test]
    fn test_skill_type_disable_blocks_skill_in_continuous_hold() {
        let mut sim = sample_battle();
        let actor = sim
            .world
            .entities
            .iter()
            .find(|e| !e.is_enemy && !e.is_countdown && !e.is_battle_event)
            .unwrap()
            .name
            .clone();
        assert!(!sim.has_disabled_skill_type(&actor, "Skill"));
        let task: serde_json::Value = serde_json::json!({
            "$type": "RPG.GameCore.AttachSkillTypeDisable",
            "TargetType": {"Alias": "ParamEntity"},
            "Types": ["Skill"]
        });
        let mut ctx = crate::vm::target_alias::ExecutionContext::new("__LEVEL__", "");
        ctx.param_entity_id = Some(actor.clone());
        sim.world.execute_task(&task, &mut ctx).unwrap();
        assert!(sim.has_disabled_skill_type(&actor, "Skill"));
        // Verify free-run Skill guard rejects when "Skill" is disabled even without "DisableBPSkill" flag.
        assert!(!sim
            .world
            .modifier_engine
            .has_behavior_flag(&actor, "DisableBPSkill", None));
        let skill_disabled = sim.has_disabled_skill_type(&actor, "Skill")
            || sim.has_disabled_skill_type(&actor, "BPSkill")
            || sim.has_disabled_skill_type(&actor, "ControlSkill02")
            || sim
                .world
                .modifier_engine
                .has_behavior_flag(&actor, "DisableBPSkill", None);
        assert!(skill_disabled);
    }

    #[test]
    fn test_score_only_parity_from_start_and_mid_battle_and_shared_skill_sets() {
        let base = sample_battle();
        let cloned = base.clone();
        assert!(std::sync::Arc::ptr_eq(&base.skill_sets.0, &cloned.skill_sets.0));

        // Full-log reference run across wave transition (Wave 1 enemy deals damage then despawns)
        let mut full = sample_battle();
        let sum_full = full.run_until_av(250.0, 50).unwrap();
        let mut non_player: FxHashSet<&str> = FxHashSet::default();
        for e in &full.world.entities {
            if e.is_enemy || e.is_countdown {
                non_player.insert(e.name.as_str());
            }
        }
        for name in &full.world.removed_non_player_names {
            non_player.insert(name.as_str());
        }
        let mut ref_pdmg = 0.0_f64;
        let mut ref_phits = 0usize;
        let mut ref_by_actor: FxHashMap<String, f64> = FxHashMap::default();
        for r in &full.world.damage_log {
            if non_player.contains(r.attacker_id.as_str()) {
                continue;
            }
            ref_pdmg += r.breakdown.final_damage;
            ref_phits += 1;
            *ref_by_actor.entry(r.attacker_id.clone()).or_insert(0.0) += r.breakdown.final_damage;
        }
        let ref_ults = full.turn_log.iter().filter(|t| t.action_kind == "Ultimate").count();
        let mut ref_wave_avs: Vec<f64> = Vec::new();
        let mut prev_w: Option<i32> = None;
        let mut prev_av = 0.0_f64;
        for ev in &full.turn_log {
            if let Some(pw) = prev_w {
                if ev.wave > pw {
                    ref_wave_avs.push(prev_av);
                }
            }
            prev_w = Some(ev.wave);
            prev_av = ev.av;
        }

        // score_only from t=0
        let mut fast = sample_battle();
        fast.enable_score_only();
        let sum_fast = fast.run_until_av(250.0, 50).unwrap();
        assert_eq!(sum_fast.total_turns, sum_full.total_turns);
        assert_eq!(sum_fast.total_hits, sum_full.total_hits);
        assert_eq!(sum_fast.final_wave, sum_full.final_wave);
        assert!((sum_fast.final_av - sum_full.final_av).abs() < 1e-9);
        assert!((sum_fast.total_damage - sum_full.total_damage).abs() < 1e-6);
        assert!(fast.world.damage_log.is_empty());
        assert!(fast.turn_log.is_empty());
        assert!((fast.world.score_player_damage - ref_pdmg).abs() < 1e-6);
        assert_eq!(fast.world.score_player_hits, ref_phits);
        assert_eq!(fast.world.score_ult_count, ref_ults);
        assert_eq!(fast.world.score_wave_clear_avs, ref_wave_avs);
        assert_eq!(fast.world.score_by_actor_damage.len(), ref_by_actor.len());
        for (k, v) in &ref_by_actor {
            assert!((fast.world.score_by_actor_damage[k] - v).abs() < 1e-6);
        }

        // score_only enabled mid-battle
        let mut mid = sample_battle();
        mid.run_until_av(80.0, 50).unwrap();
        assert!(!mid.world.damage_log.is_empty());
        mid.enable_score_only();
        let sum_mid = mid.run_until_av(250.0, 50).unwrap();
        assert_eq!(sum_mid.total_hits, sum_full.total_hits);
        assert!((sum_mid.total_damage - sum_full.total_damage).abs() < 1e-6);
        assert!((mid.world.score_player_damage - ref_pdmg).abs() < 1e-6);
        assert_eq!(mid.world.score_player_hits, ref_phits);
        assert_eq!(mid.world.score_ult_count, ref_ults);
        assert_eq!(mid.world.score_wave_clear_avs, ref_wave_avs);
    }

    #[test]
    fn test_replay_pre_turn_end_preserves_mid_turn_action_delay() {
        let mut sim = sample_battle();
        sim.replay_plan = Some(crate::replay::ReplayPlan::default());
        sim.world.current_turn_entity = Some("DPS".to_string());
        sim.world.get_entity_mut("DPS").unwrap().distance_remaining = 8000.0;
        sim.world.pending_turn_reset_distance = None;
        sim.replay_on_pre_turn_end("DPS").unwrap();
        assert_eq!(sim.world.pending_turn_reset_distance, Some(8000.0));
    }

    #[test]
    fn test_on_insert_ability_finish_and_hold_release_after_skill() {
        let mut sim = sample_battle();
        let ab_json = r#"{
            "OnStart": [],
            "Modifiers": {
                "M_EvtWatch": {
                    "_CallbackList": [
                        {
                            "Event": "OnInsertAbilityFinish",
                            "CallbackConfig": [{
                                "$type": "RPG.GameCore.SetDynamicValue",
                                "TargetType": {"Alias": "ModifierOwnerEntity"},
                                "DynamicKey": {"Value": "SawInsertFin"},
                                "Value": {"FixedValue": {"Value": 1.0}}
                            }]
                        },
                        {
                            "Event": "OnListenAfterSkillUse",
                            "CallbackConfig": [{
                                "$type": "RPG.GameCore.SetDynamicValueByAddValue",
                                "TargetType": {"Alias": "ModifierOwnerEntity"},
                                "Key": {"Value": "AfterSkillCnt"},
                                "AddValue": {"FixedValue": {"Value": 1.0}}
                            }]
                        }
                    ]
                }
            }
        }"#;
        sim.world
            .bundle_mut()
            .load_ability_json("Test_NoopInsert", ab_json)
            .unwrap();
        sim.world
            .grant_modifier_simple("DPS", "DPS", "M_EvtWatch")
            .unwrap();

        // 1) OnInsertAbilityFinish fires when an inserted ability completes
        sim.world
            .enqueue_insert_ability(crate::vm::world::PendingInsertAbility {
                actor_id: "DPS".to_string(),
                ability_name: "Test_NoopInsert".to_string(),
                target_ids: vec!["Wave1_Mob".to_string()],
                priority_key: "MonsterInsertAttackSelf".to_string(),
                skill_type: "FollowUp".to_string(),
                attack_type: "Pursued".to_string(),
                dynamic_values: FxHashMap::default(),
                custom_strings: FxHashMap::default(),
                abort_behavior_flags: Vec::new(),
                active_predicate: None,
                pred_ctx: None,
                allow_limbo: false,
            });
        sim.drain_scheduler().unwrap();
        assert_eq!(
            sim.world
                .entity_dynamics
                .get_str("DPS", crate::expr::dotnet_hash("SawInsertFin")),
            Some(1.0)
        );

        // 2) During continuous_action_hold, execute_skill_frame suppresses OnListenAfterSkillUse
        sim.world.scheduler.acquire_continuous_action_hold();
        sim.execute_skill_frame(
            "DPS",
            "Test_NoopInsert",
            "Skill02",
            vec!["Wave1_Mob".to_string()],
            "BPSkill",
            "BPSkill",
            false,
        )
        .unwrap();
        assert_eq!(
            sim.world
                .entity_dynamics
                .get_str("DPS", crate::expr::dotnet_hash("AfterSkillCnt")),
            None
        );
        while sim.world.scheduler.continuous_action_hold() {
            sim.world.scheduler.release_continuous_action_hold();
        }
        sim.execute_skill_frame(
            "DPS",
            "Test_NoopInsert",
            "Skill01",
            vec!["Wave1_Mob".to_string()],
            "Normal",
            "Normal",
            false,
        )
        .unwrap();
        assert_eq!(
            sim.world
                .entity_dynamics
                .get_str("DPS", crate::expr::dotnet_hash("AfterSkillCnt")),
            Some(1.0)
        );
    }
}
