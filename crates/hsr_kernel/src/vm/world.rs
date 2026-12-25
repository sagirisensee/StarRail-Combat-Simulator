//! Core `BattleWorld` state, helper structs, view synchronization, and stat evaluation.

use crate::damage::{CritMode, DamageBreakdown};
use crate::entity::Entity;
use crate::priority_table::{ActionKind, ActionScheduleCategory};
use crate::scheduler::ActionScheduler;
use crate::sp::SkillPointManager;
use crate::status::{StatType, StatusCategory, StatusManager, StatusTagMask};
use crate::vm::ir::CompiledAbilityBundle;
use crate::vm::modifier_engine::ModifierEngine;
use crate::vm::predicates::str_val;
use crate::vm::target_alias::{ExecutionContext, TargetEntityView};
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;

/// Copy-on-write `Arc` wrapper for read-mostly post-build tables.
///
/// Cloning is a single atomic refcount bump; mutation lazily clones via
/// `Arc::make_mut` only when shared.
#[derive(Debug)]
pub struct Shared<T>(pub std::sync::Arc<T>);

impl<T> Shared<T> {
    #[inline]
    pub fn new(value: T) -> Self {
        Self(std::sync::Arc::new(value))
    }
}

impl<T> Clone for Shared<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(std::sync::Arc::clone(&self.0))
    }
}

impl<T: Default> Default for Shared<T> {
    #[inline]
    fn default() -> Self {
        Self(std::sync::Arc::new(T::default()))
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Clone> std::ops::DerefMut for Shared<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

impl<'a, T> IntoIterator for &'a Shared<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.0.as_ref().into_iter()
    }
}

impl<A, T: FromIterator<A>> FromIterator<A> for Shared<T> {
    #[inline]
    fn from_iter<I: IntoIterator<Item = A>>(iter: I) -> Self {
        Self(std::sync::Arc::new(T::from_iter(iter)))
    }
}

pub(crate) fn resolve_custom_str(val: Option<&Value>, ctx: &ExecutionContext) -> String {
    if let Some(Value::Object(obj)) = val {
        if obj.get("Custom").and_then(Value::as_bool).unwrap_or(false) {
            let ck = obj.get("Key").and_then(Value::as_str).unwrap_or("");
            if let Some(s) = ctx.custom_strings.get(ck) {
                if !s.is_empty() {
                    return s.clone();
                }
            }
            return String::new();
        }
    }
    str_val(val)
}

/// Recorded damage event emitted by `DamageByAttackProperty`.
#[derive(Debug, Clone)]
pub struct DamageEventRecord {
    pub av: f64,
    pub attacker_id: String,
    pub target_id: String,
    pub ability_name: String,
    pub element: String,
    pub skill_type: String,
    pub attack_type: String,
    pub toughness_damage: f64,
    pub is_dot: bool,
    pub breakdown: DamageBreakdown,
}

/// Bound teammate assist skill registered by `CMFFNNENPNL`.
#[derive(Debug, Clone)]
pub struct BoundAssistSkill {
    pub provider_id: String,
    pub fake_skill_key: String,
    pub real_skill_key: String,
    pub bind_key: String,
}

/// Queued `TurnInsertAbility` / `TurnInsertAction` emitted during VM execution,
/// drained by `TurnSimulator` into `ActionScheduler`.
#[derive(Debug, Clone)]
pub struct PendingInsertAbility {
    pub actor_id: String,
    pub ability_name: String,
    pub target_ids: Vec<String>,
    pub priority_key: String,
    pub skill_type: String,
    pub attack_type: String,
    pub dynamic_values: FxHashMap<i32, f64>,
    pub custom_strings: FxHashMap<String, String>,
    pub abort_behavior_flags: Vec<String>,
    pub active_predicate: Option<Value>,
    pub pred_ctx: Option<ExecutionContext>,
    pub allow_limbo: bool,
}

/// Queued `TurnInsertAction` (no `AbilityName` / `SkillIndex`, e.g. extra turn or `ControlSkill01/02/03`).
#[derive(Debug, Clone)]
pub struct PendingInsertAction {
    pub actor_id: String,
    pub name: String,
    pub action_kind: ActionKind,
    pub category: ActionScheduleCategory,
    pub target_ids: Vec<String>,
    pub custom_tags: Vec<String>,
    pub active_predicate: Option<Value>,
    pub on_insert_abort: Option<Value>,
    pub pred_ctx: ExecutionContext,
    pub abort_on_wave_clear: bool,
    pub emit_insert_events: bool,
    pub can_insert_ultra_skill: bool,
    pub override_ability: Option<(String, String)>,
    pub abort_behavior_flags: Vec<String>,
    pub dynamic_values: FxHashMap<i32, f64>,
    pub custom_strings: FxHashMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct ElationSkillSpec {
    pub sk_name: String,
    pub entry_ability: String,
    pub skill_id: i32,
    pub sp_base: f64,
    pub attack_type: String,
    pub priority: i32,
    pub target_type: String,
    pub has_static_8_1: bool,
}

#[derive(Debug, Clone)]
pub struct PendingElationUnit {
    pub tid: String,
    pub sk_name: String,
    pub entry_ab: String,
    pub skill_id: i32,
    pub sp_base: f64,
    pub attack_type: String,
    pub prio: i32,
    pub orig_idx: usize,
    pub target_type: String,
}

#[derive(Debug, Clone)]
pub struct PendingElationStart {
    pub be_id: String,
    pub param_strings: Vec<String>,
    pub units: Vec<PendingElationUnit>,
}

#[derive(Debug, Clone)]
pub struct PendingInsertElationUnit {
    pub unit: PendingElationUnit,
    pub param_strings: Vec<String>,
    pub override_points: f64,
    pub abort_behavior_flags: Vec<String>,
    pub on_abort: Option<Value>,
    pub dynamic_values: FxHashMap<i32, f64>,
    pub pred_ctx: ExecutionContext,
}

#[derive(Debug, Clone, Copy)]
pub struct PendingElationEchoAdd {
    pub base: f64,
    pub mult: f64,
    pub bonus: f64,
    pub flag: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum ScheduledPayload {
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
        active_predicate: Option<Value>,
        pred_ctx: Option<ExecutionContext>,
    },
    ElationUnit {
        unit: PendingElationUnit,
    },
    InsertElationUnit {
        item: PendingInsertElationUnit,
    },
    EndElationTime {
        be_id: String,
        p_strs: Vec<String>,
    },
    InsertAction {
        action: PendingInsertAction,
    },
}

/// Deferred post-attack payload settled at `DamagePerformFinish` or top-level ability exit.
#[derive(Debug, Clone)]
pub struct PendingAfterAttack {
    pub attacker_id: String,
    pub ability_name: String,
    pub target_ids: Vec<String>,
    pub attack_type: String,
    pub skill_type: String,
    pub total_damage: f64,
    pub base_ddata: FxHashMap<String, f64>,
}

/// Blueprint for in-combat enemy summoning (`RPG.GameCore.SummonMonster`).
#[derive(Debug, Clone)]
pub struct SummonMonsterBlueprint {
    pub monster_id: i32,
    pub monster_template_id: i32,
    pub name: String,
    pub rank: String,
    pub level: i32,
    pub max_hp: f64,
    pub base_atk: f64,
    pub base_def: f64,
    pub base_speed: f64,
    pub max_toughness: f64,
    pub initial_distance: f64,
    pub initial_delay_ratio: f64,
    pub is_boss: bool,
    pub weaknesses: Vec<String>,
    pub damage_res: FxHashMap<String, f64>,
    pub effect_res: f64,
    pub ability_list: Vec<String>,
    pub passive_start_abilities: Vec<String>,
    pub initial_dynamics: FxHashMap<i32, f64>,
    pub custom_value_tag_hashes: FxHashSet<i32>,
    pub ai_spec_json: Option<String>,
    pub max_phase: i32,
    pub phase_max_hps: Vec<f64>,
    pub phase_max_toughnesses: Vec<f64>,
    pub stance_count: i32,
    pub summon_ids: Vec<i32>,
}

/// Skill metadata for a `DummyCharacter` / `BattleEvent` entity.
#[derive(Debug, Clone)]
pub struct BattleEventSkillMeta {
    pub skill_id: i32,
    pub entry_ability: String,
    pub skill_type: String,
    pub attack_type: String,
    pub always_auto_lock: bool,
}

/// Blueprint for dynamic in-combat BattleEvent creation (`RPG.GameCore.CreateBattleEvent`).
#[derive(Debug, Clone)]
pub struct BattleEventBlueprint {
    pub event_id: i32,
    pub event_sub_type: String,
    pub team: String,
    pub level: i32,
    pub base_speed: f64,
    pub base_atk: f64,
    pub max_hp: f64,
    pub max_sp: f64,
    pub element: String,
    pub have_action_delay: bool,
    pub ability_list: Vec<String>,
    pub passive_start_abilities: Vec<String>,
    pub initial_dynamics: FxHashMap<i32, f64>,
    pub skills: FxHashMap<String, BattleEventSkillMeta>,
    pub skill_list: Vec<(String, String)>,
    pub skill_tags: FxHashMap<String, Vec<(i32, i32)>>,
    pub elation_skills: Vec<ElationSkillSpec>,
    pub default_skill_key: String,
}

/// Blueprint for dynamic in-combat Memosprite/Servant creation (`RPG.GameCore.CreateServant`).
#[derive(Debug, Clone)]
pub struct ServantBlueprint {
    pub servant_id: i32,
    pub name: String,
    pub hp_base: f64,
    pub hp_inherit: f64,
    pub speed_base: f64,
    pub speed_inherit: f64,
    pub ability_list: Vec<String>,
    pub passive_start_abilities: Vec<String>,
    pub initial_dynamics: FxHashMap<i32, f64>,
    pub basic_ability: String,
    pub skill_ability: String,
    pub skill_abilities_by_key: FxHashMap<String, String>,
    pub skill_sp_bases: FxHashMap<String, f64>,
    pub skill_ids_by_key: FxHashMap<String, i32>,
    pub skill_target_infos: FxHashMap<String, Value>,
    pub is_player_controlled: bool,
}

#[derive(Debug, Clone)]
pub struct AvatarChangeBlueprint {
    pub avatar_id: i32,
    pub skill01_ability: String,
    pub skill01_sp_cost: i32,
    pub skill01_id: i32,
    pub passive_ability: String,
    pub initial_dynamics: FxHashMap<i32, f64>,
    pub skill_param_bindings: Vec<(i32, String, usize)>,
}

/// Complete mutable battle state host implementing `TargetWorld`, `PredicateWorld`,
/// and ConfigAbility `TaskExecutor`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct CommonSkillDef {
    pub skill_id: i32,
    pub skill_name: String,
    #[serde(default)]
    pub skill_type: String,
    #[serde(default)]
    pub entry_ability: String,
    #[serde(default)]
    pub ability_list: Vec<String>,
    #[serde(default)]
    pub target_type: String,
    #[serde(default)]
    pub usable_conditions: Vec<Value>,
}

/// Hash-first dynamic value store: zero String allocation on `get_str` / `get_hash_entries`,
/// while preserving `insert((String, i32), f64)` / `get(&(String, i32))` compatibility.
#[derive(Debug, Clone, Default)]
pub struct EntityDynMap {
    by_hash: FxHashMap<i32, Vec<(String, f64)>>,
}

impl EntityDynMap {
    #[inline]
    pub fn insert(&mut self, (owner, key_hash): (String, i32), val: f64) -> Option<f64> {
        let entries = self.by_hash.entry(key_hash).or_default();
        for (o, v) in entries.iter_mut() {
            if *o == owner {
                let prev = *v;
                *v = val;
                return Some(prev);
            }
        }
        entries.push((owner, val));
        None
    }

    #[inline]
    pub fn insert_str(&mut self, owner: &str, key_hash: i32, val: f64) -> Option<f64> {
        let entries = self.by_hash.entry(key_hash).or_default();
        for (o, v) in entries.iter_mut() {
            if o == owner {
                let prev = *v;
                *v = val;
                return Some(prev);
            }
        }
        entries.push((owner.to_string(), val));
        None
    }

    #[inline]
    pub fn get_str(&self, owner: &str, key_hash: i32) -> Option<f64> {
        let entries = self.by_hash.get(&key_hash)?;
        for (o, v) in entries {
            if o == owner {
                return Some(*v);
            }
        }
        None
    }

    #[inline]
    pub fn remove_str(&mut self, owner: &str, key_hash: i32) -> Option<f64> {
        let entries = self.by_hash.get_mut(&key_hash)?;
        if let Some(pos) = entries.iter().position(|(o, _)| o == owner) {
            return Some(entries.swap_remove(pos).1);
        }
        None
    }

    #[inline]
    pub fn get_hash_entries(&self, key_hash: i32) -> Option<&[(String, f64)]> {
        self.by_hash.get(&key_hash).map(Vec::as_slice)
    }

    #[inline]
    pub fn get(&self, (owner, key_hash): &(String, i32)) -> Option<&f64> {
        let entries = self.by_hash.get(key_hash)?;
        for (o, v) in entries {
            if o == owner {
                return Some(v);
            }
        }
        None
    }

    #[inline]
    pub fn contains_key(&self, key: &(String, i32)) -> bool {
        self.get(key).is_some()
    }

    pub fn entries_iter(&self) -> impl Iterator<Item = (&str, i32, f64)> {
        self.by_hash.iter().flat_map(|(&h, entries)| {
            entries.iter().map(move |(o, v)| (o.as_str(), h, *v))
        })
    }
}

impl std::ops::Index<&(String, i32)> for EntityDynMap {
    type Output = f64;
    fn index(&self, key: &(String, i32)) -> &Self::Output {
        self.get(key).expect("no entry found for key in EntityDynMap")
    }
}

#[derive(Debug, Clone)]
pub struct BattleWorld {
    pub entities: Vec<Entity>,
    pub(crate) entity_views: Vec<TargetEntityView>,
    pub(crate) view_base_snaps: Vec<(f64, f64, bool)>,
    pub(crate) view_owner_stat_epochs: Vec<(u64, u64)>,
    pub(crate) view_dist_snaps: Vec<f64>,
    pub(crate) views_entity_epoch: u64,
    pub(crate) views_dirty_mask: u64,
    pub(crate) last_view_entity_epoch: u64,
    pub(crate) last_view_stat_epoch: (u64, u64),
    pub(crate) last_view_mod_sig: (u64, usize, u64),
    pub(crate) views_meta_epoch: u64,
    pub(crate) last_view_meta_epoch: u64,
    pub next_spawn_seq: usize,
    pub status_mgr: StatusManager,
    pub modifier_engine: ModifierEngine,
    pub sp: SkillPointManager,
    pub scheduler: ActionScheduler,
    pub bundle: std::sync::Arc<CompiledAbilityBundle>,

    pub entity_dynamics: EntityDynMap,
    pub equip_dynamics: FxHashMap<i32, Vec<(String, String, f64)>>,
    pub control_skill_mapping: FxHashMap<(String, String), String>,
    pub turn_control_skill_snapshot: FxHashMap<String, String>,
    pub pending_use_skill_one_more: FxHashMap<String, Vec<(String, Option<usize>)>>,
    pub named_targets_map: FxHashMap<String, Vec<String>>,
    pub dynamic_entity_params: FxHashMap<(String, String), Vec<String>>,
    pub rank_activated: FxHashSet<(String, i32)>,
    pub disabled_traces: FxHashMap<String, FxHashSet<String>>,
    pub non_negative_dynamics: FxHashSet<(String, i32)>,

    pub ready_queue: Vec<String>,
    pub natural_due_names: FxHashSet<String>,
    pub pending_turn_reset_distance: Option<f64>,
    pub pending_turn_set_delay_dist: Option<f64>,
    pub pending_turn_immediate_jump: bool,
    pub turn_primary_action_done: bool,
    pub(crate) last_apc_val: FxHashMap<(u64, usize), f64>,
    pub(crate) watch_depth: u32,
    pub(crate) task_depth: u32,
    pub(crate) task_trace: Vec<String>,
    pub(crate) active_listener_events: FxHashSet<(u64, u8)>,

    pub current_wave: i32,
    pub pending_wave_count: usize,
    pub current_av: f64,
    pub global_action_delay: f64,
    pub current_turn_entity: Option<String>,
    pub current_turn_skill_targets: Vec<String>,
    pub current_turn_id: i64,
    pub current_skill_name: String,
    pub current_skill_actor: String,
    pub active_skill_sp_base: Option<f64>,
    pub skill_sp_ratio_granted: bool,
    pub skill_sp_explicit_modify_granted: bool,
    pub current_enemy_sp_hit_base: f64,
    pub enemy_skill_sp_hit_bases: Shared<FxHashMap<String, Vec<(String, f64)>>>,
    pub skill_usage_turn: FxHashMap<(String, String), i64>,
    pub global_skill_usage_turn: FxHashMap<(i32, String), i64>,
    pub skill_meta_for_cooldown: FxHashMap<(String, String), (i32, i32)>,
    pub stage_type: String,
    pub stage_id: i32,
    pub hard_level_ratios: Shared<FxHashMap<String, f64>>,
    pub in_turn_phase1_end: bool,
    pub in_modifier_phase1_depth: usize,
    pub apc_defer_depth: usize,
    pub dirty_apc_entities: std::collections::HashSet<String>,
    pub pending_clamped_prop_deltas: FxHashMap<(String, String), f64>,
    pub hit_damage_split_stack: Vec<(f64, Vec<(Vec<String>, f64)>)>,
    pub in_elation_time: bool,
    pub elation_points: f64,
    pub elation_time_override_points: f64,
    pub elation_time_custom_tag: String,
    pub elation_time_units: Vec<String>,
    pub entity_elation_skills: FxHashMap<String, Vec<ElationSkillSpec>>,
    pub entity_skill_lists: FxHashMap<String, Vec<(String, String)>>,
    pub entity_skills_by_key: FxHashMap<String, FxHashMap<String, (String, String)>>,
    pub entity_hold_turn_skills: FxHashMap<String, FxHashSet<String>>,
    pub ability_stance_damage_types: FxHashMap<String, Option<String>>,
    pub appended_global_avatar_ids: FxHashSet<u32>,
    pub appended_global_avatar_props: FxHashMap<u32, FxHashMap<String, f64>>,
    pub(crate) elation_time_be_id: String,
    pub(crate) elation_time_p_strs: Vec<String>,
    pub(crate) elation_time_remaining: usize,
    pub(crate) elation_time_wait_end_fired: bool,
    pub pending_elation_echo_add: Option<PendingElationEchoAdd>,
    pub crit_mode: CritMode,
    pub oracle: crate::vm::replay_oracle::ReplayOracleState,
    /// Batching guard for multi-target `Retarget` + `ModifyActionDelay` ready-queue ordering.
    pub in_retarget_ready_batch: bool,
    pub retarget_deferred_ready: Vec<String>,
    pub pending_layer_bonus_hint: Option<(Vec<String>, i32)>,
    pub pending_chance_hint_mods: Vec<String>,
    pub character_id_groups: Shared<FxHashMap<String, FxHashSet<i32>>>,
    /// Generic MazeBuff ID -> `[(ability_name, params)]` table for `ShowBattleCardBuffSelection`.
    pub maze_buff_abilities: Shared<FxHashMap<i64, Vec<(String, Vec<f64>)>>>,
    /// Generic MazeBuff ID -> `ParamList` table for `SetDynamicValueByMazeBuffConfig`.
    pub maze_buff_params: Shared<FxHashMap<i64, Vec<f64>>>,
    /// Generic `ConfigCommonSkillPool` registry: `pool_name -> Vec<CommonSkillDef>`.
    pub common_skill_pools: Shared<FxHashMap<String, Vec<CommonSkillDef>>>,
    /// Per-entity registered common skills `(entity_name, skill_name) -> CommonSkillDef`.
    pub common_skills: FxHashMap<(String, String), CommonSkillDef>,
    /// Per-entity bound auto-use common ultra skill names.
    pub auto_use_bound_ultra_skills: FxHashMap<String, FxHashSet<String>>,
    /// Per-entity auto-use entity ultra target spec (non-player entities).
    pub auto_use_entity_ultra_skills: FxHashMap<String, Option<Value>>,
    /// Re-entrancy guard for `trigger_auto_use_ultra_skills`.
    pub in_auto_ultra: FxHashSet<String>,
    /// Whether player avatars automatically cast bound common ultra skills (false in replay mode).
    pub auto_ult: bool,

    pub invasion_monster_params: Shared<Vec<f64>>,
    pub invasion_monster_rules: Shared<FxHashMap<i32, Vec<bool>>>,
    pub invasion_spawn_counts: std::cell::RefCell<FxHashMap<i32, usize>>,
    pub invasion_target_cache: std::cell::RefCell<FxHashMap<String, bool>>,
    pub challenge_turns_elapsed: u32,
    pub active_battle_event_ids: FxHashSet<i32>,
    pub(crate) next_payload_id: u64,
    pub(crate) scheduled_payloads: FxHashMap<u64, ScheduledPayload>,
    pub in_insert_action: bool,
    pub in_charm_action: bool,
    pub charm_target_override: Option<String>,
    pub charm_active_target: Option<String>,
    pub charm_skill_max_hit_count: f64,
    pub pending_charm_skill: Option<(String, Vec<String>)>,
    pub bound_assist_skills: FxHashMap<String, Vec<BoundAssistSkill>>,
    pub entity_assist_counter_keys: FxHashMap<String, (i32, i32)>,
    pub entity_assist_energy: FxHashMap<String, (f64, f64)>,
    pub pending_deathrattle_together: i32,
    pub versus_bar: VersusBarState,
    pub mechanism_bars: FxHashMap<i32, f64>,

    pub attack_scope_depth: u32,
    pub attack_seq: u64,
    pub in_after_attack: bool,
    pub pending_limbo_after_dying: Vec<(String, String)>,
    pub include_limbo: bool,
    pub include_phase_limbo: bool,
    pub include_pending_dead_enemies: bool,
    pub prepare_attack_fired: FxHashSet<(u64, String)>,
    pub before_being_attacked_fired: FxHashSet<(u64, String, String)>,
    pub attack_blocked_targets: FxHashSet<String>,
    pub attack_targets_by_attacker: FxHashMap<String, Vec<String>>,
    pub pending_after_attack: Option<PendingAfterAttack>,
    pub settling_attack_targets: Vec<String>,
    pub pending_exit_break_tdr_restore: Vec<(String, f64)>,
    pub merged_attack_scope_active: bool,
    pub regard_as_attack_types: FxHashMap<(String, String, String), String>,
    pub regard_as_skill_types: FxHashMap<(String, String, String), String>,

    pub summon_blueprints: Shared<FxHashMap<i32, SummonMonsterBlueprint>>,
    pub summon_seq_by_caster: FxHashMap<String, usize>,
    pub summon_seq_by_name: FxHashMap<String, usize>,
    pub newly_summoned_enemies: Vec<(String, Option<String>)>,
    pub next_summon_eid: u32,

    pub is_infinite_wave: bool,
    pub infinite_wave_pool: Shared<Vec<(SummonMonsterBlueprint, i32)>>,
    pub infinite_wave_cursor: usize,
    pub infinite_wave_max_count: usize,
    pub infinite_wave_max_field: usize,
    pub infinite_seen_names: FxHashMap<String, usize>,
    pub recorded_formation_slots: Vec<i32>,
    pub diag: crate::diag::BattleDiagState,
    pub removed_from_formation: FxHashSet<String>,

    pub battle_event_blueprints: Shared<FxHashMap<i32, BattleEventBlueprint>>,
    pub battle_event_skills: FxHashMap<String, FxHashMap<String, BattleEventSkillMeta>>,
    pub battle_event_default_skill: FxHashMap<String, String>,
    pub servant_blueprints: Shared<FxHashMap<i32, ServantBlueprint>>,
    pub avatar_change_blueprints: Shared<FxHashMap<i32, AvatarChangeBlueprint>>,
    pub override_turn_action_entity_id: Option<String>,
    pub newly_summoned_servants: Vec<(String, ServantBlueprint)>,
    pub added_abilities: FxHashSet<(String, String)>,
    pub pending_dying_entities: Vec<(String, String)>,
    pub pending_skip_dead_enemies: Vec<(String, String)>,
    pub active_deathrattle_entities: FxHashSet<String>,
    pub deferred_hp_sync_uids: FxHashSet<u64>,
    pub hp_shared_groups: FxHashMap<String, String>,
    pub hp_shared_no_sub_die: FxHashSet<String>,
    pub relation_groups: FxHashMap<String, FxHashMap<String, String>>,
    pub action_delay_redirects: FxHashMap<String, String>,
    pub entity_boost_points: FxHashMap<String, f64>,
    /// Active special BP feature modifiers registered by `SetBpFeature`:
    /// `modifier_name -> (owner_id, ability_name)`. Attached to player entities
    /// that consume SP while active and cleared on `RemoveBpFeature` or owner death.
    pub active_bp_features: FxHashMap<String, (String, String)>,
    pub direct_skill_type_disables: FxHashMap<String, FxHashSet<String>>,
    pub triggered_custom_strings: Vec<String>,
    pub skill_property_overrides: FxHashMap<String, Vec<SkillPropertyOverride>>,
    /// (entity, SkillTriggerKey) -> {属性名: 数值}，供 `SetDynamicValueBySkillProperty` 读取。
    /// 由 Python 桥在导出单位时填充；缺失该项时该任务按 0 处理（与 Python 无 spec 时一致）。
    pub entity_skill_props: Shared<FxHashMap<(String, String), FxHashMap<String, f64>>>,
    pub character_row_sp_need_overrides: Shared<FxHashMap<String, f64>>,
    pub skill_row_sp_need_overrides: Shared<FxHashMap<(String, String), f64>>,
    pub skill_param_dyn_bindings: Shared<FxHashMap<(String, String), Vec<(usize, i32)>>>,
    pub avatar_skill_level_dynamics: Shared<FxHashMap<(String, String), (i64, Vec<(i64, Vec<(i32, f64)>)>)>>,

    pub static_crazy_ai_behaviors: Shared<FxHashMap<String, Vec<(String, Vec<String>)>>>,
    pub damage_log: Vec<DamageEventRecord>,
    /// Fast search-only mode: skips allocating/pushing `DamageEventRecord` & `TurnEventRecord`
    /// while updating aggregate score accumulators identically.
    pub score_only: bool,
    pub score_total_damage: f64,
    pub score_total_hits: usize,
    pub score_player_damage: f64,
    pub score_player_hits: usize,
    pub score_by_actor_damage: FxHashMap<String, f64>,
    pub score_ult_count: usize,
    pub score_wave_clear_avs: Vec<f64>,
    pub(crate) score_prev_wave: Option<i32>,
    pub(crate) score_prev_av: f64,
    pub(crate) score_turn_count: usize,
    pub(crate) score_ally_cast_counts: FxHashMap<String, usize>,
    /// Names of enemies/countdowns pruned from `entities` (e.g. on wave transition) so
    /// `collect_metrics` / `enable_score_only` never misclassify their historical hits as player damage.
    pub removed_non_player_names: FxHashSet<String>,
    pub record_break_damage: bool,
    pub task_count: u64,
    pub strict_unknown_tasks: bool,
    pub has_cycle_aha_extra_turn: bool,
    pub unhandled_task_counts: std::collections::BTreeMap<String, usize>,
    pub continuous_skill_caps: FxHashMap<String, ContinuousSkillCap>,
    pub continuous_skill_uses: usize,
    pub continuous_skill_count_baseline: Option<i32>,
    /// Optional seed for weighted random sampling in `RPG.GameCore.RandomConfig` during
    /// free-run simulation (`None` keeps deterministic argmax for strict replay parity).
    pub free_run_rng_seed: Option<u64>,
    pub free_run_rng_state: u64,
    pub track_action_tags: bool,
    pub action_template_tags: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VersusBarState {
    pub active: bool,
    pub locked: bool,
    pub light_progress: f64,
    pub dark_progress: f64,
    pub max_value: f64,
}

impl Default for VersusBarState {
    fn default() -> Self {
        Self {
            active: false,
            locked: false,
            light_progress: 50.0,
            dark_progress: 50.0,
            max_value: 100.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ContinuousSkillCap {
    /// Max chained `Skill` casts (including entry `Skill02` + repeated `Skill21`) in one hold.
    pub max_skills: Option<usize>,
    /// Stop chaining once any `*_Skill02_Count` modifier layer increases by this much in one hold
    /// (e.g. stop after hitting N grand prizes).
    pub max_count_layers: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct SkillPropertyOverride {
    pub skill_name: String,
    pub property_type: String,
    pub operator_type: String,
    pub value: f64,
    pub persistent: bool,
}

impl Default for BattleWorld {
    fn default() -> Self {
        Self::new()
    }
}

impl BattleWorld {
    pub fn new() -> Self {
        Self {
            entities: Vec::new(),
            entity_views: Vec::new(),
            view_base_snaps: Vec::new(),
            view_owner_stat_epochs: Vec::new(),
            view_dist_snaps: Vec::new(),
            views_entity_epoch: 1,
            views_dirty_mask: u64::MAX,
            last_view_entity_epoch: 0,
            last_view_stat_epoch: (u64::MAX, u64::MAX),
            last_view_mod_sig: (u64::MAX, usize::MAX, u64::MAX),
            views_meta_epoch: 1,
            last_view_meta_epoch: 0,
            next_spawn_seq: 0,
            status_mgr: StatusManager::new(),
            modifier_engine: ModifierEngine::new(),
            sp: SkillPointManager::new(3, 5, false),
            scheduler: ActionScheduler::new(),
            bundle: std::sync::Arc::new(CompiledAbilityBundle::new()),
            entity_dynamics: EntityDynMap::default(),
            equip_dynamics: FxHashMap::default(),
            control_skill_mapping: FxHashMap::default(),
            turn_control_skill_snapshot: FxHashMap::default(),
            pending_use_skill_one_more: FxHashMap::default(),
            named_targets_map: FxHashMap::default(),
            dynamic_entity_params: FxHashMap::default(),
            rank_activated: FxHashSet::default(),
            disabled_traces: FxHashMap::default(),
            non_negative_dynamics: FxHashSet::default(),
            ready_queue: Vec::new(),
            natural_due_names: FxHashSet::default(),
            pending_turn_reset_distance: None,
            pending_turn_set_delay_dist: None,
            pending_turn_immediate_jump: false,
            turn_primary_action_done: false,
            last_apc_val: FxHashMap::default(),
            watch_depth: 0,
            task_depth: 0,
            task_trace: Vec::new(),
            active_listener_events: FxHashSet::default(),
            current_wave: 1,
            pending_wave_count: 0,
            current_av: 0.0,
            global_action_delay: 0.0,
            current_turn_entity: None,
            current_turn_skill_targets: Vec::new(),
            current_turn_id: 0,
            current_skill_name: String::new(),
            current_skill_actor: String::new(),
            active_skill_sp_base: None,
            skill_sp_ratio_granted: false,
            skill_sp_explicit_modify_granted: false,
            current_enemy_sp_hit_base: 0.0,
            enemy_skill_sp_hit_bases: Shared::default(),
            skill_usage_turn: FxHashMap::default(),
            global_skill_usage_turn: FxHashMap::default(),
            skill_meta_for_cooldown: FxHashMap::default(),
            stage_type: String::new(),
            stage_id: 0,
            hard_level_ratios: Shared::default(),
            in_turn_phase1_end: false,
            in_modifier_phase1_depth: 0,
            apc_defer_depth: 0,
            dirty_apc_entities: std::collections::HashSet::new(),
            pending_clamped_prop_deltas: FxHashMap::default(),
            hit_damage_split_stack: Vec::new(),
            in_elation_time: false,
            elation_points: 0.0,
            elation_time_override_points: 0.0,
            elation_time_custom_tag: String::new(),
            elation_time_units: Vec::new(),
            entity_elation_skills: FxHashMap::default(),
            entity_skill_lists: FxHashMap::default(),
            entity_skills_by_key: FxHashMap::default(),
            entity_hold_turn_skills: FxHashMap::default(),
            ability_stance_damage_types: FxHashMap::default(),
            appended_global_avatar_ids: FxHashSet::default(),
            appended_global_avatar_props: FxHashMap::default(),
            elation_time_be_id: String::new(),
            elation_time_p_strs: Vec::new(),
            elation_time_remaining: 0,
            elation_time_wait_end_fired: false,
            pending_elation_echo_add: None,
            crit_mode: CritMode::Expected,
            oracle: crate::vm::replay_oracle::ReplayOracleState::default(),
            in_retarget_ready_batch: false,
            retarget_deferred_ready: Vec::new(),
            pending_layer_bonus_hint: None,
            pending_chance_hint_mods: Vec::new(),
            character_id_groups: Shared::default(),
            maze_buff_abilities: Shared::default(),
            maze_buff_params: Shared::default(),
            common_skill_pools: Shared::default(),
            common_skills: FxHashMap::default(),
            auto_use_bound_ultra_skills: FxHashMap::default(),
            auto_use_entity_ultra_skills: FxHashMap::default(),
            in_auto_ultra: FxHashSet::default(),
            auto_ult: false,
            invasion_monster_params: Shared::default(),
            invasion_monster_rules: Shared::default(),
            invasion_spawn_counts: std::cell::RefCell::new(FxHashMap::default()),
            invasion_target_cache: std::cell::RefCell::new(FxHashMap::default()),
            challenge_turns_elapsed: 0,
            active_battle_event_ids: FxHashSet::default(),
            next_payload_id: 1,
            scheduled_payloads: FxHashMap::default(),
            in_insert_action: false,
            in_charm_action: false,
            charm_target_override: None,
            charm_active_target: None,
            charm_skill_max_hit_count: 1.0,
            pending_charm_skill: None,
            bound_assist_skills: FxHashMap::default(),
            entity_assist_counter_keys: FxHashMap::default(),
            entity_assist_energy: FxHashMap::default(),
            pending_deathrattle_together: 0,
            versus_bar: VersusBarState::default(),
            mechanism_bars: FxHashMap::default(),
            attack_scope_depth: 0,
            attack_seq: 0,
            in_after_attack: false,
            pending_limbo_after_dying: Vec::new(),
            include_limbo: false,
            include_phase_limbo: false,
            include_pending_dead_enemies: false,
            prepare_attack_fired: FxHashSet::default(),
            before_being_attacked_fired: FxHashSet::default(),
            attack_blocked_targets: FxHashSet::default(),
            attack_targets_by_attacker: FxHashMap::default(),
            pending_after_attack: None,
            settling_attack_targets: Vec::new(),
            pending_exit_break_tdr_restore: Vec::new(),
            merged_attack_scope_active: false,
            regard_as_attack_types: FxHashMap::default(),
            regard_as_skill_types: FxHashMap::default(),
            summon_blueprints: Shared::default(),
            summon_seq_by_caster: FxHashMap::default(),
            summon_seq_by_name: FxHashMap::default(),
            newly_summoned_enemies: Vec::new(),
            next_summon_eid: 100_000,
            is_infinite_wave: false,
            infinite_wave_pool: Shared::default(),
            infinite_wave_cursor: 0,
            infinite_wave_max_count: 0,
            infinite_wave_max_field: 5,
            infinite_seen_names: FxHashMap::default(),
            recorded_formation_slots: Vec::new(),
            diag: crate::diag::BattleDiagState::default(),
            removed_from_formation: FxHashSet::default(),
            battle_event_blueprints: Shared::default(),
            battle_event_skills: FxHashMap::default(),
            battle_event_default_skill: FxHashMap::default(),
            servant_blueprints: Shared::default(),
            avatar_change_blueprints: Shared::default(),
            override_turn_action_entity_id: None,
            newly_summoned_servants: Vec::new(),
            added_abilities: FxHashSet::default(),
            pending_dying_entities: Vec::new(),
            pending_skip_dead_enemies: Vec::new(),
            active_deathrattle_entities: FxHashSet::default(),
            deferred_hp_sync_uids: FxHashSet::default(),
            hp_shared_groups: FxHashMap::default(),
            hp_shared_no_sub_die: FxHashSet::default(),
            relation_groups: FxHashMap::default(),
            action_delay_redirects: FxHashMap::default(),
            entity_boost_points: FxHashMap::default(),
            active_bp_features: FxHashMap::default(),
            direct_skill_type_disables: FxHashMap::default(),
            triggered_custom_strings: Vec::new(),
            skill_property_overrides: FxHashMap::default(),
            entity_skill_props: Shared::default(),
            character_row_sp_need_overrides: Shared::default(),
            skill_row_sp_need_overrides: Shared::default(),
            skill_param_dyn_bindings: Shared::default(),
            avatar_skill_level_dynamics: Shared::default(),
            static_crazy_ai_behaviors: Shared::default(),
            damage_log: Vec::new(),
            score_only: false,
            score_total_damage: 0.0,
            score_total_hits: 0,
            score_player_damage: 0.0,
            score_player_hits: 0,
            score_by_actor_damage: FxHashMap::default(),
            score_ult_count: 0,
            score_wave_clear_avs: Vec::new(),
            score_prev_wave: None,
            score_prev_av: 0.0,
            score_turn_count: 0,
            score_ally_cast_counts: FxHashMap::default(),
            removed_non_player_names: FxHashSet::default(),
            record_break_damage: false,
            task_count: 0,
            strict_unknown_tasks: true,
            has_cycle_aha_extra_turn: false,
            unhandled_task_counts: std::collections::BTreeMap::new(),
            continuous_skill_caps: FxHashMap::default(),
            continuous_skill_uses: 0,
            continuous_skill_count_baseline: None,
            free_run_rng_seed: None,
            free_run_rng_state: 0,
            track_action_tags: false,
            action_template_tags: Vec::new(),
        }
    }

    pub fn set_free_run_rng_seed(&mut self, seed: Option<u64>) {
        self.free_run_rng_seed = seed;
        self.free_run_rng_state = seed.unwrap_or(0).wrapping_add(0x9E37_79B9_7F4A_7C15);
    }

    #[inline]
    pub fn next_rng_f64(&mut self) -> f64 {
        let mut z = self.free_run_rng_state;
        self.free_run_rng_state = self.free_run_rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z = z ^ (z >> 31);
        ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    pub fn skill_count_layers(&self, entity_name: &str) -> i32 {
        let uids = self.modifier_engine.owner_modifier_uids_slice(entity_name, None);
        if uids.is_empty() {
            return 0;
        }
        let mut total = 0i32;
        for uid in uids {
            if let Some(m) = self.modifier_engine.by_uid.get(uid) {
                if m.name.ends_with("_Skill02_Count") {
                    total += m.layer;
                }
            }
        }
        total
    }

    pub fn should_stop_continuous_skill(&self, actor_name: &str) -> bool {
        let Some(cap) = self.continuous_skill_caps.get(actor_name) else {
            return false;
        };
        if let Some(max_s) = cap.max_skills {
            if self.continuous_skill_uses >= max_s {
                return true;
            }
        }
        if let Some(max_l) = cap.max_count_layers {
            let base = self.continuous_skill_count_baseline.unwrap_or(0);
            if self.skill_count_layers(actor_name) - base >= max_l {
                return true;
            }
        }
        false
    }

    /// Exact parity with `simulator/core.py::TurnSimulator::notify_entity_ready`.
    pub fn notify_entity_ready(&mut self, entity_name: &str, allow_jump_natural: bool) {
        let alive = self
            .get_entity(entity_name)
            .is_some_and(|e| e.current_hp > 0.0 || e.is_infinite_hp);
        if !alive {
            return;
        }
        if self.in_retarget_ready_batch && !allow_jump_natural {
            if !self.retarget_deferred_ready.iter().any(|n| n == entity_name) {
                self.retarget_deferred_ready.push(entity_name.to_string());
            }
            return;
        }
        if self.ready_queue.iter().any(|n| n == entity_name) {
            return;
        }
        self.natural_due_names.remove(entity_name);
        if allow_jump_natural {
            self.ready_queue.insert(0, entity_name.to_string());
            if self.diag.trace_enabled {
                self.diag.delay_diag.push((
                    self.current_av,
                    entity_name.to_string(),
                    0.0,
                    0.0,
                    "notify_jump".to_string(),
                    self.current_turn_entity.clone().unwrap_or_default(),
                    self.ready_queue.clone(),
                ));
            }
            return;
        }
        let mut insert_idx = 0;
        while insert_idx < self.ready_queue.len()
            && self.natural_due_names.contains(&self.ready_queue[insert_idx])
        {
            insert_idx += 1;
        }
        self.ready_queue.insert(insert_idx, entity_name.to_string());
        if self.diag.trace_enabled {
            self.diag.delay_diag.push((
                self.current_av,
                entity_name.to_string(),
                0.0,
                0.0,
                "notify".to_string(),
                self.current_turn_entity.clone().unwrap_or_default(),
                self.ready_queue.clone(),
            ));
        }
    }

    pub(crate) fn json_mentions_param_entity(v: &Value) -> bool {
        match v {
            Value::String(s) => matches!(
                s.as_str(),
                "ParamEntity" | "AllParamEntity" | "ParamEntity2"
            ),
            Value::Array(arr) => arr.iter().any(Self::json_mentions_param_entity),
            Value::Object(map) => map.values().any(Self::json_mentions_param_entity),
            _ => false,
        }
    }

    pub(crate) fn json_uses_param_entity(v: &Value) -> bool {
        let Some(arr) = v.as_array() else {
            return true;
        };
        for item in arr {
            let Some(map) = item.as_object() else {
                continue;
            };
            let t = map.get("$type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                t,
                "RPG.GameCore.IncludeTaskListTemplate"
                    | "RPG.GameCore.IncludeGlobalTaskListTemplate"
                    | "RPG.GameCore.TaskTemplateFetchParamSequence"
            ) {
                return true;
            }
            if Self::json_mentions_param_entity(item) {
                return true;
            }
            if matches!(
                t,
                "RPG.GameCore.TurnInsertAction"
                    | "RPG.GameCore.TurnInsertAbility"
                    | "RPG.GameCore.RemoveSelfModifier"
                    | "RPG.GameCore.PredicateTaskList"
                    | "RPG.GameCore.LoopExecuteTaskList"
                    | "RPG.GameCore.ConditionLoopExecuteTaskList"
                    | "RPG.GameCore.DefineDynamicValue"
                    | "RPG.GameCore.SetDynamicValue"
                    | "RPG.GameCore.ModifyDynamicValue"
                    | "RPG.GameCore.DefineDynamicString"
                    | "RPG.GameCore.SetDynamicString"
                    | "RPG.GameCore.DebugLog"
            ) {
                for sub_key in ["TaskList", "SuccessTaskList", "FailedTaskList", "OnInsertAbort"] {
                    if let Some(sub) = map.get(sub_key) {
                        if sub.is_array() && Self::json_uses_param_entity(sub) {
                            return true;
                        }
                    }
                }
                continue;
            }
            if !map.contains_key("TargetType") {
                return true;
            }
        }
        false
    }


    /// Mutable access to the shared compiled ability bundle (copy-on-write during setup).
    pub fn bundle_mut(&mut self) -> &mut CompiledAbilityBundle {
        std::sync::Arc::make_mut(&mut self.bundle)
    }

    pub fn add_entity(&mut self, mut ent: Entity) {
        if ent.spawn_seq == 0 {
            self.next_spawn_seq += 1;
            ent.spawn_seq = self.next_spawn_seq;
        }
        self.entities.push(ent);
        self.views_dirty_mask = u64::MAX;
        self.views_entity_epoch = self.views_entity_epoch.wrapping_add(1);
        self.sync_views_fast();
    }

    pub fn dispatch_listen_bp_change(
        &mut self,
        actor_id: &str,
        actual_delta: i32,
        unclamped_delta: i32,
    ) -> Result<(), String> {
        if actual_delta != 0 || unclamped_delta != 0 {
            let mut bp_ctx = ExecutionContext::new(actor_id.to_string(), String::new());
            bp_ctx.param_entity_id = Some(actor_id.to_string());
            bp_ctx.change_value = actual_delta as f64;
            bp_ctx.change_raw_delta = unclamped_delta as f64;
            self.dispatch_event("OnListenBpChange", None, &mut bp_ctx)?;
        }
        Ok(())
    }

    #[inline]
    pub fn get_entity(&self, name: &str) -> Option<&Entity> {
        let nb = name.as_bytes();
        self.entities
            .iter()
            .find(|e| e.name.len() == nb.len() && e.name.as_bytes() == nb)
    }

    #[inline]
    pub fn get_entity_mut(&mut self, name: &str) -> Option<&mut Entity> {
        let nb = name.as_bytes();
        let idx = self
            .entities
            .iter()
            .position(|e| e.name.len() == nb.len() && e.name.as_bytes() == nb)?;
        self.views_dirty_mask |= if idx < 64 { 1u64 << idx } else { u64::MAX };
        self.views_entity_epoch = self.views_entity_epoch.wrapping_add(1);
        Some(&mut self.entities[idx])
    }

    #[inline]
    pub(crate) fn record_damage_event(
        &mut self,
        attacker_id: &str,
        target_id: &str,
        ability_name: &str,
        element: &str,
        skill_type: &str,
        attack_type: &str,
        toughness_damage: f64,
        is_dot: bool,
        breakdown: DamageBreakdown,
    ) {
        if self.score_only {
            let dmg = breakdown.final_damage;
            self.score_total_damage += dmg;
            self.score_total_hits += 1;
            let is_non_player = self
                .entities
                .iter()
                .any(|e| e.name == attacker_id && (e.is_enemy || e.is_countdown));
            if !is_non_player {
                self.score_player_damage += dmg;
                self.score_player_hits += 1;
                if let Some(cur) = self.score_by_actor_damage.get_mut(attacker_id) {
                    *cur += dmg;
                } else {
                    self.score_by_actor_damage
                        .insert(attacker_id.to_string(), dmg);
                }
            }
            return;
        }
        self.damage_log.push(DamageEventRecord {
            av: self.current_av,
            attacker_id: attacker_id.to_string(),
            target_id: target_id.to_string(),
            ability_name: ability_name.to_string(),
            element: element.to_string(),
            skill_type: skill_type.to_string(),
            attack_type: attack_type.to_string(),
            toughness_damage,
            is_dot,
            breakdown,
        });
    }

    pub fn sync_hp_shared_subtargets(&mut self, main_id: &str) {
        let sub_ids: Vec<String> = self
            .hp_shared_groups
            .iter()
            .filter_map(|(sid, mid)| (mid == main_id).then(|| sid.clone()))
            .collect();
        if sub_ids.is_empty() {
            return;
        }
        let main_max = self.calculate_entity_stat(main_id, StatType::MaxHpPercent, false, None);
        if main_max <= 0.0 {
            return;
        }
        let (main_cur, main_vm_limbo) = self
            .get_entity(main_id)
            .map(|e| (e.current_hp, e.vm_limbo_pending))
            .unwrap_or((0.0, false));
        let hp_ratio = (main_cur / main_max).max(0.0);
        for sid in sub_ids {
            if sid == main_id {
                continue;
            }
            let no_sub_die = self.hp_shared_no_sub_die.contains(&sid);
            let sub_max = self.calculate_entity_stat(&sid, StatType::MaxHpPercent, false, None);
            if sub_max <= 0.0 {
                continue;
            }
            if let Some(sub_ent) = self.get_entity_mut(&sid) {
                let mut new_hp = (sub_max * hp_ratio).max(0.0);
                let locked = sub_ent.min_locked_hp_floor();
                if locked > 0.0 {
                    new_hp = new_hp.max(locked);
                }
                if main_vm_limbo && !no_sub_die && new_hp < 1.0 {
                    new_hp = 1.0;
                } else if no_sub_die && new_hp < 0.001 {
                    new_hp = 0.001;
                }
                sub_ent.current_hp = new_hp;
            }
        }
    }

    pub fn propagate_hp_shared_group(
        &mut self,
        target_id: &str,
        loss: f64,
        attacker_id: &str,
    ) -> Result<f64, String> {
        self.propagate_hp_shared_group_with_floor(target_id, loss, attacker_id, "", false)
    }

    pub fn propagate_hp_shared_group_with_floor(
        &mut self,
        target_id: &str,
        loss: f64,
        attacker_id: &str,
        attack_type: &str,
        is_nonlethal: bool,
    ) -> Result<f64, String> {
        if loss <= 0.0 {
            return Ok(0.0);
        }
        let Some(main_id) = self.hp_shared_groups.get(target_id).cloned() else {
            return Ok(0.0);
        };
        if main_id == target_id {
            return Ok(0.0);
        }
        let should_fire_mortal = match self.get_entity(&main_id) {
            Some(main_ent) if main_ent.current_hp > 0.0 => {
                let old_hp = main_ent.current_hp;
                let phase_floor = if is_nonlethal { old_hp.min(1.0) } else { 0.0 };
                let locked_floor = main_ent.min_locked_hp_floor();
                !is_nonlethal
                    && phase_floor <= 0.0
                    && locked_floor <= 0.0
                    && main_ent.is_enemy
                    && !main_ent.is_infinite_hp
                    && loss > 0.0
                    && old_hp > 0.0
                    && old_hp - loss <= 0.0
            }
            Some(_) => return Ok(0.0),
            None => false,
        };
        if should_fire_mortal {
            let mut mortal_ctx = ExecutionContext::new(main_id.clone(), "");
            mortal_ctx.param_entity_id = Some(attacker_id.to_string());
            mortal_ctx.change_value = loss;
            mortal_ctx.current_attack_type = attack_type.to_string();
            mortal_ctx.param_flags.push("IsHPChangeByDamage".to_string());
            self.dispatch_event("OnBeforeMortallyWonded", Some(&main_id), &mut mortal_ctx)?;
        }
        let mut became_dead = false;
        let mut limbo_triggered = false;
        let mut lock_hp_reached = false;
        let mut actual_shared = 0.0;
        if let Some(main_ent) = self.get_entity_mut(&main_id) {
            if main_ent.current_hp <= 0.0 {
                return Ok(0.0);
            }
            let was_alive = main_ent.current_hp > 0.0;
            let old_hp = main_ent.current_hp;
            let phase_floor = if is_nonlethal { old_hp.min(1.0) } else { 0.0 };
            let locked_floor = main_ent.min_locked_hp_floor();
            let mut eff_loss = loss;
            if locked_floor > 0.0
                && old_hp >= locked_floor - 1e-6
                && old_hp - eff_loss < locked_floor - 1e-6
            {
                lock_hp_reached = true;
                eff_loss = (old_hp - locked_floor).max(0.0);
            }
            if !is_nonlethal
                && locked_floor <= 0.0
                && phase_floor <= 0.0
                && main_ent.is_enemy
                && !main_ent.is_infinite_hp
                && eff_loss > 0.0
                && old_hp > 0.0
                && old_hp - eff_loss <= 0.0
                && main_ent.monster_phase.max(1) < main_ent.max_phase.max(1)
            {
                main_ent.vm_limbo_pending = true;
                limbo_triggered = true;
            }
            let floor = locked_floor.max(phase_floor);
            main_ent.current_hp = (old_hp - eff_loss).max(floor);
            actual_shared = (old_hp - main_ent.current_hp).max(0.0);
            if was_alive
                && main_ent.current_hp <= 0.0
                && !main_ent.is_infinite_hp
                && !main_ent.vm_limbo_pending
            {
                became_dead = true;
            }
        }
        if lock_hp_reached {
            let mut lock_ctx = ExecutionContext::new(main_id.clone(), "");
            lock_ctx.param_entity_id = Some(main_id.clone());
            self.dispatch_event("OnLockHPThresholdReached", Some(&main_id), &mut lock_ctx)?;
        }
        self.sync_hp_shared_subtargets(&main_id);
        if actual_shared > 0.0 {
            self.emit_hp_change(&main_id, -actual_shared, Some(attacker_id), attack_type, true)?;
        }
        if became_dead {
            if self.modifier_engine.has_behavior_flag(&main_id, "Deathrattle", None) {
                if let Some(me) = self.get_entity_mut(&main_id) {
                    me.in_deathrattle_limbo = true;
                }
            }
            if !self.pending_dying_entities.iter().any(|(d, _)| d == &main_id) {
                self.pending_dying_entities.push((main_id.clone(), attacker_id.to_string()));
            }
        }
        if limbo_triggered {
            self.trigger_or_defer_limbo(&main_id, attacker_id)?;
        }
        Ok(actual_shared)
    }

    /// Mark entity scalar/flag state dirty so the next `sync_views_fast()` refreshes views.
    #[inline]
    pub fn mark_entities_dirty(&mut self) {
        self.views_dirty_mask = u64::MAX;
        self.views_entity_epoch = self.views_entity_epoch.wrapping_add(1);
    }

    /// Mark entity view metadata (weaknesses, skill_tags, unselectable_by_teams, etc.) dirty
    /// so the next `sync_views()` call re-syncs collection/string fields.
    #[inline]
    pub fn mark_views_dirty(&mut self) {
        self.views_meta_epoch = self.views_meta_epoch.wrapping_add(1);
    }

    /// Fast internal view sync: skips checking `master_name` / `avatar_change_*` link strings
    /// when `views_meta_epoch` and modifier/stat epochs are unchanged (all link mutations inside
    /// `executor.rs` / `vm/ops/turn.rs` call `mark_views_dirty()`).
    #[inline]
    pub(crate) fn sync_views_fast(&mut self) {
        self.sync_views_inner(false);
    }

    /// Synchronize lightweight `TargetEntityView` snapshots used by `TargetWorld` & `PredicateWorld`.
    /// Updates `self.entity_views` in-place to avoid per-call Vec/String/HashSet allocations.
    #[inline]
    pub fn sync_views(&mut self) {
        self.sync_views_inner(true);
    }

    #[inline]
    fn sync_views_inner(&mut self, check_links: bool) {
        let count = self.entities.len();
        let cur_epoch = (self.modifier_engine.view_stat_epoch, self.status_mgr.stat_epoch);
        let cur_mod_sig = (cur_epoch.0, 0usize, 0u64);
        let cur_meta_epoch = self.views_meta_epoch;
        let cur_ent_epoch = self.views_entity_epoch;

        if !check_links
            && count == self.entity_views.len()
            && count == self.view_base_snaps.len()
            && count == self.view_dist_snaps.len()
            && cur_epoch == self.last_view_stat_epoch
            && cur_mod_sig == self.last_view_mod_sig
            && cur_meta_epoch == self.last_view_meta_epoch
        {
            if cur_ent_epoch == self.last_view_entity_epoch {
                return;
            }
            self.sync_views_fast_dirty(cur_ent_epoch);
            return;
        }
        self.sync_views_slow(check_links);
    }

    #[inline(never)]
    fn sync_views_fast_dirty(&mut self, cur_ent_epoch: u64) {
        let count = self.entities.len();
        let mut mask = self.views_dirty_mask;
        if mask == 0 {
            mask = u64::MAX;
        }
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if idx >= count {
                break;
            }
            let e = &self.entities[idx];
            let v = &mut self.entity_views[idx];
            if v.spawn_seq == e.spawn_seq
                && ((e.spawn_seq > 0 && v.name.len() == e.name.len()) || v.name == e.name)
                && self.view_base_snaps[idx]
                    == (e.base_speed, e.base_max_hp, e.have_action_delay)
            {
                let aid = e.avatar_id as i32;
                if v.avatar_id != aid {
                    v.avatar_id = aid;
                }
                let mid = if e.monster_id > 0 {
                    e.monster_id
                } else if e.is_enemy {
                    e.avatar_id as i32
                } else {
                    0
                };
                if v.monster_id != mid {
                    v.monster_id = mid;
                }
                if v.monster_template_id != e.monster_template_id {
                    v.monster_template_id = e.monster_template_id;
                }
                if v.monster_phase != e.monster_phase {
                    v.monster_phase = e.monster_phase;
                }
                if v.max_phase != e.max_phase {
                    v.max_phase = e.max_phase;
                }
                if v.is_enemy != e.is_enemy {
                    v.is_enemy = e.is_enemy;
                }
                if v.is_memosprite != e.is_memosprite {
                    v.is_memosprite = e.is_memosprite;
                }
                if v.is_countdown != e.is_countdown {
                    v.is_countdown = e.is_countdown;
                }
                if v.is_battle_event != e.is_battle_event {
                    v.is_battle_event = e.is_battle_event;
                }
                if v.is_unselectable != e.is_unselectable {
                    v.is_unselectable = e.is_unselectable;
                }
                if v.not_in_formation != e.not_in_formation {
                    v.not_in_formation = e.not_in_formation;
                }
                if v.is_departed != e.is_departed {
                    v.is_departed = e.is_departed;
                }
                if v.negative_hp_enabled != e.negative_hp_enabled {
                    v.negative_hp_enabled = e.negative_hp_enabled;
                }
                if v.is_dummy != e.is_dummy {
                    v.is_dummy = e.is_dummy;
                }
                if v.is_avatar_change_target != e.is_avatar_change_target {
                    v.is_avatar_change_target = e.is_avatar_change_target;
                }
                if v.is_infinite_hp != e.is_infinite_hp {
                    v.is_infinite_hp = e.is_infinite_hp;
                }
                if v.is_boss != e.is_boss {
                    v.is_boss = e.is_boss;
                }
                if v.current_hp != e.current_hp {
                    v.current_hp = e.current_hp;
                }
                if v.current_toughness != e.current_toughness {
                    v.current_toughness = e.current_toughness;
                }
                if v.max_toughness != e.max_toughness {
                    v.max_toughness = e.max_toughness;
                }
                if v.is_broken != e.is_broken {
                    v.is_broken = e.is_broken;
                }
                if v.current_stance_count != e.current_stance_count {
                    v.current_stance_count = e.current_stance_count;
                }
                if v.max_red_stance != e.max_red_stance {
                    v.max_red_stance = e.max_red_stance;
                }
                if v.current_red_stance != e.current_red_stance {
                    v.current_red_stance = e.current_red_stance;
                }
                if v.red_stance_count != e.red_stance_count {
                    v.red_stance_count = e.red_stance_count;
                }
                if v.red_stance_active != e.red_stance_active {
                    v.red_stance_active = e.red_stance_active;
                }
                if v.energy != e.energy {
                    v.energy = e.energy;
                }
                if v.max_energy != e.max_energy {
                    v.max_energy = e.max_energy;
                }
                if self.view_dist_snaps[idx] != e.distance_remaining {
                    self.view_dist_snaps[idx] = e.distance_remaining;
                    v.remaining_av = e.remaining_av(v.speed);
                }
                if v.in_deathrattle_limbo != e.in_deathrattle_limbo {
                    v.in_deathrattle_limbo = e.in_deathrattle_limbo;
                }
                if v.in_servant_init != e.in_servant_init {
                    v.in_servant_init = e.in_servant_init;
                }
                if v.vm_limbo_pending != e.vm_limbo_pending {
                    v.vm_limbo_pending = e.vm_limbo_pending;
                }
                let fi = Some(idx as f64);
                if v.formation_index != fi {
                    v.formation_index = fi;
                }
            } else {
                self.sync_views_slow(false);
                return;
            }
        }
        self.views_dirty_mask = 0;
        self.last_view_entity_epoch = cur_ent_epoch;
    }

    #[inline(never)]
    fn sync_views_slow(&mut self, check_links: bool) {
        let count = self.entities.len();
        self.entity_views.truncate(count);
        self.view_base_snaps.truncate(count);
        self.view_owner_stat_epochs.truncate(count);
        self.view_dist_snaps.truncate(count);
        let cur_epoch = (self.modifier_engine.view_stat_epoch, self.status_mgr.stat_epoch);
        let cur_mod_sig = (cur_epoch.0, 0usize, 0u64);
        let cur_meta_epoch = self.views_meta_epoch;
        let cur_ent_epoch = self.views_entity_epoch;
        let epoch_unchanged = cur_epoch == self.last_view_stat_epoch;
        let meta_unchanged = cur_meta_epoch == self.last_view_meta_epoch;
        let should_check_links = check_links || !meta_unchanged;

        for idx in 0..count {
            let e = &self.entities[idx];
            let same_slot = idx < self.entity_views.len()
                && self.entity_views[idx].spawn_seq == e.spawn_seq
                && ((e.spawn_seq > 0 && self.entity_views[idx].name.len() == e.name.len())
                    || self.entity_views[idx].name == e.name);

            let ent_stat_epoch = (
                self.modifier_engine.owner_stat_epoch(&e.name),
                self.status_mgr.stat_epoch,
            );
            let ent_epoch_unchanged = epoch_unchanged
                || (idx < self.view_owner_stat_epochs.len()
                    && self.view_owner_stat_epochs[idx] == ent_stat_epoch);
            let reuse_stats = same_slot
                && ent_epoch_unchanged
                && idx < self.view_base_snaps.len()
                && self.view_base_snaps[idx]
                    == (e.base_speed, e.base_max_hp, e.have_action_delay);

            let (cur_spd, cur_max_hp) = if reuse_stats {
                let v = &self.entity_views[idx];
                (v.speed, v.max_hp)
            } else {
                let name = e.name.as_str();
                let is_enemy = e.is_enemy;
                let spd = if e.is_stage_controller
                    || !e.have_action_delay
                    || self
                        .modifier_engine
                        .has_behavior_flag(name, "MuteSpeed", None)
                {
                    0.0
                } else {
                    let vm_spd = self.modifier_engine.get_stat_sums(
                        name,
                        StatType::Speed,
                        false,
                        None,
                        is_enemy,
                    );
                    self.status_mgr.calculate_stat(
                        name,
                        e.base_speed,
                        StatType::Speed,
                        e.base_white_speed,
                        StatusTagMask::NONE,
                        None,
                        true,
                        vm_spd,
                    )
                };
                let vm_hp = self.modifier_engine.get_stat_sums(
                    name,
                    StatType::MaxHpPercent,
                    false,
                    None,
                    is_enemy,
                );
                let hp = self.status_mgr.calculate_stat(
                    name,
                    e.base_max_hp,
                    StatType::MaxHpPercent,
                    e.base_white_hp,
                    StatusTagMask::NONE,
                    None,
                    true,
                    vm_hp,
                );
                (spd, hp)
            };
            let rem_av = if reuse_stats
                && same_slot
                && idx < self.view_dist_snaps.len()
                && self.view_dist_snaps[idx] == e.distance_remaining
            {
                self.entity_views[idx].remaining_av
            } else {
                e.remaining_av(cur_spd)
            };
            let mid = if e.monster_id > 0 {
                e.monster_id
            } else if e.is_enemy {
                e.avatar_id as i32
            } else {
                0
            };

            let base_snap = (e.base_speed, e.base_max_hp, e.have_action_delay);
            if idx < self.view_base_snaps.len() {
                self.view_base_snaps[idx] = base_snap;
            } else {
                self.view_base_snaps.push(base_snap);
            }
            if idx < self.view_owner_stat_epochs.len() {
                self.view_owner_stat_epochs[idx] = ent_stat_epoch;
            } else {
                self.view_owner_stat_epochs.push(ent_stat_epoch);
            }
            if idx < self.view_dist_snaps.len() {
                self.view_dist_snaps[idx] = e.distance_remaining;
            } else {
                self.view_dist_snaps.push(e.distance_remaining);
            }

            if same_slot {
                let v = &mut self.entity_views[idx];
                v.avatar_id = e.avatar_id as i32;
                v.monster_id = mid;
                v.monster_template_id = e.monster_template_id;
                v.monster_phase = e.monster_phase;
                v.max_phase = e.max_phase;
                v.is_enemy = e.is_enemy;
                v.is_memosprite = e.is_memosprite;
                v.is_countdown = e.is_countdown;
                v.is_battle_event = e.is_battle_event;
                v.is_unselectable = e.is_unselectable;
                v.not_in_formation = e.not_in_formation;
                v.is_departed = e.is_departed;
                v.negative_hp_enabled = e.negative_hp_enabled;
                v.is_dummy = e.is_dummy;
                v.is_avatar_change_target = e.is_avatar_change_target;
                v.is_infinite_hp = e.is_infinite_hp;
                v.is_boss = e.is_boss;
                v.current_hp = e.current_hp;
                v.max_hp = cur_max_hp;
                v.current_toughness = e.current_toughness;
                v.max_toughness = e.max_toughness;
                v.is_broken = e.is_broken;
                v.current_stance_count = e.current_stance_count;
                v.max_red_stance = e.max_red_stance;
                v.current_red_stance = e.current_red_stance;
                v.red_stance_count = e.red_stance_count;
                v.red_stance_active = e.red_stance_active;
                v.energy = e.energy;
                v.max_energy = e.max_energy;
                v.remaining_av = rem_av;
                v.speed = cur_spd;
                v.in_deathrattle_limbo = e.in_deathrattle_limbo;
                v.in_servant_init = e.in_servant_init;
                v.vm_limbo_pending = e.vm_limbo_pending;
                v.formation_index = Some(idx as f64);

                if !meta_unchanged {
                    if v.weaknesses != e.weaknesses {
                        v.weaknesses.clone_from(&e.weaknesses);
                    }
                    if v.protected_weaknesses.len() != e.protected_weaknesses.len()
                        || !v
                            .protected_weaknesses
                            .iter()
                            .all(|w| e.protected_weaknesses.contains(w))
                    {
                        v.protected_weaknesses.clear();
                        v.protected_weaknesses
                            .extend(e.protected_weaknesses.iter().cloned());
                    }
                    if v.unselectable_by_teams.len() != e.unselectable_by_teams.len()
                        || !v
                            .unselectable_by_teams
                            .iter()
                            .all(|t| e.unselectable_by_teams.contains(t))
                    {
                        v.unselectable_by_teams.clear();
                        v.unselectable_by_teams
                            .extend(e.unselectable_by_teams.iter().cloned());
                    }
                    if v.custom_value_tag_hashes != e.custom_value_tag_hashes {
                        v.custom_value_tag_hashes
                            .clone_from(&e.custom_value_tag_hashes);
                    }
                    if v.skill_tags != e.skill_tags {
                        v.skill_tags.clone_from(&e.skill_tags);
                    }
                    if v.element != e.element {
                        v.element.clone_from(&e.element);
                    }
                    if v.damaging_control_skills.len() != e.damaging_control_skills.len() {
                        v.damaging_control_skills
                            .clone_from(&e.damaging_control_skills);
                    }
                }
                if should_check_links {
                    if v.avatar_change_source_id != e.avatar_change_source_id {
                        v.avatar_change_source_id
                            .clone_from(&e.avatar_change_source_id);
                    }
                    if v.avatar_change_target_id != e.avatar_change_target_id {
                        v.avatar_change_target_id
                            .clone_from(&e.avatar_change_target_id);
                    }
                    if v.master_name != e.master_name {
                        v.master_name.clone_from(&e.master_name);
                        v.summoner_name.clone_from(&e.master_name);
                    }
                }
            } else {
                let view = TargetEntityView {
                    name: e.name.clone(),
                    avatar_id: e.avatar_id as i32,
                    monster_id: mid,
                    monster_template_id: e.monster_template_id,
                    monster_rank: e.monster_rank.clone(),
                    monster_phase: e.monster_phase,
                    max_phase: e.max_phase,
                    avatar_base_type: e.avatar_base_type.clone(),
                    damaging_control_skills: e.damaging_control_skills.clone(),
                    is_enemy: e.is_enemy,
                    is_memosprite: e.is_memosprite,
                    is_countdown: e.is_countdown,
                    is_battle_event: e.is_battle_event,
                    is_unselectable: e.is_unselectable,
                    not_in_formation: e.not_in_formation,
                    is_departed: e.is_departed,
                    negative_hp_enabled: e.negative_hp_enabled,
                    is_proxy: false,
                    is_dummy: e.is_dummy,
                    is_backup: false,
                    is_avatar_change_target: e.is_avatar_change_target,
                    avatar_change_source_id: e.avatar_change_source_id.clone(),
                    avatar_change_target_id: e.avatar_change_target_id.clone(),
                    is_infinite_hp: e.is_infinite_hp,
                    is_boss: e.is_boss,
                    current_hp: e.current_hp,
                    max_hp: cur_max_hp,
                    current_toughness: e.current_toughness,
                    max_toughness: e.max_toughness,
                    is_broken: e.is_broken,
                    current_stance_count: e.current_stance_count,
                    max_red_stance: e.max_red_stance,
                    current_red_stance: e.current_red_stance,
                    red_stance_count: e.red_stance_count,
                    red_stance_active: e.red_stance_active,
                    energy: e.energy,
                    max_energy: e.max_energy,
                    remaining_av: rem_av,
                    speed: cur_spd,
                    element: e.element.clone(),
                    weaknesses: e.weaknesses.clone(),
                    protected_weaknesses: e.protected_weaknesses.iter().cloned().collect(),
                    master_name: e.master_name.clone(),
                    summoner_name: e.master_name.clone(),
                    in_deathrattle_limbo: e.in_deathrattle_limbo,
                    in_servant_init: e.in_servant_init,
                    vm_limbo_pending: e.vm_limbo_pending,
                    spawn_seq: e.spawn_seq,
                    formation_index: Some(idx as f64),
                    custom_value_tags: Vec::new(),
                    custom_value_tag_hashes: e.custom_value_tag_hashes.clone(),
                    skill_tags: e.skill_tags.clone(),
                    unique_name: e.name.clone(),
                    unselectable_by_teams: e.unselectable_by_teams.iter().cloned().collect(),
                };
                if idx < self.entity_views.len() {
                    self.entity_views[idx] = view;
                } else {
                    self.entity_views.push(view);
                }
            }
        }
        self.last_view_stat_epoch = cur_epoch;
        self.last_view_mod_sig = cur_mod_sig;
        self.last_view_meta_epoch = cur_meta_epoch;
        self.views_dirty_mask = 0;
        self.last_view_entity_epoch = cur_ent_epoch;
    }

    /// Unified single-ledger stat calculation combining `StatusManager` and `ModifierEngine`.
    pub fn calculate_entity_stat(
        &mut self,
        entity_name: &str,
        stat_type: StatType,
        exclude_transfers: bool,
        category: Option<StatusCategory>,
    ) -> f64 {
        let Some(e) = self.entities.iter().find(|x| x.name == entity_name) else {
            return 0.0;
        };
        let is_enemy = e.is_enemy;
        if stat_type == StatType::Speed
            && (e.is_stage_controller
                || !e.have_action_delay
                || self
                    .modifier_engine
                    .has_behavior_flag(entity_name, "MuteSpeed", None))
        {
            return 0.0;
        }
        let (base_val, white_base) = match stat_type {
            StatType::Speed => (e.base_speed, e.base_white_speed),
            StatType::Atk | StatType::AtkBase | StatType::AtkPercent => {
                (e.base_atk, e.base_white_atk)
            }
            StatType::Def | StatType::DefBase | StatType::DefPercent => {
                (e.base_def, e.base_white_def)
            }
            StatType::MaxHpPercent => (e.base_max_hp, e.base_white_hp),
            StatType::CritRate => (e.base_crit_rate, 0.0),
            StatType::CritDmg => (e.base_crit_dmg, 0.0),
            StatType::DmgBoost => (e.base_dmg_boost, 0.0),
            StatType::OutgoingHealing => (e.base_outgoing_healing, 0.0),
            StatType::EffectRes => (e.base_effect_res, 0.0),
            StatType::Ehr => (e.base_effect_hit_rate, 0.0),
            StatType::BreakEffect => (e.base_break_effect, 0.0),
            StatType::Err => (e.base_err, 0.0),
            StatType::Elation => (e.base_elation, 0.0),
            StatType::Aggro => (e.base_aggro, 0.0),
            _ => (0.0, 0.0),
        };
        let vm_extra = self.modifier_engine.get_stat_sums(
            entity_name,
            stat_type,
            exclude_transfers,
            category,
            is_enemy,
        );
        let exclude_tags = if exclude_transfers {
            StatusTagMask(StatusTagMask::EXCLUDE_FROM_STAT_TRANSFERS)
        } else {
            StatusTagMask::NONE
        };
        self.status_mgr.calculate_stat(
            entity_name,
            base_val,
            stat_type,
            white_base,
            exclude_tags,
            category,
            true,
            vm_extra,
        )
    }

    pub fn calculate_entity_stat_ref(
        &self,
        entity_name: &str,
        stat_type: StatType,
        exclude_transfers: bool,
        category: Option<StatusCategory>,
    ) -> f64 {
        let Some(e) = self.entities.iter().find(|x| x.name == entity_name) else {
            return 0.0;
        };
        let is_enemy = e.is_enemy;
        if stat_type == StatType::Speed
            && (e.is_stage_controller
                || !e.have_action_delay
                || self
                    .modifier_engine
                    .has_behavior_flag(entity_name, "MuteSpeed", None))
        {
            return 0.0;
        }
        let (base_val, white_base) = match stat_type {
            StatType::Speed => (e.base_speed, e.base_white_speed),
            StatType::Atk | StatType::AtkBase | StatType::AtkPercent => {
                (e.base_atk, e.base_white_atk)
            }
            StatType::Def | StatType::DefBase | StatType::DefPercent => {
                (e.base_def, e.base_white_def)
            }
            StatType::MaxHpPercent => (e.base_max_hp, e.base_white_hp),
            StatType::CritRate => (e.base_crit_rate, 0.0),
            StatType::CritDmg => (e.base_crit_dmg, 0.0),
            StatType::DmgBoost => (e.base_dmg_boost, 0.0),
            StatType::OutgoingHealing => (e.base_outgoing_healing, 0.0),
            StatType::EffectRes => (e.base_effect_res, 0.0),
            StatType::Ehr => (e.base_effect_hit_rate, 0.0),
            StatType::BreakEffect => (e.base_break_effect, 0.0),
            StatType::Err => (e.base_err, 0.0),
            StatType::Elation => (e.base_elation, 0.0),
            StatType::Aggro => (e.base_aggro, 0.0),
            _ => (0.0, 0.0),
        };
        let vm_extra = self.modifier_engine.get_stat_sums_ref(
            entity_name,
            stat_type,
            exclude_transfers,
            category,
            is_enemy,
        );
        let exclude_tags = if exclude_transfers {
            StatusTagMask(StatusTagMask::EXCLUDE_FROM_STAT_TRANSFERS)
        } else {
            StatusTagMask::NONE
        };
        self.status_mgr.calculate_stat(
            entity_name,
            base_val,
            stat_type,
            white_base,
            exclude_tags,
            category,
            true,
            vm_extra,
        )
    }

}
