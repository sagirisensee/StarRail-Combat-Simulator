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
use crate::vm::executor::{BattleWorld, PendingElationUnit, PendingInsertAction};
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

    av_tie_epoch: FxHashMap<String, u64>,
    spawn_seq: FxHashMap<String, usize>,
    next_spawn_seq: usize,

    pub action_seq: u64,
    av_batch_seq: u64,
    turn_began_broken: bool,

    pub skill_sets: FxHashMap<String, ActorSkillSet>,
    enemy_turn_cursor: FxHashMap<String, usize>,
    pub enemy_ai_states: FxHashMap<String, EnemyAIState>,
    pending_waves: Vec<WaveSpec>,

    next_payload_id: u64,
    scheduled_payloads: FxHashMap<u64, ScheduledPayload>,
    pending_ult_actors: FxHashSet<String>,
    elation_time_be_id: String,
    elation_time_p_strs: Vec<String>,
    elation_time_remaining: usize,
    elation_time_wait_end_fired: bool,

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
            av_tie_epoch: FxHashMap::default(),
            spawn_seq: FxHashMap::default(),
            next_spawn_seq: 0,
            action_seq: 0,
            av_batch_seq: 0,
            turn_began_broken: false,
            skill_sets: FxHashMap::default(),
            enemy_turn_cursor: FxHashMap::default(),
            enemy_ai_states: FxHashMap::default(),
            pending_waves: Vec::new(),
            next_payload_id: 1,
            scheduled_payloads: FxHashMap::default(),
            pending_ult_actors: FxHashSet::default(),
            elation_time_be_id: String::new(),
            elation_time_p_strs: Vec::new(),
            elation_time_remaining: 0,
            elation_time_wait_end_fired: false,
            turn_log: Vec::new(),
        }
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
        for (sk_key, sk_meta) in &state.spec.skills_by_key {
            self.world.skill_meta_for_cooldown.insert(
                (entity_name.to_string(), sk_key.clone()),
                (sk_meta.skill_id, tpl_id),
            );
        }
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

        self.world.sync_views();
        Ok(Some(actor_name))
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
            .and_then(|s| s.skill_target_infos.get(sk_key));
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
            "AllEnemy" if !actor_is_enemy => self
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
                .map(|e| e.name.clone())
                .collect(),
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
                            ctx.custom_strings = custom_strings;
                            self.world.execute_ability(&ability_name, ctx, "OnStart")?;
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
                            let exec_res: Result<(), String> = if action.action_kind == ActionKind::Ultimate {
                                let tgts = if action.target_ids.is_empty() {
                                    None
                                } else {
                                    Some(action.target_ids.clone())
                                };
                                self.execute_ultimate_now(&action.actor_id, tgts).map(|ok| {
                                    if ok {
                                        executed += 1;
                                    }
                                })
                            } else {
                                self.action_seq += 1;
                                self.av_batch_seq += 1;
                                let ss = self
                                    .skill_sets
                                    .get(&action.actor_id)
                                    .cloned()
                                    .unwrap_or_default();
                                let use_skill = action.action_kind == ActionKind::Skill;
                                let (action_kind_str, ability_name, skill_type_str, cur_sk_key) = if use_skill {
                                    let mapped = self
                                        .world
                                        .control_skill_mapping
                                        .get(&(action.actor_id.clone(), "ControlSkill02".to_string()))
                                        .cloned();
                                    let ab = mapped
                                        .as_deref()
                                        .and_then(|k| ss.skill_abilities_by_key.get(k))
                                        .filter(|a| !a.is_empty())
                                        .cloned()
                                        .unwrap_or_else(|| ss.skill_ability.clone());
                                    let sk_key = mapped.unwrap_or_else(|| "Skill02".to_string());
                                    let eff_sp = self.resolve_sp_delta(&action.actor_id, &sk_key, ss.skill_sp_delta);
                                    if eff_sp < 0 {
                                        if self.world.sp.consume(-eff_sp, &action.actor_id, "Skill", self.world.current_av) {
                                            let _ = self.world.dispatch_listen_bp_change(&action.actor_id, eff_sp);
                                        }
                                    } else if eff_sp > 0 {
                                        let gained = self.world.sp.generate(eff_sp, &action.actor_id, "Skill", self.world.current_av);
                                        let _ = self.world.dispatch_listen_bp_change(&action.actor_id, gained);
                                    }
                                    self.consume_non_persistent_skill_overrides(&action.actor_id, &sk_key);
                                    ("Skill".to_string(), ab, "BPSkill".to_string(), sk_key)
                                } else {
                                    let mapped = self
                                        .world
                                        .control_skill_mapping
                                        .get(&(action.actor_id.clone(), "ControlSkill01".to_string()))
                                        .or_else(|| self.world.turn_control_skill_snapshot.get(&action.actor_id))
                                        .cloned();
                                    let ab = mapped
                                        .as_deref()
                                        .and_then(|k| ss.skill_abilities_by_key.get(k))
                                        .filter(|a| !a.is_empty())
                                        .cloned()
                                        .unwrap_or_else(|| ss.basic_ability.clone());
                                    let sk_key = mapped.unwrap_or_else(|| "Skill01".to_string());
                                    let eff_sp = self.resolve_sp_delta(&action.actor_id, &sk_key, ss.basic_sp_delta);
                                    if eff_sp > 0 {
                                        let gained = self.world.sp.generate(eff_sp, &action.actor_id, "Basic", self.world.current_av);
                                        let _ = self.world.dispatch_listen_bp_change(&action.actor_id, gained);
                                    } else if eff_sp < 0 {
                                        if self.world.sp.consume(-eff_sp, &action.actor_id, "Basic", self.world.current_av) {
                                            let _ = self.world.dispatch_listen_bp_change(&action.actor_id, eff_sp);
                                        }
                                    }
                                    self.consume_non_persistent_skill_overrides(&action.actor_id, &sk_key);
                                    ("Basic".to_string(), ab, "Normal".to_string(), sk_key)
                                };
                                let targets = if !action.target_ids.is_empty() {
                                    action.target_ids.clone()
                                } else {
                                    self.resolve_skill_targets(&action.actor_id, &cur_sk_key, &ability_name, is_enemy, false)
                                };
                                let dmg_before = self.world.damage_log.len();
                                let r = self.execute_skill_frame(
                                    &action.actor_id,
                                    &ability_name,
                                    &cur_sk_key,
                                    targets,
                                    &skill_type_str,
                                    &skill_type_str,
                                    false,
                                );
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
                                    actor_name: action.actor_id.clone(),
                                    action_kind: action_kind_str,
                                    ability_name,
                                    sp_after: self.world.sp.current_sp,
                                    damage_dealt: dmg_dealt,
                                });
                                executed += 1;
                                r
                            };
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
                }
                PopResult::Blocked | PopResult::Empty => break,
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
                if let Some(first) = ai_picked_alive.first() {
                    return vec![first.clone()];
                }
                for e in &self.world.entities {
                    if e.is_enemy
                        && !e.is_countdown
                        && (e.current_hp > 0.0 || e.is_infinite_hp)
                        && e.name != actor_name
                    {
                        return vec![e.name.clone()];
                    }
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
                    return vec![ai_picked_alive[0].clone()];
                }
                if let Some(first) = cand_allies.first() {
                    return vec![first.clone()];
                }
                if (sk.has_damage || sk.target_type == "EnemySelect") && !living_allies.is_empty() {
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
            let targets = self.resolve_enemy_skill_targets(actor_name, &sk_meta, &ai_picked);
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
            self.world.current_enemy_sp_hit_base = sk_meta.sp_hit_base;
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
            if self.auto_ult {
                self.enqueue_ready_ultimates();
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
        if let Some(e) = self.world.get_entity_mut(actor_name) {
            e.energy = 0.0;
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

        let (is_enemy, is_memosprite, is_dummy, is_countdown, is_dead, policy, policy_idx) = match self.world.get_entity(&actor_name) {
            Some(e) => (
                e.is_enemy,
                e.is_memosprite,
                e.is_dummy,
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
                let skills_map = self.world.battle_event_skills.get(&actor_name);
                let default_key = self
                    .world
                    .battle_event_default_skill
                    .get(&actor_name)
                    .cloned()
                    .unwrap_or_else(|| "Skill01".to_string());
                let mapped_key = self
                    .world
                    .control_skill_mapping
                    .get(&(actor_name.clone(), "ControlSkill01".to_string()))
                    .or_else(|| {
                        self.world
                            .control_skill_mapping
                            .get(&(actor_name.clone(), "ControlSkill02".to_string()))
                    })
                    .or_else(|| self.world.turn_control_skill_snapshot.get(&actor_name))
                    .cloned()
                    .unwrap_or(default_key);
                let meta_opt = skills_map.and_then(|m| {
                    m.get(&mapped_key).or_else(|| m.values().next()).cloned()
                });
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
                    Some(ActionKind::Basic) => false,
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
                    Some(ActionKind::Basic) => false,
                    _ => intent_char == 'E' || intent_char == 'e',
                };
                let ss = self
                    .skill_sets
                    .get(&actor_name)
                    .cloned()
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
                    && (cost == 0 || self.world.sp.can_consume(cost));

                if let Some(e) = self.world.get_entity_mut(&actor_name) {
                    e.policy_index += 1;
                }

                if use_skill {
                    if eff_skill_sp < 0 {
                        if self.world.sp.consume(
                            -eff_skill_sp,
                            &actor_name,
                            "Skill",
                            self.world.current_av,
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
                        if self.world.sp.consume(
                            -eff_basic_sp,
                            &actor_name,
                            "Basic",
                            self.world.current_av,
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
                let ctrl_type = self
                    .world
                    .pending_use_skill_one_more
                    .get_mut(&actor_name)
                    .map(|q| q.remove(0))
                    .unwrap_or_else(|| "ControlSkill01".to_string());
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
                if sub_ab.is_empty() {
                    continue;
                }
                let sub_targets = self.resolve_skill_targets(
                    &actor_name,
                    &sub_sk_key,
                    &sub_ab,
                    is_enemy,
                    false,
                );
                self.execute_skill_frame(
                    &actor_name,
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
                    .get(&actor_name)
                    .is_some_and(|q| !q.is_empty())
            {
                while self.world.scheduler.continuous_action_hold() {
                    self.world.scheduler.release_continuous_action_hold();
                }
            }
            if self.world.merged_attack_scope_active {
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
        self.world.ready_queue.clear();
        self.world.natural_due_names.clear();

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
