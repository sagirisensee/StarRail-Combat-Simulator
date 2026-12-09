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
use crate::priority_table::{ActionKind, ActionScheduleCategory, FollowUpPhase};
use crate::scheduler::{
    PopResult, ScheduledActionIntent, SchedulerEntityInfo, SchedulerWorld,
    MAX_SCHEDULED_ACTIONS_PER_DRAIN,
};
use crate::status::StatType;
use crate::vm::executor::BattleWorld;
use crate::vm::target_alias::ExecutionContext;
use rustc_hash::{FxHashMap, FxHashSet};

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
    },
}

struct SimSchedulerWorld {
    entities: Vec<SchedulerEntityInfo>,
    wave_ready: bool,
}

impl SchedulerWorld for SimSchedulerWorld {
    fn entities(&self) -> &[SchedulerEntityInfo] {
        &self.entities
    }

    fn is_next_wave_ready_for_transition(&self) -> bool {
        self.wave_ready
    }
}

/// Complete pure-Rust battle simulator with 1-to-1 parity to `simulator/core.py::TurnSimulator`.
#[derive(Debug, Clone)]
pub struct TurnSimulator {
    pub world: BattleWorld,
    pub auto_ult: bool,
    pub battle_started: bool,

    ready_queue: Vec<String>,
    natural_due_names: FxHashSet<String>,
    av_tie_epoch: FxHashMap<String, u64>,
    spawn_seq: FxHashMap<String, usize>,
    next_spawn_seq: usize,

    pub action_seq: u64,
    av_batch_seq: u64,
    turn_began_broken: bool,

    pub skill_sets: FxHashMap<String, ActorSkillSet>,
    enemy_turn_cursor: FxHashMap<String, usize>,
    pending_waves: Vec<WaveSpec>,

    next_payload_id: u64,
    scheduled_payloads: FxHashMap<u64, ScheduledPayload>,
    pending_ult_actors: FxHashSet<String>,

    pub turn_log: Vec<TurnEventRecord>,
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
            ready_queue: Vec::new(),
            natural_due_names: FxHashSet::default(),
            av_tie_epoch: FxHashMap::default(),
            spawn_seq: FxHashMap::default(),
            next_spawn_seq: 0,
            action_seq: 0,
            av_batch_seq: 0,
            turn_began_broken: false,
            skill_sets: FxHashMap::default(),
            enemy_turn_cursor: FxHashMap::default(),
            pending_waves: Vec::new(),
            next_payload_id: 1,
            scheduled_payloads: FxHashMap::default(),
            pending_ult_actors: FxHashSet::default(),
            turn_log: Vec::new(),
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

    pub fn add_wave(&mut self, wave: WaveSpec) {
        self.pending_waves.push(wave);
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

    /// Exact parity with `simulator/core.py::TurnSimulator::notify_entity_ready`.
    pub fn notify_entity_ready(&mut self, entity_name: &str, allow_jump_natural: bool) {
        let alive = self
            .world
            .get_entity(entity_name)
            .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
        if !alive || self.ready_queue.iter().any(|n| n == entity_name) {
            return;
        }
        self.natural_due_names.remove(entity_name);
        if allow_jump_natural {
            self.ready_queue.insert(0, entity_name.to_string());
            return;
        }
        let mut insert_idx = 0;
        while insert_idx < self.ready_queue.len()
            && self.natural_due_names.contains(&self.ready_queue[insert_idx])
        {
            insert_idx += 1;
        }
        self.ready_queue.insert(insert_idx, entity_name.to_string());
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

    fn scan_due_turns(&mut self, alive: &[String]) {
        let cur_name = self.world.current_turn_entity.clone();
        let mut due: Vec<(String, f64, f64, u64, usize)> = Vec::new();
        for name in alive {
            if cur_name.as_deref() == Some(name.as_str()) {
                continue;
            }
            if self.ready_queue.iter().any(|n| n == name) {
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
            self.natural_due_names.insert(name.clone());
            self.ready_queue.push(name);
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
                e.distance_remaining = (e.distance_remaining - spd * delta_av).max(0.0);
            }
        }
        self.world.current_av += delta_av;
    }

    pub fn peek_landing_av(&mut self) -> f64 {
        if self.world.current_turn_entity.is_some() {
            return self.world.current_av;
        }
        let alive = self.alive_names();
        if alive.is_empty() {
            return self.world.current_av;
        }
        let alive_set: FxHashSet<String> = alive.iter().cloned().collect();
        self.ready_queue.retain(|n| alive_set.contains(n));
        self.natural_due_names.retain(|n| alive_set.contains(n));
        if self.ready_queue.is_empty() {
            self.scan_due_turns(&alive);
        }
        if !self.ready_queue.is_empty() {
            return self.world.current_av;
        }
        let mut min_av = f64::INFINITY;
        for name in &alive {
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
        let alive_set: FxHashSet<String> = alive.iter().cloned().collect();
        self.ready_queue.retain(|n| alive_set.contains(n));
        self.natural_due_names.retain(|n| alive_set.contains(n));
        if self.ready_queue.is_empty() {
            self.scan_due_turns(&alive);
        }
        if let Some(first) = self.ready_queue.first() {
            return Some(first.clone());
        }
        let mut best: Option<(String, f64, f64, u64, usize)> = None;
        for name in &alive {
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
        let alive_set: FxHashSet<String> = alive.iter().cloned().collect();
        self.ready_queue.retain(|n| alive_set.contains(n));
        self.natural_due_names.retain(|n| alive_set.contains(n));

        self.scan_due_turns(&alive);

        if self.ready_queue.is_empty() {
            let mut min_av = f64::INFINITY;
            for name in &alive {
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

        if self.ready_queue.is_empty() {
            return Ok(None);
        }

        let actor_name = self.ready_queue.remove(0);
        self.natural_due_names.remove(&actor_name);

        self.world.current_turn_entity = Some(actor_name.clone());
        self.world.current_turn_id += 1;

        // TurnBegin lifecycle: StatusManager tick -> OnPhase1 -> OnTurnBegin -> enemy break recovery
        self.world.status_mgr.tick_on_turn_begin(&actor_name);
        let is_broken_start = self
            .world
            .get_entity(&actor_name)
            .is_some_and(|e| e.is_broken);
        self.turn_began_broken = is_broken_start;

        let mut tb_ctx = ExecutionContext::new(actor_name.clone(), "");
        tb_ctx.param_entity_id = Some(actor_name.clone());
        self.world
            .dispatch_event("OnPhase1", Some(&actor_name), &mut tb_ctx)?;
        self.world.in_turn_phase1_end = true;
        self.world
            .dispatch_event("OnTurnBegin", Some(&actor_name), &mut tb_ctx)?;
        self.world.in_turn_phase1_end = false;

        // Enemy toughness recovery on turn begin (after OnPhase1 DoT tick)
        let should_recover = self
            .world
            .get_entity(&actor_name)
            .is_some_and(|e| e.is_enemy && e.is_broken);
        if should_recover {
            if let Some(e) = self.world.get_entity_mut(&actor_name) {
                e.is_broken = false;
                e.current_toughness = e.max_toughness;
            }
            self.turn_began_broken = false;
            let mut br_ctx = ExecutionContext::new(actor_name.clone(), "");
            br_ctx.param_entity_id = Some(actor_name.clone());
            self.world
                .dispatch_event("OnEndBreak", Some(&actor_name), &mut br_ctx)?;
            self.world
                .dispatch_event("OnListenEndBreak", None, &mut br_ctx)?;
        }

        self.world.sync_views();
        Ok(Some(actor_name))
    }

    fn default_targets_for(&self, actor_name: &str, actor_is_enemy: bool) -> Vec<String> {
        let mut out = Vec::new();
        for e in &self.world.entities {
            if e.is_countdown || e.is_battle_event || e.is_unselectable {
                continue;
            }
            if !(e.current_hp > 0.0 || e.is_infinite_hp) {
                continue;
            }
            if e.is_enemy != actor_is_enemy {
                out.push(e.name.clone());
            }
        }
        if out.is_empty() {
            out.push(actor_name.to_string());
        }
        out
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
        let wave_ready = !self.has_living_side(true) && !self.pending_waves.is_empty();
        SimSchedulerWorld {
            entities,
            wave_ready,
        }
    }

    pub fn can_cast_ultimate(&self, actor_name: &str) -> bool {
        let has_ult = self
            .skill_sets
            .get(actor_name)
            .is_some_and(|s| !s.ult_ability.is_empty());
        if !has_ult {
            return false;
        }
        self.world.get_entity(actor_name).is_some_and(|e| {
            !e.is_enemy
                && (e.current_hp > 0.0 || e.is_infinite_hp)
                && e.max_energy > 0.0
                && e.energy >= e.max_energy - 1e-6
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
        let pid = self.next_payload_id;
        self.next_payload_id += 1;
        self.scheduled_payloads.insert(
            pid,
            ScheduledPayload::Ability {
                actor_name: actor_name.to_string(),
                ability_name: ability_name.to_string(),
                target_ids,
                skill_type: "FollowUp".to_string(),
                attack_type: "Insert".to_string(),
                dynamic_values: FxHashMap::default(),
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

    /// Flush any `TurnInsertAbility` / `TurnInsertAction` emitted by `BattleWorld` into `ActionScheduler`.
    pub fn flush_pending_inserts(&mut self) {
        if self.world.pending_inserts.is_empty() {
            return;
        }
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
            self.scheduled_payloads.insert(
                pid,
                ScheduledPayload::Ability {
                    actor_name: ins.actor_id.clone(),
                    ability_name: ins.ability_name.clone(),
                    target_ids: targets,
                    skill_type: "FollowUp".to_string(),
                    attack_type: "Insert".to_string(),
                    dynamic_values: ins.dynamic_values,
                },
            );
            let sw = self.build_scheduler_world();
            self.world.scheduler.enqueue(
                &sw,
                ScheduledActionIntent {
                    payload_id: pid,
                    actor_id: ins.actor_id.clone(),
                    name: format!("{}:{}", ins.actor_id, ins.ability_name),
                    category: ActionScheduleCategory::FollowUp,
                    phase: FollowUpPhase::Normal,
                    action_kind: ActionKind::FollowUp,
                    skill_id: 0,
                    enqueue_seq: 0,
                    publish_execute_event: false,
                    preempt_follow_up: false,
                    immediate_priority: 10,
                    priority_key: Some(ins.priority_key),
                    allow_limbo: false,
                    abort_on_wave_clear: false,
                    has_dead_abort: false,
                },
            );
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
                        } => {
                            self.action_seq += 1;
                            self.av_batch_seq += 1;
                            let dmg_before = self.world.damage_log.len();
                            let mut ctx =
                                ExecutionContext::new(actor_name.clone(), ability_name.clone());
                            ctx.skill_target_ids = target_ids.clone();
                            ctx.ability_target_ids = target_ids;
                            ctx.current_skill_type = skill_type.clone();
                            ctx.current_attack_type = attack_type;
                            ctx.local_dynamics = dynamic_values;
                            self.world.execute_ability(&ability_name, ctx, "OnStart")?;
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
                    }
                }
                PopResult::Blocked | PopResult::Empty => break,
            }
        }
        Ok(executed)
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
            .map(|s| s.ult_ability.clone())
            .unwrap_or_default();
        if ult_ab.is_empty() {
            return Ok(false);
        }
        if let Some(e) = self.world.get_entity_mut(actor_name) {
            e.energy = 0.0;
        }
        self.action_seq += 1;
        self.av_batch_seq += 1;
        let targets = target_ids.unwrap_or_else(|| self.default_targets_for(actor_name, false));
        let dmg_before = self.world.damage_log.len();
        let mut ctx = ExecutionContext::new(actor_name.to_string(), ult_ab.clone());
        ctx.skill_target_ids = targets.clone();
        ctx.ability_target_ids = targets;
        ctx.current_skill_type = "Ultra".to_string();
        ctx.current_attack_type = "Ultra".to_string();
        self.world.execute_ability(&ult_ab, ctx, "OnStart")?;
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

    /// Execute the current turn's primary action, drain extra actions/ultimates, end turn, and check waves.
    pub fn execute_current_turn(
        &mut self,
        action_override: Option<ActionKind>,
        target_ids: Option<Vec<String>>,
    ) -> Result<Option<String>, String> {
        let actor_name = match self.world.current_turn_entity.clone() {
            Some(name) => name,
            None => match self.advance_to_next_turn()? {
                Some(name) => name,
                None => return Ok(None),
            },
        };

        let (is_enemy, is_dead, policy, policy_idx) = match self.world.get_entity(&actor_name) {
            Some(e) => (
                e.is_enemy,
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
        if !is_dead && !disabled && !no_living_enemies_for_ally {
            self.action_seq += 1;
            self.av_batch_seq += 1;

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
                    Some(ActionKind::Basic) => false,
                    _ => intent_char == 'E' || intent_char == 'e',
                };
                let ss = self
                    .skill_sets
                    .get(&actor_name)
                    .cloned()
                    .unwrap_or_default();
                let cost = (-ss.skill_sp_delta).max(0);
                let use_skill = want_skill
                    && !ss.skill_ability.is_empty()
                    && (cost == 0 || self.world.sp.can_consume(cost));

                if let Some(e) = self.world.get_entity_mut(&actor_name) {
                    e.policy_index += 1;
                }

                if use_skill {
                    if ss.skill_sp_delta < 0 {
                        self.world.sp.consume(
                            -ss.skill_sp_delta,
                            &actor_name,
                            "Skill",
                            self.world.current_av,
                        );
                    } else if ss.skill_sp_delta > 0 {
                        self.world.sp.generate(
                            ss.skill_sp_delta,
                            &actor_name,
                            "Skill",
                            self.world.current_av,
                        );
                    }
                    ("Skill".to_string(), ss.skill_ability, "Skill".to_string())
                } else {
                    if ss.basic_sp_delta > 0 {
                        self.world.sp.generate(
                            ss.basic_sp_delta,
                            &actor_name,
                            "Basic",
                            self.world.current_av,
                        );
                    } else if ss.basic_sp_delta < 0 {
                        self.world.sp.consume(
                            -ss.basic_sp_delta,
                            &actor_name,
                            "Basic",
                            self.world.current_av,
                        );
                    }
                    ("Basic".to_string(), ss.basic_ability, "Normal".to_string())
                }
            };

            let targets =
                target_ids.unwrap_or_else(|| self.default_targets_for(&actor_name, is_enemy));
            let dmg_before = self.world.damage_log.len();
            if !ability_name.is_empty() {
                let mut ctx = ExecutionContext::new(actor_name.clone(), ability_name.clone());
                ctx.skill_target_ids = targets.clone();
                ctx.ability_target_ids = targets;
                ctx.current_skill_type = skill_type_str.clone();
                ctx.current_attack_type = skill_type_str;
                self.world.execute_ability(&ability_name, ctx, "OnStart")?;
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

        // Enqueue auto-ultimates & drain scheduler
        if self.auto_ult {
            self.enqueue_ready_ultimates();
        }
        self.drain_scheduler()?;

        // Natural turn end
        if !self.world.scheduler.continuous_action_hold() {
            self.end_current_turn(&actor_name)?;
        }

        // Wave transition if all enemies defeated and next wave pending
        if !self.has_living_side(true) && !self.pending_waves.is_empty() {
            self.transition_to_next_wave()?;
        }

        Ok(Some(actor_name))
    }

    fn end_current_turn(&mut self, actor_name: &str) -> Result<(), String> {
        self.world.status_mgr.tick_on_turn_end(actor_name);
        self.world.modifier_engine.tick_life_step(
            &self.world.bundle,
            "TurnEnd",
            actor_name,
            self.world.current_turn_id,
        );

        let mut te_ctx = ExecutionContext::new(actor_name.to_string(), "");
        te_ctx.param_entity_id = Some(actor_name.to_string());
        self.world
            .dispatch_event("OnTurnEnd", Some(actor_name), &mut te_ctx)?;

        if let Some(e) = self.world.get_entity_mut(actor_name) {
            e.reset_distance(10000.0);
        }
        if self
            .world
            .get_entity(actor_name)
            .is_some_and(|e| e.distance_remaining <= 0.0)
        {
            self.notify_entity_ready(actor_name, false);
        }

        self.world.current_turn_entity = None;
        self.turn_began_broken = false;
        self.world.sync_views();
        Ok(())
    }

    fn transition_to_next_wave(&mut self) -> Result<(), String> {
        let next_wave = self.pending_waves.remove(0);
        self.world.current_wave = next_wave.wave_index;

        // Clear dead enemies from previous wave & reset all living entities to full 10000 runway
        self.world
            .entities
            .retain(|e| !e.is_enemy || e.current_hp > 0.0 || e.is_infinite_hp);
        for e in &mut self.world.entities {
            e.distance_remaining = 10000.0;
        }
        self.ready_queue.clear();
        self.natural_due_names.clear();

        // Spawn next wave enemies
        for (enemy, skills) in next_wave.enemies {
            self.add_entity(enemy, skills);
        }

        let mut w_ctx = ExecutionContext::new("__LEVEL__", "");
        self.world
            .dispatch_event("OnWaveStart", None, &mut w_ctx)?;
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
        if self.world.current_turn_entity.is_none() {
            if self.advance_to_next_turn()?.is_none() {
                return Ok(None);
            }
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
