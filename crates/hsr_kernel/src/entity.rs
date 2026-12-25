//! Combat Entity model (`Entity` and `EntityId`).
//!
//! 1-to-1 parity with `simulator/entity.py`.

use crate::priority_table::FollowUpPhase;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EntityId(pub u32);

/// Derived lifecycle state summarizing an entity's liveness, phase-transition limbo,
/// deathrattle limbo, and deferred-insert-death flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeathState {
    Alive,
    PhaseLimbo,
    DeathrattleLimbo,
    DeferredInsertDeath,
    Dead,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entity {
    pub id: EntityId,
    pub name: String,
    pub avatar_id: u32,
    pub monster_id: i32,
    pub monster_template_id: i32,
    pub summon_ids: Vec<i32>,
    pub monster_rank: String,
    pub monster_phase: i32,
    pub max_phase: i32,
    pub phase_max_hps: Vec<f64>,
    pub phase_max_toughnesses: Vec<f64>,
    pub phase_saved_toughness_dmg_reduction: Option<f64>,
    pub avatar_base_type: String,
    pub damaging_control_skills: FxHashSet<String>,
    /// Skill trigger keys / entry ability names whose official `SkillEffect`
    /// is a damaging effect.
    #[serde(default)]
    pub damaging_skill_keys: FxHashSet<String>,
    pub eidolon: u8,
    pub level: i32,
    pub element: String,
    pub path: String,

    // Static panel & white base stats
    pub base_speed: f64,
    pub base_atk: f64,
    pub base_def: f64,
    pub base_max_hp: f64,
    pub base_white_hp: f64,
    pub base_white_speed: f64,
    pub base_white_atk: f64,
    pub base_white_def: f64,
    pub base_crit_rate: f64,
    pub base_crit_dmg: f64,
    pub base_outgoing_healing: f64,
    pub base_effect_res: f64,
    pub base_effect_hit_rate: f64,
    pub base_break_effect: f64,
    pub base_err: f64,
    pub base_dmg_boost: f64,
    pub base_elem_dmg_boost: f64,
    pub base_elation: f64,
    pub base_aggro: f64,

    // Live combat resources
    pub current_hp: f64,
    pub negative_hp_enabled: bool,
    pub negative_hp: f64,
    pub shield: f64,
    pub energy: f64,
    pub max_energy: f64,
    pub distance_remaining: f64,

    // Toughness & red stance (enemies)
    pub max_toughness: f64,
    pub current_toughness: f64,
    pub weaknesses: Vec<String>,
    pub base_weaknesses: Option<Vec<String>>,
    pub damage_res: FxHashMap<String, f64>,
    pub base_damage_res: Option<FxHashMap<String, f64>>,
    pub debuff_resist: FxHashMap<String, f64>,
    pub base_debuff_resist: Option<FxHashMap<String, f64>>,
    pub toughness_locked: bool,
    pub protected_weaknesses: FxHashSet<String>,
    pub is_broken: bool,
    pub current_stance_count: i32,
    pub max_stance_count: i32,
    pub max_red_stance: f64,
    pub current_red_stance: f64,
    pub red_stance_count: i32,
    pub base_red_stance_count: i32,
    pub red_stance_active: bool,

    // Identity & combat flags
    pub is_enemy: bool,
    pub is_memosprite: bool,
    pub is_countdown: bool,
    pub is_battle_event: bool,
    pub battle_event_sub_type: String,
    pub is_dummy: bool,
    pub is_unselectable: bool,
    pub static_unselectable: bool,
    pub not_in_formation: bool,
    pub formation_index: Option<i32>,
    pub infinite_formation_slot: Option<usize>,
    pub unselectable_by_teams: FxHashSet<String>,
    pub static_unselectable_by_teams: FxHashSet<String>,
    pub is_departed: bool,
    pub static_departed: bool,
    pub saved_distance_before_departed: Option<f64>,
    pub is_infinite_hp: bool,
    pub group_leader_name: Option<String>,
    pub is_boss: bool,
    pub is_player_controlled: bool,
    pub is_stage_controller: bool,
    pub have_action_delay: bool,
    pub action_delay_locked: bool,
    pub action_delay_lock_whitelist: FxHashSet<String>,
    pub barrier_guarded: bool,
    pub hp_lock_ratio: f64,
    pub initial_override_base_speed: f64,
    pub locked_hp_thresholds: FxHashMap<String, f64>,
    pub custom_value_tag_hashes: FxHashSet<i32>,
    pub skill_tags: FxHashMap<String, Vec<(i32, i32)>>,
    pub removed_skill_tags: FxHashMap<String, Vec<(i32, i32)>>,
    pub elation_echo_point_max: Option<f64>,
    pub toughness_dmg_reduction: f64,
    pub uses_special_sp: bool,
    pub extra_special_sp: f64,
    pub blocked_command_types: FxHashSet<String>,
    pub static_blocked_command_types: FxHashSet<String>,

    // Scheduling & deathrattle state
    pub master_name: Option<String>,
    pub follow_up_phase: Option<FollowUpPhase>,
    pub extra_immediate_action: bool,
    pub custom_reset_distance: Option<f64>,
    pub in_deathrattle_limbo: bool,
    pub elation_insert_limbo: bool,
    pub removed_from_battle: bool,
    pub in_servant_init: bool,
    pub hp_explicitly_set: bool,
    pub vm_limbo_pending: bool,
    pub vm_phase_change_pending: bool,
    pub deathrattle_stripped: bool,
    pub pending_deathrattle_actions: i32,
    pub die_immediately_after_deathrattle: bool,
    pub deferred_insert_death_killer: String,
    pub deferred_listen_die: bool,
    pub deferred_listen_die_killer: String,
    pub listen_die_dispatched: bool,
    pub action_state_false_keys: FxHashSet<String>,
    pub saved_distance_before_action_state_false: Option<f64>,
    /// `ResetActionDelay(SkipTargetTurn=true)` 命中当前回合持有者时置位：
    /// 本次回合结束不重置跑道（距离保持 0），使其在同 AV 再动一次。
    pub skip_reset_dist_on_turn_end: bool,
    /// 与上一项配套：下次轮到该单位时跳过主动作（Python `_vm_skip_current_turn`）。
    pub skip_current_turn: bool,

    pub is_avatar_change_target: bool,
    pub avatar_change_source_id: Option<String>,
    pub avatar_change_target_id: Option<String>,
    pub avatar_change_group: String,
    pub saved_unselectable_before_avatar_change: Option<bool>,
    pub saved_distance_before_avatar_change: Option<f64>,
    pub detaching_avatar_change: bool,

    pub spawn_seq: usize,

    // Policy
    pub policy: String,
    pub policy_index: usize,
    pub default_ally_target: Option<String>,
    pub ally_target_sequence: Vec<String>,
    pub enemy_target_policy: Option<String>,
    pub wave_enemy_target_policies: FxHashMap<i32, String>,
}

impl Entity {
    pub fn new(id: EntityId, name: impl Into<String>, base_speed: f64, max_hp: f64, is_enemy: bool) -> Self {
        Self {
            id,
            name: name.into(),
            avatar_id: 0,
            monster_id: 0,
            monster_template_id: 0,
            summon_ids: Vec::new(),
            monster_rank: String::new(),
            monster_phase: 1,
            max_phase: 1,
            phase_max_hps: Vec::new(),
            phase_max_toughnesses: Vec::new(),
            phase_saved_toughness_dmg_reduction: None,
            avatar_base_type: String::new(),
            damaging_control_skills: FxHashSet::default(),
            damaging_skill_keys: FxHashSet::default(),
            eidolon: 0,
            level: 80,
            element: String::new(),
            path: String::new(),
            base_speed,
            base_atk: 1000.0,
            base_def: 600.0,
            base_max_hp: max_hp,
            base_white_hp: 0.0,
            base_white_speed: 0.0,
            base_white_atk: 0.0,
            base_white_def: 0.0,
            base_crit_rate: 0.05,
            base_crit_dmg: 0.50,
            base_outgoing_healing: 0.0,
            base_effect_res: 0.10,
            base_effect_hit_rate: 0.0,
            base_break_effect: 0.0,
            base_err: 1.0,
            base_dmg_boost: 0.0,
            base_elem_dmg_boost: 0.0,
            base_elation: 0.0,
            base_aggro: 100.0,
            current_hp: max_hp,
            negative_hp_enabled: false,
            negative_hp: 0.0,
            shield: 0.0,
            energy: 0.0,
            max_energy: 120.0,
            distance_remaining: 10000.0,
            max_toughness: 0.0,
            current_toughness: 0.0,
            weaknesses: Vec::new(),
            base_weaknesses: None,
            damage_res: FxHashMap::default(),
            base_damage_res: None,
            debuff_resist: FxHashMap::default(),
            base_debuff_resist: None,
            toughness_locked: false,
            protected_weaknesses: FxHashSet::default(),
            is_broken: false,
            current_stance_count: 1,
            max_stance_count: 1,
            max_red_stance: 0.0,
            current_red_stance: 0.0,
            red_stance_count: 0,
            base_red_stance_count: 0,
            red_stance_active: false,
            is_enemy,
            is_memosprite: false,
            is_player_controlled: false,
            is_countdown: false,
            is_battle_event: false,
            battle_event_sub_type: String::new(),
            is_dummy: false,
            is_unselectable: false,
            static_unselectable: false,
            not_in_formation: false,
            formation_index: None,
            infinite_formation_slot: None,
            unselectable_by_teams: FxHashSet::default(),
            static_unselectable_by_teams: FxHashSet::default(),
            is_departed: false,
            static_departed: false,
            saved_distance_before_departed: None,
            is_infinite_hp: max_hp.is_infinite(),
            group_leader_name: None,
            is_boss: false,
            is_stage_controller: false,
            have_action_delay: true,
            action_delay_locked: false,
            action_delay_lock_whitelist: FxHashSet::default(),
            barrier_guarded: false,
            hp_lock_ratio: 0.0,
            initial_override_base_speed: 0.0,
            locked_hp_thresholds: FxHashMap::default(),
            custom_value_tag_hashes: FxHashSet::default(),
            skill_tags: FxHashMap::default(),
            removed_skill_tags: FxHashMap::default(),
            elation_echo_point_max: None,
            toughness_dmg_reduction: 0.10,
            uses_special_sp: false,
            extra_special_sp: 0.0,
            blocked_command_types: FxHashSet::default(),
            static_blocked_command_types: FxHashSet::default(),
            master_name: None,
            follow_up_phase: None,
            extra_immediate_action: false,
            custom_reset_distance: None,
            in_deathrattle_limbo: false,
            elation_insert_limbo: false,
            removed_from_battle: false,
            in_servant_init: false,
            hp_explicitly_set: false,
            vm_limbo_pending: false,
            vm_phase_change_pending: false,
            deathrattle_stripped: false,
            pending_deathrattle_actions: 0,
            die_immediately_after_deathrattle: false,
            deferred_insert_death_killer: String::new(),
            deferred_listen_die: false,
            deferred_listen_die_killer: String::new(),
            listen_die_dispatched: false,
            action_state_false_keys: FxHashSet::default(),
            saved_distance_before_action_state_false: None,
            skip_reset_dist_on_turn_end: false,
            skip_current_turn: false,
            is_avatar_change_target: false,
            avatar_change_source_id: None,
            avatar_change_target_id: None,
            avatar_change_group: String::new(),
            saved_unselectable_before_avatar_change: None,
            saved_distance_before_avatar_change: None,
            detaching_avatar_change: false,
            spawn_seq: 0,
            policy: "E".to_string(),
            policy_index: 0,
            default_ally_target: None,
            ally_target_sequence: Vec::new(),
            enemy_target_policy: None,
            wave_enemy_target_policies: FxHashMap::default(),
        }
    }

    #[inline]
    pub fn min_locked_hp_floor(&self) -> f64 {
        self.locked_hp_thresholds
            .values()
            .copied()
            .fold(0.0_f64, f64::max)
    }

    #[inline]
    pub fn is_action_bar_frozen(&self) -> bool {
        self.is_departed || !self.action_state_false_keys.is_empty()
    }

    #[inline]
    pub fn death_state(&self) -> DeathState {
        if self.vm_limbo_pending || self.vm_phase_change_pending {
            DeathState::PhaseLimbo
        } else if self.current_hp > 0.0 || self.is_infinite_hp {
            DeathState::Alive
        } else if self.in_deathrattle_limbo {
            DeathState::DeathrattleLimbo
        } else if !self.deferred_insert_death_killer.is_empty() {
            DeathState::DeferredInsertDeath
        } else {
            DeathState::Dead
        }
    }

    #[inline]
    pub fn clear_limbo_flags(&mut self) {
        self.in_deathrattle_limbo = false;
        self.elation_insert_limbo = false;
        self.die_immediately_after_deathrattle = false;
        self.pending_deathrattle_actions = 0;
    }

    #[inline]
    pub fn is_alive_or_limbo(&self) -> bool {
        matches!(
            self.death_state(),
            DeathState::Alive | DeathState::PhaseLimbo | DeathState::DeathrattleLimbo
        )
    }

    #[inline]
    pub fn is_living_selectable_enemy(&self) -> bool {
        self.is_enemy
            && !self.is_countdown
            && !self.is_battle_event
            && !self.is_unselectable
            && !self.is_departed
            && (self.current_hp > 0.0 || self.is_infinite_hp)
    }

    #[inline]
    pub fn effective_hp_cap(&self, max_hp: f64) -> f64 {
        let cap_limit = if self.is_enemy { 1.0 } else { 0.50 };
        let lock = self.hp_lock_ratio.clamp(0.0, cap_limit);
        max_hp * (1.0 - lock)
    }

    #[inline]
    pub fn clamp_hp(&mut self, max_hp: f64) {
        let cap = self.effective_hp_cap(max_hp);
        if self.current_hp > cap {
            self.current_hp = cap;
        }
    }

    #[inline]
    pub fn remaining_av(&self, current_speed: f64) -> f64 {
        if current_speed <= 0.0 {
            f64::INFINITY
        } else {
            self.distance_remaining / current_speed
        }
    }

    #[inline]
    pub fn advance_action(&mut self, percent: f64) {
        self.distance_remaining = (self.distance_remaining - 10000.0 * percent).max(0.0);
    }

    #[inline]
    pub fn delay_action(&mut self, percent: f64) {
        self.distance_remaining += 10000.0 * percent;
    }

    #[inline]
    pub fn reset_distance(&mut self, base_distance: f64) {
        if self.extra_immediate_action {
            self.distance_remaining = 0.0;
            self.extra_immediate_action = false;
        } else if let Some(custom) = self.custom_reset_distance.take() {
            self.distance_remaining = custom;
        } else {
            self.distance_remaining = base_distance;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entity_death_state_transitions() {
        let mut e = Entity::new(EntityId(1), "Mob", 100.0, 1000.0, true);
        assert_eq!(e.death_state(), DeathState::Alive);
        assert!(e.is_alive_or_limbo());

        e.vm_limbo_pending = true;
        assert_eq!(e.death_state(), DeathState::PhaseLimbo);
        assert!(e.is_alive_or_limbo());

        e.vm_limbo_pending = false;
        e.current_hp = 0.0;
        e.in_deathrattle_limbo = true;
        assert_eq!(e.death_state(), DeathState::DeathrattleLimbo);
        assert!(e.is_alive_or_limbo());

        e.clear_limbo_flags();
        e.deferred_insert_death_killer = "Hero".to_string();
        assert_eq!(e.death_state(), DeathState::DeferredInsertDeath);
        assert!(!e.is_alive_or_limbo());

        e.deferred_insert_death_killer.clear();
        assert_eq!(e.death_state(), DeathState::Dead);
        assert!(!e.is_alive_or_limbo());

        // PhaseLimbo takes precedence over current_hp == 0.0 (and keeps is_living_selectable_enemy false)
        e.current_hp = 0.0;
        e.vm_limbo_pending = true;
        assert_eq!(e.death_state(), DeathState::PhaseLimbo);
        assert!(e.is_alive_or_limbo());
        assert!(!e.is_living_selectable_enemy());
    }
}
