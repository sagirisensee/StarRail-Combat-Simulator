//! Four-tier extra-action / follow-up / extra-turn scheduler (`ActionScheduler`).
//!
//! 1-to-1 semantic parity with `simulator/scheduler.py`:
//! - Tier 0 `immediate_queue`: sorted by `(resolve_priority_rank, enqueue_seq)`
//! - Tier 1 `followup_queue`: `FAST(10) -> NORMAL(20, circular-left-shift) -> SLOW(30) -> COUNTER(40)`
//! - Tier 2 `reserved_queue`: `ULTIMATE(1) -> AUTO_SKILL(2) -> ELATION_SKILL(3) -> RESERVED_EXTRA_TURN(4)`
//! - Tier 3 `voyage_queue`: `(party_slot, enqueue_seq)`
//! - Enforces all 3 stage fences:
//!   1. Deathrattle fence (`MonsterSummon` cannot preempt pending deathrattle/limbo)
//!   2. Empty-field monster-insert fence (monster inserts `rank <= 247` preempt ally FUA when no living enemy exists)
//!   3. Wave-clear transition fence (`abort_on_wave_clear` pops to trigger `OnInsertAbort`; cross-wave intents block)

use crate::priority_table::{
    is_deathrattle_priority_key, is_elation_skill_priority_key, is_summon_priority_key,
    resolve_priority_rank, ActionKind, ActionScheduleCategory, FollowUpPhase,
    FOLLOW_UP_PRIORITY_BAND_START, MONSTER_INSERT_ABILITY_MAX_RANK,
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

pub const MAX_SCHEDULED_ACTIONS_PER_DRAIN: usize = 100;

#[inline]
fn reserved_category_order(cat: ActionScheduleCategory) -> Option<u8> {
    match cat {
        ActionScheduleCategory::Ultimate => Some(1),
        ActionScheduleCategory::AutoSkill => Some(2),
        ActionScheduleCategory::ElationSkill => Some(3),
        ActionScheduleCategory::ReservedExtraTurn => Some(4),
        _ => None,
    }
}

/// Snapshot of an entity's scheduling-relevant metadata supplied by the battle world.
#[derive(Debug, Clone)]
pub struct SchedulerEntityInfo {
    pub name: String,
    pub avatar_id: u32,
    pub is_enemy: bool,
    pub is_countdown: bool,
    pub is_battle_event: bool,
    pub is_unselectable: bool,
    pub is_alive: bool,
    pub in_deathrattle_limbo: bool,
    pub pending_deathrattle_actions: i32,
    pub follow_up_phase: Option<FollowUpPhase>,
    pub master_name: Option<String>,
}

impl SchedulerEntityInfo {
    #[inline]
    pub fn is_living_selectable_enemy(&self) -> bool {
        self.is_enemy
            && !self.is_countdown
            && !self.is_battle_event
            && !self.is_unselectable
            && self.is_alive
    }
}

/// Read-only world view queried by `ActionScheduler` for fence & liveness checks.
pub trait SchedulerWorld {
    fn entities(&self) -> &[SchedulerEntityInfo];
    fn pending_deathrattle_together(&self) -> i32 {
        0
    }
    fn is_next_wave_ready_for_transition(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledActionIntent {
    /// Opaque payload handle (callback ID / IR index / Python callback index).
    pub payload_id: u64,
    pub actor_id: String,
    pub name: String,
    pub category: ActionScheduleCategory,
    pub phase: FollowUpPhase,
    pub action_kind: ActionKind,
    pub skill_id: u32,
    pub enqueue_seq: u64,
    pub publish_execute_event: bool,
    pub preempt_follow_up: bool,
    pub immediate_priority: i32,
    pub priority_key: Option<String>,
    pub allow_limbo: bool,
    pub abort_on_wave_clear: bool,
    pub has_dead_abort: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopOutcome {
    Intent(u64), // returns index or we return the full intent below
    Empty,
    Blocked,
}

#[derive(Debug, Clone)]
pub enum PopResult {
    Intent(ScheduledActionIntent),
    Empty,
    Blocked,
}

#[derive(Debug, Default, Clone)]
pub struct ActionScheduler {
    pub staging_intents: Vec<ScheduledActionIntent>,
    pub immediate_queue: VecDeque<ScheduledActionIntent>,
    pub followup_queue: VecDeque<ScheduledActionIntent>,
    pub reserved_queue: VecDeque<ScheduledActionIntent>,
    pub voyage_queue: VecDeque<ScheduledActionIntent>,
    seq_counter: u64,
    pub action_frame_depth: i32,
    pub hold_depth: i32,
    pub priority_overrides: HashMap<String, String>,
}

impl ActionScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn continuous_action_hold(&self) -> bool {
        self.hold_depth > 0
    }

    #[inline]
    pub fn acquire_continuous_action_hold(&mut self) {
        self.hold_depth += 1;
    }

    #[inline]
    pub fn release_continuous_action_hold(&mut self) {
        self.hold_depth = (self.hold_depth - 1).max(0);
    }

    pub fn set_priority_overrides(&mut self, overrides: HashMap<String, String>) {
        self.priority_overrides = overrides;
        self.resort_immediate_queue();
    }

    pub fn reset_priority_overrides(&mut self) {
        self.priority_overrides.clear();
        self.resort_immediate_queue();
    }

    fn resort_immediate_queue(&mut self) {
        if self.immediate_queue.is_empty() {
            return;
        }
        let mut items: Vec<_> = self.immediate_queue.drain(..).collect();
        items.sort_by_key(|it| (self.intent_rank(it), it.enqueue_seq));
        self.immediate_queue.extend(items);
    }

    #[inline]
    pub fn intent_rank(&self, intent: &ScheduledActionIntent) -> i32 {
        resolve_priority_rank(
            intent.priority_key.as_deref(),
            &self.priority_overrides,
            intent.preempt_follow_up,
            intent.immediate_priority,
        )
    }

    #[inline]
    pub fn has_pending(&self) -> bool {
        !self.staging_intents.is_empty()
            || !self.immediate_queue.is_empty()
            || !self.followup_queue.is_empty()
            || !self.reserved_queue.is_empty()
            || !self.voyage_queue.is_empty()
    }

    pub fn has_pending_non_immediate(&self) -> bool {
        !self.staging_intents.is_empty()
            || !self.followup_queue.is_empty()
            || !self.reserved_queue.is_empty()
            || !self.voyage_queue.is_empty()
    }

    #[inline]
    pub fn has_pending_elation_skill(&self) -> bool {
        self.staging_intents
            .iter()
            .chain(self.reserved_queue.iter())
            .any(|it| it.category == ActionScheduleCategory::ElationSkill)
    }

    #[inline]
    pub fn has_pending_ahead_of_staging_ult(&self) -> bool {
        if !self.followup_queue.is_empty()
            || !self.reserved_queue.is_empty()
            || !self.voyage_queue.is_empty()
        {
            return true;
        }
        self.staging_intents.iter().any(|it| {
            !matches!(
                it.category,
                ActionScheduleCategory::ReservedExtraTurn | ActionScheduleCategory::VoyageExtraTurn
            )
        })
    }

    pub fn count_pending_actions(&self, actor_id: &str, name: &str) -> usize {
        self.staging_intents
            .iter()
            .chain(self.immediate_queue.iter())
            .chain(self.followup_queue.iter())
            .chain(self.reserved_queue.iter())
            .chain(self.voyage_queue.iter())
            .filter(|it| it.actor_id == actor_id && it.name == name)
            .count()
    }

    fn find_entity<'a>(world: &'a dyn SchedulerWorld, actor_id: &str) -> Option<(usize, &'a SchedulerEntityInfo)> {
        world.entities().iter().enumerate().find(|(_, e)| {
            e.name == actor_id || (e.avatar_id != 0 && e.avatar_id.to_string() == actor_id)
        })
    }

    fn party_slot(world: &dyn SchedulerWorld, actor_id: &str) -> usize {
        Self::find_entity(world, actor_id).map(|(idx, _)| idx).unwrap_or(999)
    }

    fn is_entity_alive(world: &dyn SchedulerWorld, actor_id: &str) -> bool {
        match Self::find_entity(world, actor_id) {
            None => true,
            Some((_, e)) => e.is_alive || e.in_deathrattle_limbo,
        }
    }

    pub fn has_pending_deathrattle_or_limbo(&self, world: &dyn SchedulerWorld) -> bool {
        for e in world.entities() {
            if e.in_deathrattle_limbo || e.pending_deathrattle_actions > 0 {
                return true;
            }
        }
        if world.pending_deathrattle_together() > 0 {
            return true;
        }
        for it in self
            .staging_intents
            .iter()
            .chain(self.immediate_queue.iter())
            .chain(self.followup_queue.iter())
        {
            if is_deathrattle_priority_key(it.priority_key.as_deref(), Some(&self.priority_overrides))
                && (it.allow_limbo || Self::is_entity_alive(world, &it.actor_id))
            {
                return true;
            }
        }
        false
    }

    pub fn has_pending_dead_insert_abort(&self, world: &dyn SchedulerWorld) -> bool {
        self.staging_intents
            .iter()
            .chain(self.immediate_queue.iter())
            .chain(self.followup_queue.iter())
            .any(|it| {
                !it.allow_limbo
                    && it.has_dead_abort
                    && !Self::is_entity_alive(world, &it.actor_id)
            })
    }

    pub fn has_pending_summon(&self) -> bool {
        self.staging_intents
            .iter()
            .chain(self.immediate_queue.iter())
            .any(|it| is_summon_priority_key(it.priority_key.as_deref(), Some(&self.priority_overrides)))
    }

    pub fn has_pending_elation_insert(&self) -> bool {
        self.staging_intents
            .iter()
            .chain(self.immediate_queue.iter())
            .chain(self.reserved_queue.iter())
            .any(|it| {
                is_elation_skill_priority_key(
                    it.priority_key.as_deref(),
                    Some(&self.priority_overrides),
                )
            })
    }

    pub fn pop_pending_ultimate(&mut self) -> Option<ScheduledActionIntent> {
        if let Some(pos) = self
            .reserved_queue
            .iter()
            .position(|it| it.category == ActionScheduleCategory::Ultimate)
        {
            return self.reserved_queue.remove(pos);
        }
        if let Some(pos) = self
            .staging_intents
            .iter()
            .position(|it| it.category == ActionScheduleCategory::Ultimate)
        {
            return Some(self.staging_intents.remove(pos));
        }
        None
    }

    pub fn peek_next_immediate_payload_id(&self) -> Option<u64> {
        self.immediate_queue.front().map(|it| it.payload_id)
    }

    pub fn all_pending_intents(&self) -> impl Iterator<Item = &ScheduledActionIntent> {
        self.staging_intents
            .iter()
            .chain(self.immediate_queue.iter())
            .chain(self.followup_queue.iter())
            .chain(self.reserved_queue.iter())
            .chain(self.voyage_queue.iter())
    }

    pub fn has_pending_non_limbo_insert(&self, actor_id: &str) -> bool {
        // Only check committed queues (immediate/followup). `staging_intents` holds
        // inserts emitted during the current attack/event (e.g. `OnAfterBeingAttacked`),
        // which must NOT defer kill finalization for the killing attack itself.
        self.immediate_queue
            .iter()
            .chain(self.followup_queue.iter())
            .any(|it| it.actor_id == actor_id && !it.allow_limbo && it.has_dead_abort)
    }

    pub fn abort_pending_actions(&mut self, actor_ids: Option<&[String]>, name: &str) -> usize {
        if name.is_empty() {
            return 0;
        }
        let mut removed = 0usize;
        let matches_target = |it: &ScheduledActionIntent| -> bool {
            it.name == name
                && match actor_ids {
                    None => true,
                    Some(ids) => ids.iter().any(|aid| aid == &it.actor_id),
                }
        };
        let before = self.staging_intents.len();
        self.staging_intents.retain(|it| !matches_target(it));
        removed += before - self.staging_intents.len();

        for q in [
            &mut self.immediate_queue,
            &mut self.followup_queue,
            &mut self.reserved_queue,
            &mut self.voyage_queue,
        ] {
            let b = q.len();
            q.retain(|it| !matches_target(it));
            removed += b - q.len();
        }
        removed
    }

    pub fn enqueue(&mut self, world: &dyn SchedulerWorld, mut intent: ScheduledActionIntent) -> u64 {
        if let Some((_, e)) = Self::find_entity(world, &intent.actor_id) {
            intent.actor_id = e.name.clone();
        }
        self.seq_counter += 1;
        intent.enqueue_seq = self.seq_counter;
        let seq = intent.enqueue_seq;
        self.staging_intents.push(intent);
        seq
    }

    pub fn commit_reserved_wave(&mut self, world: &dyn SchedulerWorld) {
        if self.staging_intents.is_empty() {
            return;
        }
        let mut remaining_followups = Vec::new();
        let mut immediates = Vec::new();
        let mut reserved = Vec::new();
        let mut voyages = Vec::new();

        for intent in self.staging_intents.drain(..) {
            match intent.category {
                ActionScheduleCategory::FollowUp => remaining_followups.push(intent),
                ActionScheduleCategory::ImmediateExtraTurn => immediates.push(intent),
                ActionScheduleCategory::VoyageExtraTurn => voyages.push(intent),
                _ => reserved.push(intent),
            }
        }
        self.staging_intents = remaining_followups;

        if !immediates.is_empty() {
            let mut merged: Vec<_> = self.immediate_queue.drain(..).collect();
            merged.extend(immediates);
            merged.sort_by_key(|it| (self.intent_rank(it), it.enqueue_seq));
            self.immediate_queue.extend(merged);
        }

        if !reserved.is_empty() {
            let mut merged: Vec<_> = self.reserved_queue.drain(..).collect();
            merged.extend(reserved);
            merged.sort_by_key(|it| {
                let cat_rank = reserved_category_order(it.category).unwrap_or(99);
                if matches!(
                    it.category,
                    ActionScheduleCategory::Ultimate | ActionScheduleCategory::ReservedExtraTurn
                ) {
                    (cat_rank, it.enqueue_seq, 0usize)
                } else {
                    (
                        cat_rank,
                        Self::party_slot(world, &it.actor_id) as u64,
                        it.enqueue_seq as usize,
                    )
                }
            });
            self.reserved_queue.extend(merged);
        }

        if !voyages.is_empty() {
            voyages.sort_by_key(|it| (Self::party_slot(world, &it.actor_id), it.enqueue_seq));
            self.voyage_queue.extend(voyages);
        }
    }

    pub fn get_normal_group_shifted_order(
        world: &dyn SchedulerWorld,
        current_wave_normal_actors: &FxHashSet<String>,
    ) -> Vec<String> {
        let mut candidates = Vec::new();
        for e in world.entities() {
            if e.is_enemy || e.is_countdown || !e.is_alive {
                continue;
            }
            if e.follow_up_phase == Some(FollowUpPhase::Normal)
                || (e.follow_up_phase.is_none() && current_wave_normal_actors.contains(&e.name))
            {
                candidates.push(e.name.clone());
            }
        }
        if candidates.len() > 1 {
            candidates.rotate_left(1);
        }
        candidates
    }

    pub fn commit_staging_wave(&mut self, world: &dyn SchedulerWorld) {
        if self.staging_intents.is_empty() {
            return;
        }
        self.commit_reserved_wave(world);
        if self.staging_intents.is_empty() {
            return;
        }

        let mut followups: Vec<_> = self.staging_intents.drain(..).collect();
        let rank_name = |actor_id: &str| -> String {
            if let Some((_, e)) = Self::find_entity(world, actor_id) {
                if e.is_battle_event {
                    if let Some(ref m) = e.master_name {
                        return m.clone();
                    }
                }
            }
            actor_id.to_string()
        };

        let normal_actors: FxHashSet<String> = followups
            .iter()
            .filter(|i| i.phase == FollowUpPhase::Normal)
            .map(|i| rank_name(&i.actor_id))
            .collect();
        let shifted = Self::get_normal_group_shifted_order(world, &normal_actors);
        let normal_rank: FxHashMap<String, usize> = shifted
            .into_iter()
            .enumerate()
            .map(|(idx, n)| (n, idx))
            .collect();

        followups.sort_by_key(|it| {
            let rname = rank_name(&it.actor_id);
            let pos_rank = if it.phase == FollowUpPhase::Normal {
                normal_rank
                    .get(&rname)
                    .copied()
                    .unwrap_or_else(|| Self::party_slot(world, &rname) + 100)
            } else {
                Self::party_slot(world, &rname)
            };
            if let Some(prio) = it
                .priority_key
                .as_deref()
                .and_then(crate::priority_table::insert_ability_priority)
            {
                // Explicit insert priorities rank first. Within the same
                // priority, normal actors follow their enqueue order; special
                // non-normal actors (e.g. level battle events) keep their
                // positional rank after them.
                let tie_rank = if it.phase == FollowUpPhase::Normal
                    && normal_rank.contains_key(&rname)
                {
                    0usize
                } else {
                    pos_rank
                };
                (it.phase as u8, prio, tie_rank, it.enqueue_seq)
            } else {
                (it.phase as u8, i32::MAX, pos_rank, it.enqueue_seq)
            }
        });
        self.followup_queue.extend(followups);
    }

    fn discard_dead_heads(&mut self, world: &dyn SchedulerWorld) {
        for q in [
            &mut self.immediate_queue,
            &mut self.followup_queue,
            &mut self.reserved_queue,
            &mut self.voyage_queue,
        ] {
            while let Some(head) = q.front() {
                if head.allow_limbo || head.has_dead_abort || Self::is_entity_alive(world, &head.actor_id) {
                    break;
                }
                q.pop_front();
            }
        }
    }

    fn pop_immediate_with_deathrattle_fence(
        &mut self,
        world: &dyn SchedulerWorld,
        max_rank: Option<i32>,
    ) -> PopResult {
        let Some(head) = self.immediate_queue.front() else {
            return PopResult::Empty;
        };
        let head_rank = self.intent_rank(head);
        if let Some(mr) = max_rank {
            if head_rank >= mr {
                return PopResult::Empty;
            }
        }
        if is_summon_priority_key(head.priority_key.as_deref(), Some(&self.priority_overrides))
            && self.has_pending_deathrattle_or_limbo(world)
        {
            let mut found_idx = None;
            for (idx, it) in self.immediate_queue.iter().enumerate() {
                if let Some(mr) = max_rank {
                    if self.intent_rank(it) >= mr {
                        break;
                    }
                }
                if is_deathrattle_priority_key(
                    it.priority_key.as_deref(),
                    Some(&self.priority_overrides),
                ) && (it.allow_limbo || Self::is_entity_alive(world, &it.actor_id))
                {
                    found_idx = Some(idx);
                    break;
                }
            }
            if let Some(idx) = found_idx {
                return PopResult::Intent(self.immediate_queue.remove(idx).unwrap());
            }
            return PopResult::Blocked;
        }
        if is_summon_priority_key(head.priority_key.as_deref(), Some(&self.priority_overrides))
            && self.has_pending_dead_insert_abort(world)
        {
            let mut found_idx = None;
            for (idx, it) in self.immediate_queue.iter().enumerate() {
                if let Some(mr) = max_rank {
                    if self.intent_rank(it) >= mr {
                        break;
                    }
                }
                if !is_summon_priority_key(
                    it.priority_key.as_deref(),
                    Some(&self.priority_overrides),
                ) {
                    found_idx = Some(idx);
                    break;
                }
            }
            if let Some(idx) = found_idx {
                return PopResult::Intent(self.immediate_queue.remove(idx).unwrap());
            }
            return PopResult::Empty;
        }
        PopResult::Intent(self.immediate_queue.pop_front().unwrap())
    }

    pub fn pop_next_intent(&mut self, world: &dyn SchedulerWorld) -> PopResult {
        self.discard_dead_heads(world);

        if let Some(imm_head) = self.immediate_queue.front() {
            if is_elation_skill_priority_key(
                imm_head.priority_key.as_deref(),
                Some(&self.priority_overrides),
            ) && world.is_next_wave_ready_for_transition()
            {
                return PopResult::Blocked;
            }
        }

        // 1. Pre-FollowUp immediate band (rank < 95)
        match self.pop_immediate_with_deathrattle_fence(world, Some(FOLLOW_UP_PRIORITY_BAND_START)) {
            PopResult::Empty => {}
            other => return other,
        }

        // 2. Tier 1: Follow-Up queue (deferred during continuous_action_hold without starving Tier 2 Ultimate)
        if !self.continuous_action_hold() {
            if let Some(fu_head) = self.followup_queue.front() {
                if let Some(imm_head) = self.immediate_queue.front() {
                    if self.intent_rank(imm_head) <= MONSTER_INSERT_ABILITY_MAX_RANK
                        && fu_head.actor_id != "__LEVEL__"
                    {
                        if let Some((_, fu_ent)) = Self::find_entity(world, &fu_head.actor_id) {
                            if !fu_ent.is_enemy {
                                let has_living_enemy = world
                                    .entities()
                                    .iter()
                                    .any(|e| e.is_living_selectable_enemy());
                                if !has_living_enemy {
                                    match self.pop_immediate_with_deathrattle_fence(
                                        world,
                                        Some(MONSTER_INSERT_ABILITY_MAX_RANK + 1),
                                    ) {
                                        PopResult::Empty => {}
                                        other => return other,
                                    }
                                }
                            }
                        }
                    }
                }
                return PopResult::Intent(self.followup_queue.pop_front().unwrap());
            }
        }

        // 3. Post-FollowUp immediate band (rank >= 95): must not overtake a held Tier 1 Follow-Up
        if !(self.continuous_action_hold() && !self.followup_queue.is_empty()) {
            match self.pop_immediate_with_deathrattle_fence(world, None) {
                PopResult::Empty => {}
                other => return other,
            }
        }

        // 4. Tier 2 & Tier 3 wave-clear fence
        if (!self.reserved_queue.is_empty() || !self.voyage_queue.is_empty())
            && world.is_next_wave_ready_for_transition()
        {
            if let Some(idx) = self.reserved_queue.iter().position(|it| it.abort_on_wave_clear) {
                if self.continuous_action_hold()
                    && self.reserved_queue[idx].category != ActionScheduleCategory::Ultimate
                {
                    return PopResult::Blocked;
                }
                return PopResult::Intent(self.reserved_queue.remove(idx).unwrap());
            }
            return PopResult::Blocked;
        }

        // 5. Tier 2: Reserved queue (with continuous_action_hold check)
        if let Some(head) = self.reserved_queue.front() {
            if self.continuous_action_hold() && head.category != ActionScheduleCategory::Ultimate {
                return PopResult::Blocked;
            }
            return PopResult::Intent(self.reserved_queue.pop_front().unwrap());
        }

        // 6. Tier 3: Voyage queue
        if !self.voyage_queue.is_empty() {
            if self.continuous_action_hold() {
                return PopResult::Blocked;
            }
            return PopResult::Intent(self.voyage_queue.pop_front().unwrap());
        }

        if self.continuous_action_hold() && !self.followup_queue.is_empty() {
            return PopResult::Blocked;
        }

        PopResult::Empty
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockWorld {
        entities: Vec<SchedulerEntityInfo>,
        wave_ready: bool,
    }

    impl SchedulerWorld for MockWorld {
        fn entities(&self) -> &[SchedulerEntityInfo] {
            &self.entities
        }
        fn is_next_wave_ready_for_transition(&self) -> bool {
            self.wave_ready
        }
    }

    fn ally(name: &str, phase: Option<FollowUpPhase>) -> SchedulerEntityInfo {
        SchedulerEntityInfo {
            name: name.to_string(),
            avatar_id: 0,
            is_enemy: false,
            is_countdown: false,
            is_battle_event: false,
            is_unselectable: false,
            is_alive: true,
            in_deathrattle_limbo: false,
            pending_deathrattle_actions: 0,
            follow_up_phase: phase,
            master_name: None,
        }
    }

    fn enemy(name: &str, alive: bool, limbo: bool) -> SchedulerEntityInfo {
        SchedulerEntityInfo {
            name: name.to_string(),
            avatar_id: 0,
            is_enemy: true,
            is_countdown: false,
            is_battle_event: false,
            is_unselectable: false,
            is_alive: alive,
            in_deathrattle_limbo: limbo,
            pending_deathrattle_actions: 0,
            follow_up_phase: None,
            master_name: None,
        }
    }

    fn mk_intent(
        payload_id: u64,
        actor: &str,
        cat: ActionScheduleCategory,
        phase: FollowUpPhase,
        prio_key: Option<&str>,
    ) -> ScheduledActionIntent {
        ScheduledActionIntent {
            payload_id,
            actor_id: actor.to_string(),
            name: format!("Act_{payload_id}"),
            category: cat,
            phase,
            action_kind: ActionKind::FollowUp,
            skill_id: 0,
            enqueue_seq: 0,
            publish_execute_event: true,
            preempt_follow_up: false,
            immediate_priority: 10,
            priority_key: prio_key.map(|s| s.to_string()),
            allow_limbo: prio_key.is_some_and(|k| k.contains("DeathRattle")),
            abort_on_wave_clear: false,
            has_dead_abort: false,
        }
    }

    #[test]
    fn test_normal_group_circular_left_shift() {
        let world = MockWorld {
            entities: vec![
                ally("A", Some(FollowUpPhase::Normal)),
                ally("B", Some(FollowUpPhase::Normal)),
                ally("C", Some(FollowUpPhase::Normal)),
                enemy("Mob", true, false),
            ],
            wave_ready: false,
        };
        let mut sched = ActionScheduler::new();
        sched.enqueue(&world, mk_intent(1, "A", ActionScheduleCategory::FollowUp, FollowUpPhase::Normal, None));
        sched.enqueue(&world, mk_intent(2, "B", ActionScheduleCategory::FollowUp, FollowUpPhase::Normal, None));
        sched.enqueue(&world, mk_intent(3, "C", ActionScheduleCategory::FollowUp, FollowUpPhase::Normal, None));
        sched.commit_staging_wave(&world);

        // Circular left shift: [A, B, C] -> [B, C, A]
        let mut order = Vec::new();
        while let PopResult::Intent(it) = sched.pop_next_intent(&world) {
            order.push(it.actor_id);
        }
        assert_eq!(order, vec!["B", "C", "A"]);
    }

    #[test]
    fn test_deathrattle_fence_blocks_summon_until_deathrattle_resolves() {
        let world = MockWorld {
            entities: vec![ally("Hero", None), enemy("DyingMob", false, true)],
            wave_ready: false,
        };
        let mut sched = ActionScheduler::new();
        sched.enqueue(
            &world,
            mk_intent(
                10,
                "__LEVEL__",
                ActionScheduleCategory::ImmediateExtraTurn,
                FollowUpPhase::Normal,
                Some("MonsterSummon"),
            ),
        );
        sched.enqueue(
            &world,
            mk_intent(
                11,
                "DyingMob",
                ActionScheduleCategory::ImmediateExtraTurn,
                FollowUpPhase::Normal,
                Some("MonsterDeathRattle"),
            ),
        );
        sched.commit_staging_wave(&world);

        // Deathrattle(245) must pop before MonsterSummon(246)
        let first = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            _ => panic!("expected deathrattle"),
        };
        assert_eq!(first, 11);

        // While DyingMob is still in limbo, MonsterSummon must be Blocked!
        assert!(matches!(sched.pop_next_intent(&world), PopResult::Blocked));
    }

    #[test]
    fn test_wave_clear_fence_and_continuous_hold() {
        let mut world = MockWorld {
            entities: vec![ally("Hero", None)],
            wave_ready: true,
        };
        let mut sched = ActionScheduler::new();
        let mut abortable = mk_intent(20, "Hero", ActionScheduleCategory::ReservedExtraTurn, FollowUpPhase::Normal, None);
        abortable.abort_on_wave_clear = true;
        let ult = mk_intent(21, "Hero", ActionScheduleCategory::Ultimate, FollowUpPhase::Normal, None);
        sched.enqueue(&world, ult);
        sched.enqueue(&world, abortable);
        sched.commit_staging_wave(&world);

        // Wave clear ready -> abort_on_wave_clear pops first, cross-wave Ultimate stays Blocked
        let p1 = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            _ => panic!("expected abortable intent"),
        };
        assert_eq!(p1, 20);
        assert!(matches!(sched.pop_next_intent(&world), PopResult::Blocked));

        // After wave transition completes -> Ultimate pops
        world.wave_ready = false;
        let p2 = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            _ => panic!("expected ultimate"),
        };
        assert_eq!(p2, 21);
    }

    #[test]
    fn test_abort_pending_actions_and_elation_query() {
        let world = MockWorld {
            entities: vec![ally("Hero", None)],
            wave_ready: false,
        };
        let mut sched = ActionScheduler::new();
        let mut elation = mk_intent(
            30,
            "Hero",
            ActionScheduleCategory::ImmediateExtraTurn,
            FollowUpPhase::Normal,
            Some("UseElationSkill"),
        );
        elation.name = "Ab_Elation".to_string();
        let mut other = mk_intent(
            31,
            "Hero",
            ActionScheduleCategory::FollowUp,
            FollowUpPhase::Normal,
            Some("Character_ChainSkill"),
        );
        other.name = "Ab_FollowUp".to_string();
        sched.enqueue(&world, elation);
        sched.enqueue(&world, other);
        sched.commit_staging_wave(&world);

        assert!(sched.has_pending_elation_insert());
        assert_eq!(sched.count_pending_actions("Hero", "Ab_FollowUp"), 1);

        let removed = sched.abort_pending_actions(Some(&["Hero".to_string()]), "Ab_FollowUp");
        assert_eq!(removed, 1);
        assert_eq!(sched.count_pending_actions("Hero", "Ab_FollowUp"), 0);
        assert!(sched.has_pending_elation_insert());
    }

    #[test]
    fn test_continuous_action_hold_defers_cross_actor_followup_without_blocking_ultimate() {
        let world = MockWorld {
            entities: vec![
                ally("ActorA", None),
                ally("ActorB", Some(FollowUpPhase::Normal)),
                ally("ActorC", None),
                enemy("Mob", true, false),
            ],
            wave_ready: false,
        };
        let mut sched = ActionScheduler::new();
        // Same-AV cross-actor counterexample: ActorA holds a continuous action chain while
        // ActorB has a queued FollowUp (Tier 1) and ActorC has a queued Ultimate (Tier 2).
        let fua_b = mk_intent(
            40,
            "ActorB",
            ActionScheduleCategory::FollowUp,
            FollowUpPhase::Normal,
            Some("Character_ChainSkill"),
        );
        let ult_c = mk_intent(
            41,
            "ActorC",
            ActionScheduleCategory::Ultimate,
            FollowUpPhase::Normal,
            None,
        );
        sched.enqueue(&world, fua_b);
        sched.enqueue(&world, ult_c);
        let post_fu_imm = mk_intent(
            42,
            "Mob",
            ActionScheduleCategory::ImmediateExtraTurn,
            FollowUpPhase::Normal,
            Some("MonsterSummon"),
        );
        sched.enqueue(&world, post_fu_imm);
        sched.commit_staging_wave(&world);

        sched.acquire_continuous_action_hold();
        // 1. ActorC's Ultimate MUST NOT be starved by ActorB's held FollowUp,
        //    and lower-priority post-FollowUp immediate (rank >= 95) MUST NOT overtake the held FollowUp.
        let first = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            other => panic!("expected ActorC Ultimate during continuous hold, got {other:?}"),
        };
        assert_eq!(first, 41);

        // 2. With Ultimate drained, both ActorB's FollowUp and Mob's post-FollowUp immediate stay Blocked.
        assert!(matches!(sched.pop_next_intent(&world), PopResult::Blocked));

        // 3. Releasing ActorA's hold pops ActorB's FollowUp before Mob's post-FollowUp immediate.
        sched.release_continuous_action_hold();
        let second = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            other => panic!("expected ActorB FollowUp after hold release, got {other:?}"),
        };
        let third = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            other => panic!("expected Mob post-FollowUp immediate third, got {other:?}"),
        };
        assert_eq!((second, third), (40, 42));
    }

    #[test]
    fn test_continuous_action_hold_preserves_tier1_followup_over_tier2_extra_turn_after_release() {
        let world = MockWorld {
            entities: vec![
                ally("ActorA", None),
                ally("ActorB", Some(FollowUpPhase::Normal)),
                ally("ActorC", None),
                enemy("Mob", true, false),
            ],
            wave_ready: false,
        };
        let mut sched = ActionScheduler::new();
        let fua_b = mk_intent(
            50,
            "ActorB",
            ActionScheduleCategory::FollowUp,
            FollowUpPhase::Normal,
            Some("Character_ChainSkill"),
        );
        let extra_c = mk_intent(
            51,
            "ActorC",
            ActionScheduleCategory::ReservedExtraTurn,
            FollowUpPhase::Normal,
            None,
        );
        sched.enqueue(&world, fua_b);
        sched.enqueue(&world, extra_c);
        sched.commit_staging_wave(&world);

        sched.acquire_continuous_action_hold();
        // Neither FollowUp nor ReservedExtraTurn may pop under continuous action hold.
        assert!(matches!(sched.pop_next_intent(&world), PopResult::Blocked));

        // Once released, Tier 1 FollowUp (ActorB) still outranks Tier 2 ReservedExtraTurn (ActorC).
        sched.release_continuous_action_hold();
        let first = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            other => panic!("expected ActorB FollowUp first after release, got {other:?}"),
        };
        let second = match sched.pop_next_intent(&world) {
            PopResult::Intent(it) => it.payload_id,
            other => panic!("expected ActorC ReservedExtraTurn second, got {other:?}"),
        };
        assert_eq!((first, second), (50, 51));
    }
}
